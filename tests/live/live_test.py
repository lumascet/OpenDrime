"""Live end-to-end tests for drime-od against a real Drime account.

Requires the desktop app (or `drime-od run`) to be running and signed in. Everything happens in
Drive/_drime-od-tests (local and on Drime) and is moved to the Drime trash at the end.

    python tests/live_test.py [--keep] [--only T05,T06]
"""
import argparse
import re
import ctypes
import hashlib
import os
import random
import shutil
import subprocess
import sys
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)
import time
import traceback
from ctypes import wintypes
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
CLI = REPO / "target" / "release" / "drime-od.exe"
APP = REPO / "target" / "fast" / "drime-od-app.exe"
DRIVE = Path(os.environ["USERPROFILE"]) / "DrimeOD" / "Drive"
NAME = "_drime-od-tests"
LOCAL = DRIVE / NAME
REMOTE = NAME
WAIT = int(os.environ.get("DRIME_OD_TEST_WAIT", "90"))  # (a refresh takes minutes with 100,000s of entries) seconds to wait for propagation (remote refresh interval is 15 s during tests)
MiB = 1024 * 1024
RECALL_ON_DATA_ACCESS = 0x400000

results = []


# ------------------------------------------------------------------ helpers

def cli(*args, check=True):
    r = subprocess.run([str(CLI), *map(str, args)], capture_output=True, text=True, encoding="utf-8")
    if check and r.returncode != 0:
        raise RuntimeError(f"drime-od {' '.join(map(str, args))}: {r.stderr.strip()[-400:]}")
    return r.stdout


def rls(path=""):
    """Remote listing: {name: (type, size, id)}; None if the folder doesn't exist."""
    r = subprocess.run([str(CLI), "remote", "ls", path], capture_output=True, text=True, encoding="utf-8")
    if r.returncode != 0:
        if "not found" in r.stderr:
            return None
        raise RuntimeError(r.stderr.strip()[-300:])
    out = {}
    for line in r.stdout.splitlines():
        n, t, s, i = line.split("\t")
        out[n] = (t, int(s), int(i))
    return out


def rpath(*parts):
    return "/".join([REMOTE, *parts])


def until(cond, timeout=WAIT, every=1.5, what="condition"):
    if timeout >= 60:
        timeout = max(timeout, WAIT)
    t0 = time.time()
    last = None
    while time.time() - t0 < timeout:
        try:
            v = cond()
            if v:
                return v
            last = v
        except Exception as e:  # noqa: BLE001
            last = e
        time.sleep(every)
    raise AssertionError(f"timed out after {timeout}s waiting for {what} (last: {last!r})")


def sha(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(MiB), b""):
            h.update(b)
    return h.hexdigest()


def sha_bytes(b):
    return hashlib.sha256(b).hexdigest()


def write(p, data):
    p = Path(p)
    p.parent.mkdir(parents=True, exist_ok=True)
    with open(p, "wb") as f:
        f.write(data)
    return data


def attrs(p):
    return os.stat(p).st_file_attributes


def dehydrated(p):
    return bool(attrs(p) & RECALL_ON_DATA_ACCESS)


def free(p):
    cli("free", p)
    until(lambda: dehydrated(p), 20, 0.5, f"{p.name} dehydrated")


def remote_size(*parts):
    *d, n = parts
    l = rls(rpath(*d))
    return None if l is None or n not in l else l[n][1]


def remote_sha(*parts):
    tmp = REPO / "target" / "_remote_get.bin"
    cli("remote", "get", rpath(*parts), tmp)
    try:
        return sha(tmp)
    finally:
        tmp.unlink(missing_ok=True)


def wait_remote(*parts, size=None, gone=False):
    *d, n = parts
    def ok():
        l = rls(rpath(*d))
        if gone:
            return l is None or n not in l
        return l is not None and n in l and (size is None or l[n][1] == size)
    until(ok, what=f"remote {'/'.join(parts)} {'gone' if gone else 'present'}")


def rnd(n, seed):
    return random.Random(seed).randbytes(n)


def log_tail(n=6):
    p = Path(os.environ["APPDATA"]) / "drime-od" / "drime-od.log"
    return "\n".join(p.read_text(encoding="utf-8", errors="replace").splitlines()[-n:])


# exclusive file lock (no sharing), like an app holding a document open
k32 = ctypes.WinDLL("kernel32", use_last_error=True)
k32.CreateFileW.restype = wintypes.HANDLE
k32.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE]


def open_exclusive(p):
    h = k32.CreateFileW(str(p), 0x40000000 | 0x80000000, 0, None, 2, 0x80, None)  # GENERIC_RW, no share, CREATE_ALWAYS
    if h in (None, wintypes.HANDLE(-1).value):
        raise OSError(ctypes.get_last_error())
    return h


def write_handle(h, data):
    n = wintypes.DWORD()
    assert k32.WriteFile(h, data, len(data), ctypes.byref(n), None)


# ------------------------------------------------------------------ tests

TESTS = []


def test(tid, title):
    def deco(f):
        TESTS.append((tid, title, f))
        return f
    return deco


@test("T01", "create test folder locally -> folder on Drime")
def t01():
    LOCAL.mkdir(exist_ok=True)
    until(lambda: NAME in (rls("") or {}), what="test folder in the Drime root")


SIZES = [0, 1, 4095, 4096, 4097, 65535, 65536, 65537, 5 * MiB - 1, 5 * MiB, 5 * MiB + 1, 25 * MiB + 3]
SIZE_SHA = {}


@test("T02", f"upload {len(SIZES)} files at block/part boundaries (0 B .. 25 MiB, small + multipart)")
def t02():
    d = LOCAL / "sizes"
    d.mkdir()
    for s in SIZES:
        SIZE_SHA[s] = sha_bytes(write(d / f"f{s}.bin", rnd(s, s)))
    for s in SIZES:
        wait_remote("sizes", f"f{s}.bin", size=s)


@test("T03", "round trip: free every file, read back from Drime, compare SHA-256")
def t03():
    d = LOCAL / "sizes"
    for s in SIZES:
        p = d / f"f{s}.bin"
        if s:
            free(p)
        got = sha(p)
        assert got == SIZE_SHA[s], f"f{s}.bin: hash mismatch after hydration"


@test("T04", "Drime has the exact bytes (independent download of 5 MiB+1 and 25 MiB files)")
def t04():
    for s in (5 * MiB + 1, 25 * MiB + 3):
        assert remote_sha("sizes", f"f{s}.bin") == SIZE_SHA[s], f"remote f{s}.bin differs"


@test("T05", "partial read of a dehydrated 25 MiB file (random offsets) is correct")
def t05():
    p = LOCAL / "sizes" / f"f{25 * MiB + 3}.bin"
    free(p)
    ref = rnd(25 * MiB + 3, 25 * MiB + 3)
    rng = random.Random(7)
    with open(p, "rb") as f:
        for off in [0, 4095, 13_000_123, 25 * MiB - 10, 25 * MiB + 3 - 1] + [rng.randrange(25 * MiB) for _ in range(5)]:
            f.seek(off)
            n = min(1000, len(ref) - off)
            assert f.read(n) == ref[off:off + n], f"bytes at {off} differ"


NAMES = ["Ünïcødé – тест ✓.txt", "emoji 📁 notes 😀.md", "a#b%c&d+e[f]g{h}.txt", "x" * 180 + ".txt", "space in name.txt", ".hidden-dotfile"]


@test("T06", "special file names (unicode, emoji, symbols, 184 chars, dotfile)")
def t06():
    d = LOCAL / "names"
    d.mkdir()
    for i, n in enumerate(NAMES):
        write(d / n, f"name test {i}\n".encode())
    def ok():
        l = rls(rpath("names")) or {}
        return all(n in l for n in NAMES)
    until(ok, what="all special names on Drime")


@test("T07", "nested folders created together with files (a/b/c)")
def t07():
    for rel in ["tree/a/x.txt", "tree/a/b/y.txt", "tree/a/b/c/z.txt"]:
        write(LOCAL / rel, rel.encode())
    wait_remote("tree", "a", "b", "c", "z.txt")
    wait_remote("tree", "a", "x.txt")


@test("T08", "rename a file (same Drime entry, no re-upload)")
def t08():
    before = rls(rpath("tree", "a"))["x.txt"][2]
    os.rename(LOCAL / "tree/a/x.txt", LOCAL / "tree/a/x-renamed.txt")
    wait_remote("tree", "a", "x-renamed.txt")
    wait_remote("tree", "a", "x.txt", gone=True)
    time.sleep(8)
    after = rls(rpath("tree", "a"))["x-renamed.txt"][2]
    assert before == after, f"renamed file was re-uploaded (id {before} -> {after})"


@test("T09", "case-only rename (y.txt -> Y.txt)")
def t09():
    os.rename(LOCAL / "tree/a/b/y.txt", LOCAL / "tree/a/b/Y.txt")
    until(lambda: "Y.txt" in (rls(rpath("tree", "a", "b")) or {}), what="Y.txt on Drime")


@test("T10", "rename a folder with contents (a -> a2)")
def t10():
    os.rename(LOCAL / "tree/a", LOCAL / "tree/a2")
    wait_remote("tree", "a2", "b", "c", "z.txt")
    wait_remote("tree", "a", gone=True)


@test("T11", "move a file to another folder")
def t11():
    os.rename(LOCAL / "tree/a2/b/c/z.txt", LOCAL / "tree/a2/z.txt")
    wait_remote("tree", "a2", "z.txt")
    wait_remote("tree", "a2", "b", "c", "z.txt", gone=True)


@test("T12", "move a folder (a2/b -> tree/b)")
def t12():
    os.rename(LOCAL / "tree/a2/b", LOCAL / "tree/b")
    wait_remote("tree", "b", "c")
    wait_remote("tree", "a2", "b", gone=True)


@test("T13", "edit a hydrated file -> Drime has the new content, one entry")
def t13():
    p = LOCAL / "edit.txt"
    write(p, b"version 1\n")
    wait_remote("edit.txt", size=10)
    time.sleep(4)
    write(p, b"version 2, longer\n")
    wait_remote("edit.txt", size=18)
    assert remote_sha("edit.txt") == sha_bytes(b"version 2, longer\n")


@test("T14", "append to a dehydrated file")
def t14():
    p = LOCAL / "edit.txt"
    free(p)
    with open(p, "ab") as f:
        f.write(b"appended\n")
    want = b"version 2, longer\nappended\n"
    wait_remote("edit.txt", size=len(want))
    assert remote_sha("edit.txt") == sha_bytes(want)


@test("T15", "delete a file -> gone on Drime")
def t15():
    os.remove(LOCAL / "tree/a2/z.txt")
    wait_remote("tree", "a2", "z.txt", gone=True)


@test("T16", "delete a folder with contents")
def t16():
    shutil.rmtree(LOCAL / "tree/b")
    wait_remote("tree", "b", gone=True)


@test("T17", "temp/lock files are not uploaded (~$x.docx, x.tmp, desktop.ini)")
def t17():
    for n in ["~$report.docx", "scratch.tmp", "desktop.ini"]:
        write(LOCAL / n, b"ignore me")
    write(LOCAL / "control.txt", b"uploaded")
    wait_remote("control.txt")
    time.sleep(5)
    l = rls(rpath()) or {}
    bad = [n for n in ["~$report.docx", "scratch.tmp", "desktop.ini"] if n in l]
    assert not bad, f"uploaded: {bad}"


@test("T18", "file held open exclusively is uploaded only after it is closed")
def t18():
    p = LOCAL / "locked.bin"
    h = open_exclusive(p)
    try:
        write_handle(h, b"L" * 100_000)
        time.sleep(12)
        assert remote_size("locked.bin") is None, "uploaded while still locked"
    finally:
        k32.CloseHandle(h)
    wait_remote("locked.bin", size=100_000)


@test("T19", "copy a dehydrated file inside the folder -> copy uploaded, same bytes")
def t19():
    src = LOCAL / "sizes" / f"f{5 * MiB + 1}.bin"
    free(src)
    shutil.copyfile(src, LOCAL / "copy-of-5mib.bin")
    wait_remote("copy-of-5mib.bin", size=5 * MiB + 1)
    assert remote_sha("copy-of-5mib.bin") == SIZE_SHA[5 * MiB + 1]


@test("T20", "move a file in from outside the sync folder -> uploaded")
def t20():
    outside = REPO / "target" / "_outside.txt"
    write(outside, b"came from outside\n")
    shutil.move(outside, LOCAL / "from-outside.txt")
    wait_remote("from-outside.txt", size=18)


@test("T21", "move a file out of the sync folder -> trashed on Drime, file kept locally")
def t21():
    dest = REPO / "target" / "_moved-out.txt"
    dest.unlink(missing_ok=True)
    shutil.move(LOCAL / "from-outside.txt", dest)
    wait_remote("from-outside.txt", gone=True)
    assert dest.read_bytes() == b"came from outside\n"
    dest.unlink()


@test("T22", "remote: new file on Drime appears locally as an online-only placeholder")
def t22():
    src = REPO / "target" / "_remote_new.bin"
    data = write(src, rnd(3 * MiB + 5, 22))
    cli("remote", "put", src, rpath("remote-new.bin"))
    src.unlink()
    p = LOCAL / "remote-new.bin"
    until(lambda: p.exists(), what="placeholder for remote-new.bin")
    assert dehydrated(p), "new remote file should not be downloaded until opened"
    assert p.stat().st_size == len(data)
    assert sha(p) == sha_bytes(data)


@test("T23", "remote: new folder with a file")
def t23():
    cli("remote", "mkdir", rpath("remote-dir"))
    src = REPO / "target" / "_rd.txt"
    write(src, b"inside remote dir\n")
    cli("remote", "put", src, rpath("remote-dir", "inner.txt"))
    src.unlink()
    p = LOCAL / "remote-dir" / "inner.txt"
    until(lambda: p.exists(), what="remote-dir/inner.txt locally")
    assert p.read_bytes() == b"inside remote dir\n"


@test("T24", "remote: rename -> renamed locally")
def t24():
    before = rls(rpath())["remote-new.bin"][2]
    cli("remote", "rename", rpath("remote-new.bin"), "remote-renamed.bin")
    until(lambda: (LOCAL / "remote-renamed.bin").exists() and not (LOCAL / "remote-new.bin").exists(), what="local rename")
    time.sleep(8)
    assert rls(rpath())["remote-renamed.bin"][2] == before, "remote rename caused a re-upload"


@test("T25", "remote: move into a folder -> moved locally")
def t25():
    cli("remote", "mv", rpath("remote-renamed.bin"), rpath("remote-dir"))
    until(lambda: (LOCAL / "remote-dir" / "remote-renamed.bin").exists() and not (LOCAL / "remote-renamed.bin").exists(), what="local move")


@test("T26", "remote: delete -> removed locally")
def t26():
    cli("remote", "rm", rpath("remote-dir", "inner.txt"))
    until(lambda: not (LOCAL / "remote-dir" / "inner.txt").exists(), what="local delete")


@test("T27", "remote: content replaced (new entry, same name) -> local file has new content")
def t27():
    p = LOCAL / "remote-dir" / "remote-renamed.bin"
    _ = sha(p)  # hydrate the old version
    cli("remote", "rm", rpath("remote-dir", "remote-renamed.bin"))
    src = REPO / "target" / "_v2.bin"
    data = write(src, b"second version " * 1000)
    cli("remote", "put", src, rpath("remote-dir", "remote-renamed.bin"))
    src.unlink()
    until(lambda: p.exists() and p.stat().st_size == len(data), what="new version locally")
    assert sha(p) == sha_bytes(data)


@test("T28", "conflict: edited locally while deleted on Drime -> local edit survives and is re-uploaded")
def t28():
    p = LOCAL / "conflict.txt"
    write(p, b"original\n")
    wait_remote("conflict.txt")
    time.sleep(4)
    # stop remote->local races: delete remotely, then immediately edit locally
    cli("remote", "rm", rpath("conflict.txt"))
    write(p, b"edited locally after remote delete\n")
    until(lambda: remote_size("conflict.txt") == len(b"edited locally after remote delete\n"), what="conflict.txt re-uploaded with local content")
    assert p.read_bytes() == b"edited locally after remote delete\n"


@test("T29", "bulk: 150 small files at once")
def t29():
    d = LOCAL / "bulk"
    d.mkdir()
    t0 = time.time()
    for i in range(150):
        write(d / f"n{i:03}.txt", f"bulk {i}\n".encode())
    until(lambda: len(rls(rpath("bulk")) or {}) == 150, timeout=400, every=4, what="150 files on Drime")
    print(f"      150 files uploaded in {time.time() - t0:.0f}s")


@test("T30", "restart: changes made while the app is closed are picked up")
def t30():
    subprocess.run(["taskkill", "/IM", APP.name, "/F"], capture_output=True)
    time.sleep(2)
    # with the provider gone, plain file creation still works
    write(LOCAL / "while-closed.txt", b"created while closed\n")
    src = REPO / "target" / "_rw.txt"
    write(src, b"remote while closed\n")
    cli("remote", "put", src, rpath("remote-while-closed.txt"))
    src.unlink()
    subprocess.Popen([str(APP), "--hidden"], creationflags=0x00000008)  # DETACHED_PROCESS
    wait_remote("while-closed.txt", size=21)
    until(lambda: (LOCAL / "remote-while-closed.txt").exists(), what="remote change after restart")


@test("T31", "a protected folder is never synced locally")
def t31():
    # DRIME_OD_TEST_PROTECTED: a Drive folder that is in the protected list of the settings, e.g.
    # backups/datastore. Whatever the local folder is called (duplicates show as "name (2)"), it
    # must never be here.
    prot = os.environ.get("DRIME_OD_TEST_PROTECTED", "").strip("/")
    if not prot:
        print("   (skipped: set DRIME_OD_TEST_PROTECTED to a protected Drive folder)")
        return
    top, *rest = prot.split("/")
    for d in os.listdir(DRIVE):
        if d.lower().startswith(top.lower()):
            assert not rest or not (DRIVE / d / Path(*rest)).exists(), f"{d}/{'/'.join(rest)} exists locally!"
    parent, _, name = prot.rpartition("/")
    l = rls(parent) or {}
    assert name in l, f"{prot} missing on Drime?!"


@test("T32", "no errors in the engine log during the run")
def t32():
    p = Path(os.environ["APPDATA"]) / "drime-od" / "drime-od.log"
    lines = p.read_text(encoding="utf-8", errors="replace").splitlines()
    start = [i for i, l in enumerate(lines) if "TESTRUN-START" in l]
    seg = lines[start[-1]:] if start else lines[-2000:]
    errs = [l for l in seg if " ERROR " in l]
    assert not errs, "\n".join(errs[-8:])


# ------------------------------------------------------------------ runner

def cleanup():
    print(f"cleanup: moving Drive/{LOCAL.name} to the Drime trash")
    if rls(rpath()) is not None:
        cli("remote", "rm", rpath())
    accepted = False

    def gone():
        nonlocal accepted
        if not LOCAL.exists():
            return True
        # with little else in Drive, the app holds the loss of the whole folder: confirm it, but only
        # when everything it misses is in the test folder
        m = re.search(r"(\d+) of \d+ items in Drive suddenly disappeared from Drime's list \(Drive\\" + re.escape(LOCAL.name) + r": (\d+)\)", log_tail(3), re.I)
        if m and m[1] == m[2] and not accepted:
            accepted = True
            cli("accept-missing")
        return False

    until(gone, timeout=WAIT, what="local test folder removed")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--only")
    a = ap.parse_args()
    only = set(a.only.split(",")) if a.only else None
    if rls(rpath()) is not None or LOCAL.exists():
        print("leftover test folder found; cleaning it first")
        cleanup()
    logp = Path(os.environ["APPDATA"]) / "drime-od" / "drime-od.log"
    with open(logp, "a", encoding="utf-8") as f:
        f.write(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} TESTRUN-START\n")
    for tid, title, fn in TESTS:
        if only and tid not in only and tid != "T01":
            continue
        t0 = time.time()
        try:
            fn()
            results.append((tid, title, "PASS", "", time.time() - t0))
            print(f"PASS {tid} {title} ({time.time() - t0:.1f}s)", flush=True)
        except Exception as e:  # noqa: BLE001
            detail = f"{type(e).__name__}: {e}"
            results.append((tid, title, "FAIL", detail, time.time() - t0))
            print(f"FAIL {tid} {title}\n     {detail}\n     log: {log_tail(3)}", flush=True)
            if os.environ.get("DRIME_OD_TEST_TRACE"):
                traceback.print_exc()
    if not a.keep:
        try:
            cleanup()
        except Exception as e:  # noqa: BLE001
            print(f"cleanup failed: {e}")
    passed = sum(1 for r in results if r[2] == "PASS")
    print(f"\n{passed}/{len(results)} passed")
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
