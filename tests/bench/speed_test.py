"""Upload/download throughput through the running drime-od app (Drive area).

Writes a random file into Drive/_drime-od-speed, times until Drime reports its full size
(upload), then frees it and times a cold read (download = hydration). Cleans up afterwards.

    python tests/speed_test.py [MiB]
"""
import hashlib
import os
import subprocess
import sys
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
CLI = REPO / "target" / "release" / "drime-od.exe"
LOCAL = Path(os.environ["USERPROFILE"]) / "DrimeOD" / "Drive" / "_drime-od-speed"
MiB = 1024 * 1024


def cli(*a):
    return subprocess.run([str(CLI), *map(str, a)], capture_output=True, text=True, encoding="utf-8", check=True).stdout


def remote_size(name):
    r = subprocess.run([str(CLI), "remote", "ls", "_drime-od-speed"], capture_output=True, text=True, encoding="utf-8")
    for line in r.stdout.splitlines():
        n, _, s, _ = line.split("\t")
        if n == name:
            return int(s)
    return None


def main():
    size = int(sys.argv[1]) * MiB if len(sys.argv) > 1 else 200 * MiB
    LOCAL.mkdir(parents=True, exist_ok=True)
    time.sleep(6)  # let the folder reach Drime first
    data = os.urandom(size)
    want = hashlib.sha256(data).hexdigest()
    p = LOCAL / f"speed-{size // MiB}mib.bin"
    t0 = time.time()
    p.write_bytes(data)
    while remote_size(p.name) != size:
        time.sleep(0.5)
    up = time.time() - t0 - 3.0  # minus the 3 s quiet period before an upload starts
    print(f"upload   {size / MiB:.0f} MiB in {up:5.1f} s  = {size / MiB / up:6.1f} MiB/s  ({size * 8 / 1e6 / up:6.0f} Mbit/s)", flush=True)

    cli("free", p)
    while not (os.stat(p).st_file_attributes & 0x400000):
        time.sleep(0.2)
    t0 = time.time()
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(4 * MiB), b""):
            h.update(b)
    down = time.time() - t0
    ok = "OK" if h.hexdigest() == want else "HASH MISMATCH"
    print(f"download {size / MiB:.0f} MiB in {down:5.1f} s  = {size / MiB / down:6.1f} MiB/s  ({size * 8 / 1e6 / down:6.0f} Mbit/s)  {ok}", flush=True)

    cli("remote", "rm", "_drime-od-speed")
    while LOCAL.exists():
        time.sleep(1)


if __name__ == "__main__":
    main()
