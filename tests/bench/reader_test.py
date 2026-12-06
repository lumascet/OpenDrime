"""Does the reader matter? Same online-only 500 MiB file read three ways through OpenDrime."""
import hashlib
import os
import shutil
import subprocess
import time
from pathlib import Path
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)

REPO = Path(__file__).resolve().parents[2]
CLI = REPO / "target" / "release" / "drime-od.exe"
LOCAL = Path(os.environ["USERPROFILE"]) / "DrimeOD" / "Drive" / "_drime-od-reader"
MiB = 1024 * 1024


def remote_size(name):
    r = subprocess.run([str(CLI), "remote", "ls", "_drime-od-reader"], capture_output=True, text=True, encoding="utf-8")
    for l in r.stdout.splitlines():
        n, _, s, _ = l.split("\t")
        if n == name:
            return int(s)


def free(p):
    subprocess.run([str(CLI), "free", str(p)], capture_output=True)
    while not (os.stat(p).st_file_attributes & 0x400000):
        time.sleep(0.2)


LOCAL.mkdir(parents=True, exist_ok=True)
time.sleep(6)
data = os.urandom(500 * MiB)
want = hashlib.sha256(data).hexdigest()
p = LOCAL / "big.bin"
p.write_bytes(data)
del data
while remote_size("big.bin") != 500 * MiB:
    time.sleep(1)
tmp = REPO / "target" / "_reader_copy.bin"
for label, fn in [
    ("python 4 MiB reads", lambda: hashlib.sha256(open(p, "rb").read()).hexdigest()),
    ("python 64 MiB reads", lambda: (lambda h: [h.update(b) for b in iter(lambda f=open(p, "rb"): f.read(64 * MiB), b"")] and h.hexdigest())(hashlib.sha256())),
    ("Windows copy (cmd copy)", lambda: subprocess.run(["cmd", "/c", "copy", "/y", str(p), str(tmp)], capture_output=True) and None),
]:
    free(p)
    time.sleep(20)  # let OpenDrime's 15 s in-memory window cache expire: every read must hit the network
    t = time.time()
    r = fn()
    s = time.time() - t
    ok = "" if r is None else ("OK" if r == want else "MISMATCH")
    print(f"{label:<26} {s:5.1f} s = {500 * 8.388 / s:4.0f} Mbit/s {ok}", flush=True)
tmp.unlink(missing_ok=True)
subprocess.run([str(CLI), "remote", "rm", "_drime-od-reader"], capture_output=True)
