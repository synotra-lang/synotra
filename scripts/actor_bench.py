#!/usr/bin/env python3
"""Measure the VM process on Linux, including actor queue wait and TCP traffic."""
import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser()
parser.add_argument("--actors", type=int, default=5000)
parser.add_argument("--workers", type=int, default=2)
parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/release")
args = parser.parse_args()
if args.actors < 1:
    parser.error("--actors must be positive")
with tempfile.TemporaryDirectory() as tmp:
    directory = Path(tmp)
    source = directory / "bench.sy"
    shutil.copyfile(ROOT / "example/stateful/many_actors.sy", source)
    subprocess.run([args.bin_dir / "synotra", source], check=True)
    data = directory / "inputs.json"
    data.write_text(json.dumps([{"at": 0, "target": "main", "message": {"Message": {
        "type_name": "Launch", "fields": {"count": {"ConstInt": args.actors}}}}}]))
    stats = directory / "metrics.json"
    started = time.monotonic_ns()
    p = subprocess.Popen([args.bin_dir / "syvm", source.with_suffix(".syi"),
                          "--inputs", data, "--metrics", stats, "--workers", str(args.workers)])
    threads = peak_kib = samples = 0
    while p.poll() is None:
        try:
            status = Path(f"/proc/{p.pid}/status").read_text()
        except (FileNotFoundError, ProcessLookupError):
            break
        for line in status.splitlines():
            if line.startswith("Threads:"):
                threads = max(threads, int(line.split()[1]))
            elif line.startswith("VmHWM:"):
                peak_kib = max(peak_kib, int(line.split()[1]))
        samples += 1
        time.sleep(.001)
    if p.wait():
        raise SystemExit(p.returncode)
    elapsed = (time.monotonic_ns() - started) // 1000
    metrics = json.loads(stats.read_text())
    if metrics["actors"] != args.actors + 1:
        raise AssertionError("actor count differs from request")
    print(json.dumps(dict(metrics,
                          sampled_peak_threads=threads,
                          peak_rss_kib=peak_kib, proc_samples=samples, process_elapsed_us=elapsed,
                          kernel=platform.release(), arch=platform.machine(), cpu_count=os.cpu_count(),
                          cpu=next((s.split(":", 1)[1].strip() for s in Path("/proc/cpuinfo").read_text().splitlines()
                                    if s.startswith("model name")), "unknown"),
                          rustc=subprocess.check_output(["rustc","-V"],text=True).strip()),
                     indent=2))
