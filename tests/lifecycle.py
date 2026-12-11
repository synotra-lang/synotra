#!/usr/bin/env python3
"""Process-level actor lifetime, backpressure, and suspension contracts."""
import concurrent.futures
import contextlib
import json
import socket
from pathlib import Path
import tempfile
import threading
import unittest

from system import BIN, command, worker


def read_exact(sock, count):
    buf = bytearray()
    while len(buf) < count:
        part = sock.recv(count - len(buf))
        if not part:
            raise EOFError("worker closed before the entire frame arrived")
        buf.extend(part)
    return bytes(buf)


def control(sock):
    prefix = read_exact(sock, 8)
    size = int.from_bytes(prefix[4:], "big")
    if prefix[:4] != b"SYC1" or size > 4096:
        raise ValueError("invalid numeric worker frame")
    body = read_exact(sock, size)
    return prefix + body, json.loads(body)


@contextlib.contextmanager
def result_gate(worker_addr, transform):
    """Forward one actual worker calculation, then transform its complete reply."""
    def relay(listener):
        with listener.accept()[0] as client:
            client.settimeout(5)
            host, port = worker_addr.rsplit(":", 1)
            with socket.create_connection((host, int(port)), timeout=5) as upstream:
                frame, request = control(client)
                upstream.sendall(frame)
                ready, _ = control(upstream)
                client.sendall(ready)
                size = request["a"]["bytes"] + request["b"]["bytes"]
                upstream.sendall(read_exact(client, size))
                header, reply = control(upstream)
                response = header + read_exact(upstream, reply["output"]["Ok"]["bytes"])
                delivered = transform(reply, response)
                if delivered:
                    client.sendall(delivered)

    with socket.socket() as listener, concurrent.futures.ThreadPoolExecutor(1) as pool:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(5)
        future = pool.submit(relay, listener)
        try:
            yield "127.0.0.1:" + str(listener.getsockname()[1])
        finally:
            future.result(timeout=10)


class Lifecycle(unittest.TestCase):
    def setUp(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        self.tmp = Path(d.name)
        self.source = self.tmp / "lifetime.sy"
        self.ir = self.source.with_suffix(".syi")

    def compile(self, code):
        self.source.write_text(code)
        command(BIN / "synotra", self.source)

    def vm(self, *args, ok=True):
        return command(BIN / "syvm", self.ir, "--workers", "1", "--deterministic", *args, ok=ok)

    def input(self, at, name, fields):
        path = self.tmp / "input.json"
        path.write_text(json.dumps([{"at": at, "target": "main", "message": {
            "Message": {"type_name": name, "fields": fields}}}]))
        return path

    def test_loop_yields_inside_active_handler(self):
        self.compile("""
data message Start(val unused: Int)
actor Busy() {
    io fun compute(msg: Start) {
        println("loop-start")
        var n = 0
        while (n < 5000) { n = n + 1 }
        println("loop-end")
    }
}
actor main() {
    io fun run() {
        val busy = spawn(Busy)
        busy.send(Start(1))
        // A shorter loop makes this marker runnable after the long loop starts.
        var n = 0
        while (n < 20) { n = n + 1 }
        println("other-active")
    }
}""")
        self.assertEqual(self.vm("--quantum", "16").stdout.splitlines(),
                         ["loop-start", "other-active", "loop-end"])

    def test_cancellation_and_completion_are_terminal(self):
        self.compile("""
data message Go(val n: Int)
actor Slow() {
    io fun handle(q: Go): Int {
        var n = q.n
        while (n < 1500) { n = n + 1 }
        return n
    }
}
actor main() {
    io fun run() {
        val other = spawn(Slow)
        val first = other.askAsync(Go(0), 5000)
        println(cancelAsk(first))
        val cancelled = awaitResult(first)
        println(errorOf(cancelled))
        val second = other.askAsync(Go(0), 5000)
        println(unwrap(awaitResult(second)))
        println(cancelAsk(second))
    }
}""")
        self.assertEqual(self.vm("--quantum", "8").stdout.splitlines(),
                         ["true", "Cancelled", "1500", "false"])

    def test_failure_stops_actor_and_resolves_waiter(self):
        self.compile("""
data message Crash(val n: Int)
actor Child() {
    var count: Int = 0
    io fun fail(q: Crash): Int { count = count + 1 return 10 / q.n }
}
actor main() {
    io fun run() {
        val child = spawn(Child)
        watch(child)
        val f = child.askAsync(Crash(0), 1000)
        val failed = awaitResult(f)
        if (isOk(failed)) { println("unexpected reply") } else { println(errorOf(failed)) }
        println(isStopped(child))
    }
    io fun down(msg: ActorStopped) { println("noticed stop") }
}""")
        out = self.vm("--quantum", "4").stdout.splitlines()
        self.assertEqual(len(out), 3, out)
        self.assertIn("HandlerFailed", out[0])
        self.assertEqual(out[1:], ["true", "noticed stop"])

    def test_tagged_variants_and_immutable_buffer(self):
        self.compile("""
actor main() {
    io fun run() {
        var x: Option<Int> = none()
        println(isSome(x))
        x = some(4)
        println(unwrap(x))
        var r: Result<Float32, String> = err("shape")
        println(errorOf(r))
        r = ok(float32(7))
        println(unwrap(r))
        val a = buffer64(2,2,1,2,3,9)
        println(getNumber(a,1,1))
    }
}""")
        self.assertEqual(self.vm().stdout.splitlines(), ["false","4","shape","7","9"])

    def test_byte_limit_on_a_single_logical_payload(self):
        self.compile("""
data message Payload(val txt: String)
actor main() {
    io fun run() {
        println(trySend(selfRef(), Payload("ok")))
        println(trySend(selfRef(), Payload("LONG_PAYLOAD")))
    }
    io fun read(p: Payload) { println(p.txt) }
}""".replace("LONG_PAYLOAD", "x" * 512))
        self.assertEqual(self.vm("--mailbox", "50", "--mailbox-bytes", "200").stdout.splitlines(),
                         ["true", "false", "ok"])

    def test_saved_timer_actor_reference_rng_and_generation(self):
        self.compile("""
data message Alarm(val dest: ActorRef<Sink>)
data message Deliver(val n: Int)
data message Advance(val unused: Int)
actor Sink() {
    io fun deliver(m: Deliver) { println("timer fired") println(m.n) }
}
actor main() {
    var generation: Int = 0
    io fun run() {
        generation = ownerGeneration()
        val dest = spawn(Sink)
        afterSim(selfRef(), Alarm(dest), 10)
        println(randomInt())
    }
    io fun alarm(m: Alarm) {
        println(simTime())
        m.dest.send(Deliver(randomInt()))
    }
    io fun advance(m: Advance) { println(generation == ownerGeneration()) }
}""")
        inputs = self.input(10, "Advance", {"unused": {"ConstInt":0}})
        reference = self.vm("--inputs", inputs).stdout.splitlines()
        self.assertIn("true", reference)
        first = self.vm("--checkpoint", self.tmp / "save").stdout.splitlines()
        tail = self.vm("--restore", self.tmp / "save", "--inputs", inputs).stdout.splitlines()
        self.assertIn("false", tail)
        self.assertIn("timer fired", tail)
        self.assertIn("10", tail)
        self.assertEqual(first + [s for s in tail if s != "false"],
                         [s for s in reference if s != "true"])

    def test_real_timer_uses_remaining_budget_and_preserves_tick(self):
        self.compile("""
data message StartClock(val delay: Int)
data message Alarm(val seq: Int)
actor main() {
    io fun run() {}
    io fun start(m: StartClock) { afterReal(selfRef(), Alarm(1), m.delay) }
    io fun alarm(m: Alarm) { println(simTime()) }
}""")
        start = self.input(100, "StartClock", {"delay": {"ConstInt": 50}})
        cp, mid, log = self.tmp / "first", self.tmp / "middle", self.tmp / "journal"
        self.assertEqual(self.vm("--inputs", start, "--through", "125", "--checkpoint", cp).stdout, "")
        self.assertEqual(self.vm("--restore", cp, "--through", "149", "--checkpoint", mid).stdout, "")
        # An event scheduled for 150 fires at its own tick inside the [149,200] interval.
        jumped = self.vm("--restore", mid, "--through", "200", "--record", log)
        self.assertEqual(jumped.stdout.splitlines(), ["150"])
        self.assertEqual(self.vm("--replay", log).stdout, "")

    def test_old_generation_and_duplicate_real_worker_results(self):
        self.compile("""
data message Start(val n: Int)
actor main() {
    io fun run() {}
    io fun begin(m: Start) {
        val a = buffer64(1,1,m.n)
        task("vadd", a, a, 1, 1, 1, 3000, "remote")
    }
    io fun complete(m: TaskResult) {
        if (m.error == "") { println(getNumber(m.value,0,0)) } else { println(m.error) }
    }
}""")
        path = self.tmp / "saved"
        self.vm("--checkpoint", path)
        event = self.input(1, "Start", {"n": {"ConstInt":7}})
        captured = {}

        def duplicate(reply, response):
            captured.update(id=reply["id"], response=response)
            return response + response

        def old_generation(reply, response):
            expected = dict(captured["id"])
            self.assertNotEqual(expected.pop("generation"), reply["id"]["generation"])
            self.assertEqual(expected, {k:v for k,v in reply["id"].items() if k != "generation"})
            return captured["response"]

        def run_task(endpoint):
            return command(BIN / "syvm", self.ir, "--restore", path, "--inputs", event,
                           "--remote", endpoint).stdout.splitlines()

        with worker("live", self.tmp) as (_, remote, log):
            with result_gate(remote, duplicate) as endpoint:
                self.assertEqual(run_task(endpoint), ["14"])
            with result_gate(remote, old_generation) as endpoint:
                self.assertEqual(run_task(endpoint), ["ProtocolMismatch"])
            self.assertEqual(log.read_text().count("op=vadd"), 2)

    def test_lost_reply_kill_and_retry_applies_once(self):
        self.compile("""
actor main() {
    io fun run() {
        val a = buffer32(1,1,3)
        task("vadd", a, a, 1, 1, 1, 3000, "remote:0")
    }
    io fun complete(m: TaskResult) { println(m.error) println(getNumber(m.value,0,0)) }
}""")
        with worker("a", self.tmp) as (first, addr1, log1), worker("b", self.tmp) as (_, addr2, log2):
            def kill_after_compute(reply, response):
                self.assertEqual(reply["pid"], first.pid)
                self.assertEqual(reply["id"]["attempt"], 1)
                first.kill()
                first.wait(timeout=5)
                return b""

            with result_gate(addr1, kill_after_compute) as endpoint:
                result = command(BIN / "syvm", self.ir, "--remote", endpoint + "," + addr2)
            self.assertEqual(result.stdout.splitlines(), ["", "6"])
            self.assertIn("attempt=2", log2.read_text())
            self.assertIn("Disconnected", result.stderr)

    def test_pure_global_call_uses_lexical_scope(self):
        self.compile("""fun identity(x: Int): Int { return x }
fun indirect(y: Int): Int { return identity(y) }
actor main() {
    var changed: Int = 0
    io fun identity(a: Int): Int {
        changed = 1
        println("state write")
        return 99
    }
    io fun run() { println(indirect(5)) println(changed) }
}
""")
        self.assertEqual(self.vm().stdout.splitlines(), ["5","0"])

    def test_repeated_task_cancellation_after_adoption(self):
        self.compile("""
actor main() {
    var total: Int = 0
    io fun run() {
        val a = buffer32(1,1,2)
        task("vadd", a, a, 4, 5, 1, 1000, "local")
    }
    io fun complete(m: TaskResult) {
        if (m.error == "") {
            total = total + 1
            println(cancelTask(m.id))
            println(total)
        } else { println(m.error) }
    }
}""")
        self.assertEqual(self.vm().stdout.splitlines(), ["false","1"])

    def test_abandoned_timer_cannot_stop_unrelated_actors(self):
        self.compile("""data message Tick(val id:Int)
actor Peer(){io fun tick(m:Tick){println("stopped child fired")}}
actor main(){
  io fun run(){
    val p = spawn(Peer)
    afterSim(p,Tick(1),10)
    stopActor(p)
    afterSim(selfRef(),Tick(2),10)
  }
  io fun tick(m:Tick){println(m.id)}
}
""")
        tick = self.input(10, "Tick", {"id":{"ConstInt":3}})
        self.assertEqual(self.vm("--inputs", tick).stdout.splitlines(), ["2","3"])

    def test_unconsumed_ask_payloads_obey_the_byte_limit(self):
        # Literal output avoids charging a large string-building loop to the peer's
        # own frame. The final small ask is a FIFO barrier for both large replies.
        self.compile("""data message Get(val n: Int)
actor Peer() {
    io fun query(q: Get): String {
        if (q.n == 0) { return "" }
        return "PAYLOAD"
    }
}
actor main() {
    io fun run() {
        val peer = spawn(Peer)
        val first = peer.askAsync(Get(1), 1000)
        val second = peer.askAsync(Get(1), 1000)
        val _barrier = peer.ask(Get(0))
        println(cancelAsk(first))
        val result = awaitResult(second)
        if (isOk(result)) { println("accepted") } else { println(errorOf(result)) }
    }
}""".replace("PAYLOAD", "x" * 2048))
        self.assertEqual(self.vm("--max-bytes", "32768").stdout.splitlines(), ["false", "accepted"])
        limited = self.vm("--max-bytes", "3000").stdout.splitlines()
        self.assertEqual(limited[0], "false")
        self.assertIn("Full", limited[1])

    def test_recorded_remote_result_replays_with_worker_offline(self):
        self.compile("""
actor main() {
    io fun run() {
        val mat = buffer64(2,2,1,3,2,4)
        val x = buffer64(2,1,3,5)
        task("matvec", mat, x, 1, 1, 1, 3000, "remote")
    }
    io fun complete(m: TaskResult) {
        if (m.error == "") { println(getNumber(m.value,0,0)) } else { println(m.error) }
    }
}""")
        journal = self.tmp / "experiment"
        with worker("cpu", self.tmp) as (_, addr, log):
            recorded = command(BIN / "syvm", self.ir, "--remote", addr, "--record", journal)
            self.assertEqual(recorded.stdout.splitlines(), ["18"])
            self.assertIn("op=matvec", log.read_text())
        replay = command(BIN / "syvm", self.ir, "--replay", journal)
        self.assertEqual(replay.stdout, "")
        self.assertIn("Replay matched", replay.stderr)

    def test_external_schema_and_reserved_callbacks(self):
        self.compile("""
data message Change(val amount: Int)
actor main() {
    io fun run() {}
    io fun change(m: Change) { println(m.amount) }
    io fun done(m: TaskResult) { println("unauthorized result") }
}""")
        cp = self.tmp / "cp"
        self.vm("--checkpoint", cp)
        for type_name, fields in [
                ("Change", {"amount": {"ConstString":"wrong"}}),
                ("Change", {"amount": {"Local":0}}),
                ("Change", {"unknown": {"ConstInt":0}}),
                ("TaskResult", {"generation":{"ConstInt":1}})]:
            with self.subTest(type_name=type_name,fields=fields):
                out = self.vm("--restore", cp, "--inputs", self.input(0,type_name,fields), ok=False)
                self.assertIn("ProtocolMismatch", out.stderr)
                self.assertEqual(out.stdout, "")

    def test_cyclic_ask_reports_deadline_and_keeps_single_writer(self):
        self.compile("""
data message Call(val origin: ActorRef<main>)
data message Reply(val value: Int)
actor Peer() {
    io fun blocked(c: Call): Int {
        val pending = c.origin.askAsync(Reply(1), 5)
        val failed = awaitResult(pending)
        println(errorOf(failed))
        return 10
    }
}
actor main() {
    var state: Int = 0
    io fun run() {
        val peer = spawn(Peer)
        val result = peer.askAsync(Call(selfRef()), 10)
        state = await(result)
        println(state)
        println(simTime())
    }
    io fun incoming(q: Reply): Int {
        println(state + q.value)
        return state
    }
}""")
        self.assertEqual(self.vm("--quantum", "1").stdout.splitlines(),
                         ["DeadlineExceeded", "10", "5", "11"])

    def test_self_wait_diagnosed_and_sync_ask_releases_capacity(self):
        self.compile("""
data message Ping(val n: Int)
actor Peer() { io fun echo(p: Ping): Int { return p.n } }
actor main() {
    io fun run() {
        val mine = selfRef().askAsync(Ping(3), 100)
        println(errorOf(awaitResult(mine)))
    }
    io fun ping(p: Ping) {
        val peer = spawn(Peer)
        for (i in 0..p.n) { println(peer.ask(Ping(i))) }
    }
}""")
        self.assertEqual(self.vm("--max-pending", "1").stdout.splitlines(),
                         ["SelfWait", "0", "1", "2"])

    def test_single_writer_with_concurrent_senders(self):
        self.compile("""
data message Inc(val n: Int)
data message Begin(val dest: ActorRef<Accumulator>)
data message Read(val id: Int)
actor Accumulator() {
    var n: Int = 0
    io fun inc(r: Inc) { n = n + r.n }
    io fun read(r: Read): Int { return n }
}
actor Producer() {
    io fun begin(b: Begin): Int {
        for (i in 0..50) { b.dest.send(Inc(1)) }
        return b.dest.ask(Read(0))
    }
}
actor main() {
    io fun run() {
        val target = spawn(Accumulator)
        val a = spawn(Producer)
        val b = spawn(Producer)
        val f = a.askAsync(Begin(target), 10000)
        val g = b.askAsync(Begin(target), 10000)
        val _a = await(f)
        val _b = await(g)
        println(target.ask(Read(0)))
    }
}""")
        out = command(BIN / "syvm", self.ir, "--workers", "4", "--quantum", "1")
        self.assertEqual(out.stdout.splitlines(), ["100"])

    def test_shape_failure_does_not_change_owner_state(self):
        self.compile("""
actor main() {
    var state: Float64 = float64(1)
    io fun run() {
        val a = buffer32(1,2,4,5)
        val b = buffer32(1,1,8)
        task("matvec", a, b, 1, 1, 1, 1000, "local")
    }
    io fun result(m: TaskResult) {
        if (m.error == "") { state = getNumber(m.value,0,0) }
        println(m.error)
        println(state)
    }
}""")
        self.assertEqual(self.vm().stdout.splitlines(), ["Shape", "1"])

    def test_paced_input_progresses_during_outstanding_remote_task(self):
        self.compile("""
data message Start(val placement: String, val index: Int)
actor main() {
    io fun run() {}
    io fun observe(m: Start) {
        val v = buffer32(1,1,m.index)
        task("vadd", v, v, m.index,1,1,8000,m.placement)
    }
    io fun result(m: TaskResult) {
        if (m.error == "") { println(getNumber(m.value,0,0)) } else { println(m.error) }
    }
}""")
        inputs = self.tmp / "paced.json"
        inputs.write_text(json.dumps([{"at": i, "target": "main", "message": {"Message": {
            "type_name":"Start","fields":{"placement":{"ConstString":f"remote:{i}"}, "index":{"ConstInt": i+1}}}}}
            for i in range(2)]))
        first_ready, second_ready = threading.Event(), threading.Event()

        def rendezvous(reply, response):
            if reply["id"]["input_version"] == 1:
                arrived, other = first_ready, second_ready
            else:
                arrived, other = second_ready, first_ready
            arrived.set()
            self.assertTrue(other.wait(timeout=3), "both observations must run before either task returns")
            return response

        with worker("first", self.tmp) as (_, a, _), worker("second", self.tmp) as (_, b, _):
            with result_gate(a, rendezvous) as first, result_gate(b, rendezvous) as second:
                result = command(BIN / "syvm", self.ir, "--workers", "1", "--compute-workers", "2",
                                 "--remote", f"{first},{second}", "--paced-inputs", "--inputs", inputs)
        self.assertEqual(sorted(result.stdout.splitlines()), ["2","4"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
