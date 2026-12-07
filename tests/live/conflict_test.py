"""Conflict center semantics: create a real "(local conflict)" copy, resolve it the way
"Keep mine" does (write the copy into the original, delete the copy), check Drime.
Uses Drive/_drime-od-conflict and removes it at the end.
"""
import os
import subprocess
import sys
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
CLI = str(REPO / "target" / "release" / "drime-od.exe")
APP = str(REPO / "target" / "fast" / "drime-od-app.exe")
LOG = Path(os.environ["APPDATA"]) / "drime-od" / "drime-od.log"
D = Path(os.environ["USERPROFILE"]) / "DrimeOD" / "Drive" / "_drime-od-conflict"
ok = True


def cli(*a):
    return subprocess.run([CLI, *a], capture_output=True, text=True, encoding="utf-8").stdout


def names():
    return {l.split("\t")[0]: l.split("\t") for l in cli("remote", "ls", "_drime-od-conflict").splitlines() if l.strip()}


def until(cond, t=180):
    end = time.time() + t
    while time.time() < end:
        try:
            if cond():
                return True
        except Exception:
            pass
        time.sleep(3)
    return False


def check(name, r):
    global ok
    print("PASS" if r else "FAIL", name, flush=True)
    ok &= bool(r)


D.mkdir(parents=True, exist_ok=True)
(D / "other.txt").write_bytes(b"THEIRS: renamed on Drime\n")
until(lambda: "other.txt" in names())
time.sleep(70)
subprocess.run(["taskkill", "/IM", "drime-od-app.exe", "/F"], capture_output=True)
time.sleep(3)
try:
    (D / "clash.txt").write_bytes(b"MINE: new here, longer content\n")
    cli("remote", "rename", "_drime-od-conflict/other.txt", "clash.txt")
finally:
    n = len(LOG.read_text(encoding="utf-8", errors="replace").splitlines())
    subprocess.Popen([APP, "--hidden"], creationflags=0x00000008)
    until(lambda: "initial sync done" in "".join(LOG.read_text(encoding="utf-8", errors="replace").splitlines()[n:]))
copy = D / "clash (local conflict).txt"
check("a conflict copy exists here and on Drime", until(lambda: copy.exists() and copy.name in names()))

# "Keep mine": the copy's content becomes the next version of the original
data = copy.read_bytes()
(D / "clash.txt").write_bytes(data)
copy.unlink()
check("keep mine: the original on Drime has my content", until(lambda: names().get("clash.txt", [0, 0, "0"])[2] == str(len(data))))
check("keep mine: the conflict copy is gone on Drime", until(lambda: copy.name not in names()))
vs = cli("remote", "versions", "_drime-od-conflict/clash.txt")
check("keep mine: Drime's version is kept in the version history", str(len(b"THEIRS: renamed on Drime\n")) in vs)

cli("remote", "rm", "_drime-od-conflict")
until(lambda: not D.exists(), 120)
sys.exit(0 if ok else 1)
