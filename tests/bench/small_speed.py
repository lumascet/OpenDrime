"""Many small files through the running OpenDrime app (Drive area).

Writes N files into Drive/_drime-od-small, times until Drime has all of them (upload), then frees
them and reads them all back with P parallel readers (download = hydration), checking content.

    python tests/small_speed.py [N] [KiB] [P]
"""
import hashlib
import os
import subprocess
import sys
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
CLI = REPO / "target" / "release" / "drime-od.exe"
LOCAL = Path(os.environ["USERPROFILE"]) / "DrimeOD" / "Drive" / "_drime-od-small"


def remote_count():
    r = subprocess.run([str(CLI), "remote", "ls", "_drime-od-small"], capture_output=True, text=True, encoding="utf-8")
    return len([l for l in r.stdout.splitlines() if l.strip()]) if r.returncode == 0 else 0


def main():
    n = int(sys.argv[1]) if len(sys.argv) > 1 else 300
    kib = int(sys.argv[2]) if len(sys.argv) > 2 else 64
    par = int(sys.argv[3]) if len(sys.argv) > 3 else 32
    LOCAL.mkdir(parents=True, exist_ok=True)
    time.sleep(6)
    want = {}
    t0 = time.time()
    for i in range(n):
        d = os.urandom(kib * 1024)
        (LOCAL / f"s{i:04}.bin").write_bytes(d)
        want[f"s{i:04}.bin"] = hashlib.sha256(d).hexdigest()
    while remote_count() < n:
        time.sleep(1)
    up = time.time() - t0 - 3
    print(f"upload   {n} x {kib} KiB: {up:5.1f} s = {n / up:6.1f} files/s", flush=True)
    subprocess.run([str(CLI), "free", str(LOCAL)], capture_output=True)
    while any(not (os.stat(p).st_file_attributes & 0x400000) for p in LOCAL.iterdir()):
        time.sleep(0.5)
    t0 = time.time()

    def read(name):
        return hashlib.sha256((LOCAL / name).read_bytes()).hexdigest() == want[name]

    with ThreadPoolExecutor(par) as ex:
        ok = sum(ex.map(read, want))
    down = time.time() - t0
    print(f"download {n} x {kib} KiB, {par} readers: {down:5.1f} s = {n / down:6.1f} files/s  ({ok}/{n} correct)", flush=True)
    subprocess.run([str(CLI), "remote", "rm", "_drime-od-small"], capture_output=True)
    while LOCAL.exists():
        time.sleep(1)


if __name__ == "__main__":
    main()
