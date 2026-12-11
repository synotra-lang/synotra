#!/usr/bin/env python3
"""Black-box tests. Build both workspace binaries before running this file."""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("SYNOTRA_BIN", ROOT / "target/debug")).resolve()
SAMPLE = ROOT / "example/stateful"


def command(*args, ok=True, timeout=15):
    proc = subprocess.run(args, text=True, capture_output=True, timeout=timeout)
    if ok != (proc.returncode == 0):
        raise AssertionError(f"{args} returned {proc.returncode}\n{proc.stdout}\n{proc.stderr}")
    return proc


@contextlib.contextmanager
def worker(name, tmp, model=1):
    logfile = tmp / (name + ".stderr")
    with logfile.open("w") as log:
        p = subprocess.Popen([BIN / "syvm", "--listen", "127.0.0.1:0", "--worker-id", name,
                              "--model-version", str(model)], stdout=subprocess.PIPE, stderr=log, text=True)
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(p.stdout, selectors.EVENT_READ)
                if not selector.select(5):
                    raise AssertionError("missing worker readiness")
            hello = p.stdout.readline()
            match = re.search(r"address=(\S+)", hello)
            if not match:
                raise AssertionError(f"worker startup: {hello} {logfile.read_text()}")
            yield p, match[1], logfile
        finally:
            if p.poll() is None:
                p.terminate()
            p.wait(timeout=5)
            p.stdout.close()


class RuntimeTest(unittest.TestCase):
    def setUp(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        self.tmp = Path(d.name)

    def compile(self, code, ok=True):
        source = self.tmp / "program.sy"
        source.write_text(code)
        result = command(BIN / "synotra", source, ok=ok)
        self.ir = source.with_suffix(".syi")
        return result

    def sample(self):
        self.compile((SAMPLE / "observations.sy").read_text())

    def vm(self, *args, ok=True):
        return command(BIN / "syvm", self.ir, *args, ok=ok)

    def test_checkpoint_replay_and_versions(self):
        self.sample()
        cp, rec = self.tmp / "state", self.tmp / "record"
        baseline, resumed = self.tmp / "baseline", self.tmp / "resumed"
        reference = self.vm("--deterministic", "--inputs", SAMPLE / "all.json", "--checkpoint", baseline).stdout
        self.assertIn("before version=2 adopted=2 total=13", reference)
        self.assertIn("after version=3 adopted=4 total=28", reference)
        self.assertEqual(reference.count("stale 1"), 2)
        first = self.vm("--record", rec, "--inputs", SAMPLE / "first.json", "--checkpoint", cp).stdout
        second = self.vm("--deterministic", "--restore", cp, "--inputs", SAMPLE / "next.json", "--checkpoint", resumed).stdout
        self.assertEqual(json.loads(baseline.read_bytes().split(b"\n",1)[1]),
                         json.loads(resumed.read_bytes().split(b"\n",1)[1]))
        self.assertEqual(first + second, reference)
        replay = self.vm("--replay", rec)
        self.assertEqual("", replay.stdout)
        self.assertIn("Replay matched", replay.stderr)
        self.assertIn("mismatch", self.vm("--restore", cp, "--model-version", "2", ok=False).stderr)
        data = cp.read_bytes()
        cp.write_bytes(data[:-10])
        self.assertIn("checksum", self.vm("--restore", cp, ok=False).stderr)
        rec.write_bytes(rec.read_bytes()[:-1])
        self.vm("--replay", rec, ok=False)

    def test_snapshot_validates_fields_ids_and_timer_routes(self):
        self.sample()
        cp = self.tmp / "checkpoint"
        self.vm("--inputs", SAMPLE / "first.json", "--checkpoint", cp)
        original = cp.read_bytes()
        for fault in ["field", "actor_sequence", "timer"]:
            with self.subTest(fault=fault):
                header, body = map(json.loads, original.split(b"\n",1))
                if fault == "field":
                    body["actors"]["main"]["fields"]["adopted"] = {"ConstString":"invalid"}
                elif fault == "actor_sequence":
                    body["next_id"] = 1
                else:
                    body["timers"] = [dict(real=False,due=100,sequence=body["next_id"]-1,
                                           parent_event=1,target="main",message={"ConstInt":0})]
                payload = json.dumps(body).encode()
                header["sha256"] = hashlib.sha256(payload).hexdigest()
                cp.write_bytes(json.dumps(header).encode()+b"\n"+payload)
                self.vm("--restore", cp, ok=False)

    def test_full_cancel_deadline(self):
        self.sample()
        out = self.vm("--workers", "1", "--deterministic", "--mailbox", "2",
                      "--inputs", SAMPLE / "faults.json").stdout
        self.assertEqual(out.count("mailbox full"), 2)
        self.assertIn("cancel accepted", out)
        self.assertEqual(out.count("task Cancelled"), 1)
        self.assertEqual(out.count("task DeadlineExceeded"), 1)
        self.assertNotIn("adopted", out)

    def test_two_worker_processes_and_retry(self):
        self.sample()
        cp = self.tmp / "state"
        with worker("left", self.tmp) as (one, a, log1), worker("right", self.tmp) as (two, b, log2):
            args = ["--workers", "1", "--compute-workers", "2", "--remote", a + "," + b]
            self.vm(*args, "--inputs", SAMPLE / "first.json", "--checkpoint", cp)
            for proc, log in ((one, log1), (two, log2)):
                self.assertIn(f"pid={proc.pid} owner=main", log.read_text())
            one.terminate()
            one.wait(timeout=5)
            continued = self.vm(*args, "--restore", cp, "--inputs", SAMPLE / "next.json")
            self.assertIn("Disconnected", continued.stderr)
            self.assertIn("attempt=2", log2.read_text())
            self.assertEqual(continued.stdout.count("adopted 3"), 2)

    def test_remote_journal_replays_offline_and_requires_every_task(self):
        self.sample()
        record = self.tmp / "remote.journal"
        with worker("remote", self.tmp) as (_, addr, _):
            self.vm("--remote", addr, "--inputs", SAMPLE / "first.json", "--record", record)
        self.assertEqual(self.vm("--replay", record).stdout, "")
        # Recompute the outer checksum to exercise completeness beyond torn-file detection.
        header, body = map(json.loads, record.read_bytes().split(b"\n", 1))
        self.assertEqual(len(body["tasks"]), 4)
        body["tasks"].pop(next(iter(body["tasks"])))
        payload = json.dumps(body).encode()
        header["sha256"] = hashlib.sha256(payload).hexdigest()
        record.write_bytes(json.dumps(header).encode() + b"\n" + payload)
        self.assertIn("journal task", self.vm("--replay", record, ok=False).stderr)

    def test_simulation_horizon_delivers_recurring_timers_on_their_due_tick(self):
        self.compile("""
data message Tick(val n:Int)
actor main(){
    io fun run(){ afterSim(selfRef(), Tick(1), 5) }
    io fun tick(t:Tick){ println(simTime()) afterSim(selfRef(), Tick(t.n + 1), 5) }
}""")
        self.assertEqual(self.vm("--deterministic", "--through", "15").stdout.splitlines(),
                         ["5","10","15"])

    def test_seeded_task_stream_is_explicit_and_identical_on_tcp(self):
        self.compile("""
actor main(){
    io fun run(){
        val a=buffer32(1,3,1,1,1)
        val b=buffer32(1,3,9,9,9)
        task("samplePair",a,b,0,0,1,3000,"configured",42)
    }
    io fun result(r:TaskResult){
        println(getNumber(r.value,0,0))
        println(getNumber(r.value,0,1))
        println(getNumber(r.value,0,2))
    }
}""")
        seed = 42
        expected = []
        for _ in range(3):
            seed = (seed * 6364136223846793005 + 1442695040888963407) % 2**64
            expected.append("1" if seed < 2**63 else "9")
        self.assertEqual(self.vm().stdout.splitlines(), expected)
        with worker("sample", self.tmp) as (_, addr, _):
            self.assertEqual(self.vm("--remote", addr).stdout.splitlines(), expected)

    def test_bad_model_returns_typed_task_failure(self):
        self.sample()
        with worker("different-model", self.tmp, model=2) as (_, addr, _):
            out = self.vm("--remote", addr, "--inputs", SAMPLE / "first.json").stdout
            self.assertEqual(out.count("task ProtocolMismatch"), 4)
            self.assertNotIn("adopted", out)

    def test_async_wait_and_fifo(self):
        self.compile("""
data message Query(val by: Int)
data message Later(val seq: Int)
actor Counter() {
    var count: Int = 0
    io fun update(q: Query): Int { count = count + q.by return count }
}
actor main() {
    io fun run() {
        val c = spawn(Counter)
        val one = c.askAsync(Query(1), 1000)
        val two = c.askAsync(Query(2), 1000)
        selfRef().send(Later(3))
        println(await(two))
        println(await(one))
    }
    io fun receive(msg: Later) { println(msg.seq) }
}""")
        self.assertEqual(self.vm("--workers", "1", "--quantum", "1").stdout.splitlines(), ["3","1","3"])

    def test_protocol_errors(self):
        prefix = """
data message A(val n: Int)
data message B(val n: Int)
actor Server() { io fun onA(a: A): Int { return a.n } }
"""
        for body in ["val s = spawn(Server) s.ask(B(1))",
                     "val s = spawn(Server) var answer: String = s.ask(A(1))",
                     "val s = spawn(Server) s.n = 4"]:
            with self.subTest(body=body):
                self.compile(prefix + "actor main() { io fun run() { " + body + " } }", ok=False)
        self.compile(prefix.replace("return a.n", 'return "bad"') + "actor main(){io fun run(){}}", ok=False)
        self.compile(prefix.replace("return a.n }", "return a.n } io fun other(x:A) {}") +
                     "actor main(){io fun run(){}}", ok=False)
        self.compile(prefix + "fun bad(s:ActorRef<Server>):Int { s.send(A(1)) return 0 }"
                     "actor main(){io fun run(){}}", ok=False)

    def test_unsafe_checkpoint_preserves_old_file(self):
        self.compile("actor main() { io fun run() { while (true) {} } }")
        path = self.tmp / "state"
        path.write_bytes(b"previous")
        self.vm("--workers", "1", "--timeout-ms", "100", "--checkpoint", path, ok=False)
        self.assertEqual(path.read_bytes(), b"previous")

    def test_existing_success_examples(self):
        for name in ["01_hello_world", "02_control_flow", "03_variables", "04_functions",
                     "05_messages", "06_actors", "07_advanced_actors"]:
            with self.subTest(example=name):
                self.compile((ROOT / "example" / (name + ".sy")).read_text())
                self.assertTrue(self.vm("--workers", "1").stdout.strip())


if __name__ == "__main__":
    unittest.main(verbosity=2)
