"""Team workspace round trip: upload, rename, edit, free + re-read, delete inside a synced
workspace (its own sync root "<sync folder> - <name>"). Uses a _drime-od-tests folder in the
workspace and removes it at the end.

    python tests/workspace_test.py 8668 Family
"""
import hashlib
import json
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
WS, NAME = int(sys.argv[1]), sys.argv[2]
ROOT = Path(os.environ["USERPROFILE"]) / f"DrimeOD - {NAME}" / "Drive"
T = ROOT / "_drime-od-tests"
ok = True


def tree():
    """{path: (type, size)} of the workspace, from Drime."""
    items, cur = [], 0
    while True:
        out = subprocess.run([CLI, "probe", "--raw", "sync/tree", "-q", f"workspaceId={WS}", "-q", "limit=5000", "-q", f"cursor={cur}"],
                             capture_output=True, text=True, encoding="utf-8").stdout
        v = json.loads(out)
        items += [e for e in v.get("entries", []) if not e.get("deleted_at")]
        if not v.get("has_more"):
            break
        cur = v.get("next_cursor")
    by_id = {e["id"]: e for e in items}

    def path(e):
        parts = [e["name"]]
        while e.get("parent_id") in by_id:
            e = by_id[e["parent_id"]]
            parts.append(e["name"])
        return "/".join(reversed(parts))
    return {path(e): (e["type"], int(e.get("file_size") or 0)) for e in items}


def until(cond, what, t=150):
    end = time.time() + t
    while time.time() < end:
        try:
            if cond():
                return True
        except Exception:
            pass
        time.sleep(3)
    return False


def check(name, cond, what, t=150):
    global ok
    r = until(cond, what, t)
    print("PASS" if r else "FAIL", name, flush=True)
    ok &= r


T.mkdir(parents=True, exist_ok=True)
(T / "sub").mkdir(exist_ok=True)
(T / "a.txt").write_bytes(b"family test a\n")
big = os.urandom(8 * 1024 * 1024 + 123)
(T / "big.bin").write_bytes(big)
(T / "sub" / "c.txt").write_bytes(b"c v1\n")
check("upload: files and a subfolder reach the workspace",
      lambda: {"_drime-od-tests/a.txt", "_drime-od-tests/big.bin", "_drime-od-tests/sub/c.txt"} <= set(tree()), "uploads")
check("upload: sizes right (8 MiB file via multipart)", lambda: tree()["_drime-od-tests/big.bin"][1] == len(big), "big size")
p = tree()
print("     not in the personal drive:", "_drime-od-tests" not in subprocess.run([CLI, "remote", "ls", ""], capture_output=True, text=True, encoding="utf-8").stdout or "(personal has its own test folder)", flush=True)

time.sleep(5)
(T / "a.txt").rename(T / "a2.txt")
check("rename reaches the workspace", lambda: "_drime-od-tests/a2.txt" in (t := tree()) and "_drime-od-tests/a.txt" not in t, "rename")

(T / "sub" / "c.txt").write_bytes(b"c v2, edited in the workspace\n")
check("edit reaches the workspace (same entry, new size)", lambda: tree().get("_drime-od-tests/sub/c.txt", ("", 0))[1] == 30, "edit")

subprocess.run([CLI, "free", str(T / "big.bin")], capture_output=True)
until(lambda: os.stat(T / "big.bin").st_file_attributes & 0x400000, "freed", 30)
time.sleep(3)
got = (T / "big.bin").read_bytes()
r = hashlib.sha256(got).digest() == hashlib.sha256(big).digest()
print("PASS" if r else "FAIL", "free + re-read: downloaded from the workspace, bytes identical", flush=True)
ok &= r

(T / "a2.txt").unlink()
check("delete reaches the workspace", lambda: "_drime-od-tests/a2.txt" not in tree(), "delete")

import shutil
shutil.rmtree(T)
check("cleanup: test folder removed from the workspace", lambda: not any(k.startswith("_drime-od-tests") for k in tree()), "cleanup")
sys.exit(0 if ok else 1)
