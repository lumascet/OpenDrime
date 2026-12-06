"""Aggregate speed with several files at once through the app (Drive test folder).

    python tests/parallel_speed.py [files] [MiB each]
Uploads N files written at the same time, then frees them and reads all N in parallel.
"""
import os
import subprocess
import sys
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
CLI = str(REPO / "target" / "release" / "drime-od.exe")
N = int(sys.argv[1]) if len(sys.argv) > 1 else 4
MIB = int(sys.argv[2]) if len(sys.argv) > 2 else 200
D = Path(os.environ["USERPROFILE"]) / "DrimeOD" / "Drive" / "_drime-od-tests" / "parallel"
size = MIB * 1024 * 1024


def remote_sizes():
    out = subprocess.run([CLI, "remote", "ls", "_drime-od-tests/parallel"], capture_output=True, text=True, encoding="utf-8").stdout
    return {l.split("\t")[0]: int(l.split("\t")[2]) for l in out.splitlines() if l.strip()}


D.mkdir(parents=True, exist_ok=True)
time.sleep(8)
blob = os.urandom(size)
t0 = time.time()
for i in range(N):
    (D / f"p{i}.bin").write_bytes(blob[i:] + blob[:i])  # different content per file
while True:
    r = remote_sizes()
    if all(r.get(f"p{i}.bin") == size for i in range(N)):
        break
    time.sleep(1)
up = time.time() - t0
print(f"upload   {N} x {MIB} MiB in {up:.1f}s = {N * size * 8 / up / 1e6:.0f} Mbit/s total", flush=True)

time.sleep(5)
for i in range(N):
    subprocess.run([CLI, "free", str(D / f"p{i}.bin")], capture_output=True)
time.sleep(20)
done = []


def read(i):
    with open(D / f"p{i}.bin", "rb") as f:
        while f.read(8 * 1024 * 1024):
            pass
    done.append(i)


ts = [threading.Thread(target=read, args=(i,)) for i in range(N)]
t0 = time.time()
for t in ts:
    t.start()
for t in ts:
    t.join()
dn = time.time() - t0
print(f"download {N} x {MIB} MiB in {dn:.1f}s = {N * size * 8 / dn / 1e6:.0f} Mbit/s total", flush=True)

# single file for comparison
subprocess.run([CLI, "free", str(D / "p0.bin")], capture_output=True)
time.sleep(20)
t0 = time.time()
read(0)
one = time.time() - t0
print(f"download 1 x {MIB} MiB in {one:.1f}s = {size * 8 / one / 1e6:.0f} Mbit/s (one file alone)", flush=True)
subprocess.run([CLI, "remote", "rm", "_drime-od-tests"], capture_output=True)
