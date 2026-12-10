#!/usr/bin/env python3
"""What does a sandbox cost? Times are whole-process wall clock, as a caller
sees it: start `mote`, clone a VM, run the command, collect output, return.

    MOTE=dist/mote python3 bench/bench.py
"""
import os
import shutil
import statistics
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor

MOTE = os.environ.get("MOTE", "dist/mote")


def run(command):
    start = time.perf_counter()
    subprocess.run(command, check=True, stdout=subprocess.DEVNULL)
    return (time.perf_counter() - start) * 1000


def report(name, command, n=100):
    run(command)
    times = sorted(run(command) for _ in range(n))
    print(f"| {name} | {statistics.median(times):.1f} ms | {times[n * 95 // 100 - 1]:.1f} ms |")


print("| | median | 95th percentile |")
print("|---|---|---|")
report("**mote** `true`", [MOTE, "run", "true"])
report("**mote** `python3 -c 1`", [MOTE, "run", "python3", "-c", "1"])
if shutil.which("bwrap"):
    namespaces = ["bwrap", "--unshare-all", "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev"]
    report("bubblewrap `true` (no VM, shares your kernel)", namespaces + ["true"])
report("no sandbox `true`", ["true"])
report("no sandbox `python3 -c 1`", ["python3", "-c", "1"])

total, workers = 600, os.cpu_count()
start = time.perf_counter()
with ThreadPoolExecutor(workers) as pool:
    list(pool.map(lambda _: run([MOTE, "run", "true"]), range(total)))
print(f"\nthroughput: {total / (time.perf_counter() - start):.0f} sandboxes/second ({workers} in parallel)")

def own_memory_mb(command):
    """Memory that exists only because this sandbox does (anonymous pages).
    Everything else it maps is the snapshot, shared by all sandboxes."""
    sandbox = subprocess.Popen([MOTE, "run", *command])
    time.sleep(1)
    child = subprocess.check_output(["pgrep", "-P", str(sandbox.pid)], text=True).split()[0]
    with open(f"/proc/{child}/smaps_rollup") as f:
        kb = next(int(line.split()[1]) for line in f if line.startswith("Anonymous:"))
    sandbox.wait()
    return kb / 1024


print(f"memory of its own: {own_memory_mb(['sleep', '2']):.1f} MB per sandbox running a shell tool, "
      f"{own_memory_mb(['python3', '-c', 'import time; time.sleep(2)']):.1f} MB running Python")

megabytes = 100
start = time.perf_counter()
subprocess.run(
    [MOTE, "run", "--max-output", "200", "head", "-c", str(megabytes << 20), "/dev/zero"],
    check=True,
    stdout=subprocess.DEVNULL,
)
print(f"output: {megabytes / (time.perf_counter() - start):.0f} MB/s out of the sandbox")
