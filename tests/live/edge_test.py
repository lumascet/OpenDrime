"""Edge cases and sync conflicts for drime-od against a real Drime account.

Same setup as live_test.py (app running and signed in). Everything happens in Drive/_drime-od-edge
(and Vault/_drime-od-tests for the cross-area case) and goes to the Drime trash at the end.

    python tests/edge_test.py [--keep] [--only E05,E07]

Conflict policy these tests pin down: no content is ever lost. When both sides change a file, the
local edit becomes the current version and the other one stays in Drime's version history (or as
a second file).
"""
import argparse
import os
import shutil
import subprocess
import sys
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import live_test as L  # noqa: E402  (helpers; their globals are pointed at the edge folder below)
from live_test import MiB, cli, free, rls, rnd, sha, sha_bytes, test, until, write  # noqa: E402

L.NAME = "_drime-od-edge"
L.LOCAL = L.DRIVE / L.NAME
L.REMOTE = L.NAME
L.TESTS.clear()
LOCAL = L.LOCAL
VAULT_T = L.DRIVE.parent / "Vault" / "_drime-od-tests"
TMP = L.REPO / "target" / "_edge_tmp"
TMP.mkdir(exist_ok=True)


def rp(*parts):
    return L.rpath(*parts)


def remote_put(data, *parts):
    src = TMP / "put.bin"
    write(src, data)
    cli("remote", "put", src, rp(*parts))


def remote_replace(data, *parts):
    src = TMP / "replace.bin"
    write(src, data)
    cli("remote", "replace", src, rp(*parts))


def remote_bytes(*parts):
    dst = TMP / "get.bin"
    cli("remote", "get", rp(*parts), dst)
    return dst.read_bytes()


def versions(*parts):
    """[(version id, size)] of a file's older versions."""
    out = []
    for line in cli("remote", "versions", rp(*parts)).splitlines():
        v, s, *_ = line.split("\t")
        out.append((v, int(s)))
    return out


def entry(*parts):
    *d, n = parts
    l = rls(rp(*d)) or {}
    return l.get(n)


def synced(p, *parts):
    """wait until the local file's bytes are on Drime under that path"""
    data = Path(p).read_bytes()
    until(lambda: (e := entry(*parts)) is not None and e[1] == len(data), what=f"{'/'.join(parts)} uploaded")
    time.sleep(4)
    return entry(*parts)[2]


def stable(cond, secs=25, what="state"):
    """cond must hold now and keep holding for `secs` (no flip-flopping)"""
    until(cond, what=what)
    t0 = time.time()
    while time.time() - t0 < secs:
        assert cond(), f"{what} did not stay true"
        time.sleep(3)


def local_names(d):
    return sorted(x.name for x in Path(d).iterdir()) if Path(d).exists() else []


def remote_names(*d):
    return sorted((rls(rp(*d)) or {}).keys())


# ------------------------------------------------------------------ setup

@test("E00", "create the edge test folder")
def e00():
    LOCAL.mkdir()
    until(lambda: rls(rp()) is not None, what="edge folder on Drime")


# ------------------------------------------------------------------ both sides change the same thing

@test("E01", "conflict: edited on Drime and here at the same time -> local edit wins, Drime's edit kept as a version")
def e01():
    p = LOCAL / "conflict.txt"
    write(p, b"v1 local.\n")  # 10 B
    synced(p, "conflict.txt")
    remote_replace(b"v2 from other device\n", "conflict.txt")  # 21 B, in place
    write(p, b"v3 edited here at the same time\n")  # 32 B
    stable(lambda: entry("conflict.txt")[1] == 32 and p.read_bytes().startswith(b"v3"), what="local edit is current on Drime and here")
    sizes = [s for _, s in versions("conflict.txt")]
    assert 21 in sizes, f"Drime's concurrent edit is lost (versions: {sizes})"


@test("E02", "remote in-place edit of a hydrated, unchanged file -> local copy updated")
def e02():
    p = LOCAL / "inplace.txt"
    write(p, b"before\n")
    eid = synced(p, "inplace.txt")
    new = b"after: changed on another device\n"
    remote_replace(new, "inplace.txt")
    until(lambda: p.stat().st_size == len(new) and sha(p) == sha_bytes(new), what="local update")
    assert entry("inplace.txt")[2] == eid, "entry id changed"


@test("E03", "remote in-place edit with the SAME size of a dehydrated file -> reading gives the new bytes")
def e03():
    p = LOCAL / "samesize.bin"
    a, b = rnd(300_000, 31), rnd(300_000, 32)
    write(p, a)
    synced(p, "samesize.bin")
    free(p)
    remote_replace(b, "samesize.bin")
    time.sleep(75)  # one remote refresh
    assert sha(p) == sha_bytes(b), "read stale bytes after a same-size remote edit"


@test("E04", "same new name created here and on Drime at once -> both contents survive")
def e04():
    a, b = b"created here\n", b"created on the other device, longer\n"
    remote_put(b, "both.txt")
    write(LOCAL / "both.txt", a)
    time.sleep(90)
    contents = {}
    for n in remote_names():
        if n.startswith("both"):
            contents[n] = remote_bytes(n)
    vs = [s for _, s in versions("both.txt")] if "both.txt" in contents else []
    have_a = a in contents.values()
    have_b = b in contents.values() or len(b) in vs
    assert have_a and have_b, f"lost content: files {list(contents)} versions {vs}"
    assert sorted(contents) == sorted(n for n in local_names(LOCAL) if n.startswith("both")), \
        f"local {local_names(LOCAL)} vs Drime {sorted(contents)}"


@test("E05", "renamed here while edited on Drime -> new name on Drime, with the new content")
def e05():
    p = LOCAL / "ren-edit.txt"
    write(p, b"original\n")
    synced(p, "ren-edit.txt")
    new = b"edited on Drime while renamed here\n"
    remote_replace(new, "ren-edit.txt")
    q = LOCAL / "ren-edit-renamed.txt"
    p.rename(q)
    until(lambda: entry("ren-edit-renamed.txt") is not None and entry("ren-edit.txt") is None, what="rename on Drime")
    until(lambda: q.stat().st_size == len(new) and q.read_bytes() == new, what="remote content locally")


@test("E06", "renamed on Drime and here to different names -> one file, same name on both sides")
def e06():
    p = LOCAL / "dual.txt"
    write(p, b"dual rename\n")
    synced(p, "dual.txt")
    cli("remote", "rename", rp("dual.txt"), "dual-remote.txt")
    p.rename(LOCAL / "dual-local.txt")
    def agree():
        r = [n for n in remote_names() if n.startswith("dual")]
        l = [n for n in local_names(LOCAL) if n.startswith("dual")]
        return len(r) == 1 and r == l
    stable(agree, what="one dual* file with the same name on both sides")


@test("E07", "deleted here while edited on Drime -> Drime's edit is not lost (trash or kept)")
def e07():
    p = LOCAL / "del-edit.txt"
    write(p, b"to be deleted\n")
    eid = synced(p, "del-edit.txt")
    new = b"edited remotely right before the local delete\n"
    remote_replace(new, "del-edit.txt")
    p.unlink()
    time.sleep(20)
    # acceptable: still on Drime (and back here), or in the Drime trash with the edit as its content
    if entry("del-edit.txt") is None:
        cli("remote", "restore", eid)  # proves it is recoverable
        until(lambda: entry("del-edit.txt") is not None, what="restored from the trash")
    assert remote_bytes("del-edit.txt") == new, "Drime's edit is lost"
    cli("remote", "rm", rp("del-edit.txt"))


@test("E08", "Drime folder deleted while a new file is written into it here -> the file is on Drime or in its trash")
def e08():
    d = LOCAL / "vanish"
    write(d / "old.txt", b"old\n")
    synced(d / "old.txt", "vanish", "old.txt")
    fid = entry("vanish")[2]
    cli("remote", "rm", rp("vanish"))
    data = write(d / "fresh.txt", b"written while the folder was deleted on Drime\n")
    time.sleep(100)  # upload + a remote refresh
    # either the folder was kept (fresh.txt was only here when the refresh saw the delete) and
    # fresh.txt is on Drime, or fresh.txt went up into the deleted folder and is in the trash with it
    if (e := entry("vanish", "fresh.txt")) is not None and e[1] == len(data):
        assert (d / "fresh.txt").read_bytes() == data
        return
    assert not d.exists() or not (d / "fresh.txt").exists(), "fresh.txt here but not on Drime"
    cli("remote", "restore", fid)
    until(lambda: entry("vanish", "fresh.txt") is not None, what="fresh.txt restored with its folder")
    assert remote_bytes("vanish", "fresh.txt") == data
    cli("remote", "rm", rp("vanish"))


@test("E09", "folder renamed on Drime while a file in it is being edited here -> edit lands in the renamed folder")
def e09():
    d = LOCAL / "fold-a"
    p = d / "doc.txt"
    write(p, b"doc v1\n")
    synced(p, "fold-a", "doc.txt")
    cli("remote", "rename", rp("fold-a"), "fold-b")
    write(p, b"doc v2, edited during the remote folder rename\n")
    until(lambda: (e := entry("fold-b", "doc.txt")) is not None and e[1] == 47, timeout=150, what="edit in fold-b on Drime")
    stable(lambda: (LOCAL / "fold-b" / "doc.txt").exists() and not d.exists() and entry("fold-a") is None,
           what="only fold-b, here and on Drime")


# ------------------------------------------------------------------ save patterns and races

@test("E10", "15 saves within 3 s -> Drime ends with the last one, a single entry")
def e10():
    p = LOCAL / "rapid.txt"
    for i in range(15):
        write(p, f"save {i} ".encode() * (i + 1))
        time.sleep(0.2)
    final = p.read_bytes()
    stable(lambda: entry("rapid.txt") is not None and entry("rapid.txt")[1] == len(final), what="last save on Drime")
    assert remote_bytes("rapid.txt") == final
    assert [n for n in remote_names() if n.startswith("rapid")] == ["rapid.txt"]


@test("E11", "atomic save (write temp, replace original) keeps the entry and uploads the new bytes")
def e11():
    p = LOCAL / "atomic.docx"
    write(p, rnd(50_000, 11))
    eid = synced(p, "atomic.docx")
    tmp = LOCAL / "~atomic.tmp"
    data = write(tmp, rnd(60_000, 12))
    os.replace(tmp, p)
    until(lambda: entry("atomic.docx")[1] == len(data), what="new bytes on Drime")
    assert remote_bytes("atomic.docx") == data
    assert entry("atomic.docx")[2] == eid, "atomic save created a new entry instead of a version"
    assert not any(n.startswith("~atomic") for n in remote_names()), "temp file uploaded"


@test("E12", "rename onto an existing synced file (replace) -> one file with the moved content")
def e12():
    a, b = LOCAL / "over-a.txt", LOCAL / "over-b.txt"
    write(a, b"A content, the one that stays\n")
    write(b, b"B content, replaced\n")
    synced(a, "over-a.txt")
    synced(b, "over-b.txt")
    os.replace(a, b)
    stable(lambda: entry("over-a.txt") is None and entry("over-b.txt") is not None
           and entry("over-b.txt")[1] == 30, what="over-b.txt has A's content, over-a gone")
    assert remote_bytes("over-b.txt") == b"A content, the one that stays\n"


@test("E13", "delete and immediately recreate the same name with new content")
def e13():
    p = LOCAL / "recreate.txt"
    write(p, b"first life\n")
    synced(p, "recreate.txt")
    p.unlink()
    write(p, b"second life, different content\n")
    stable(lambda: entry("recreate.txt") is not None and entry("recreate.txt")[1] == 31, what="new content on Drime")
    assert remote_bytes("recreate.txt") == b"second life, different content\n"


@test("E14", "0 B -> 1 MiB -> 0 B: Drime follows every size change")
def e14():
    p = LOCAL / "grow.bin"
    write(p, b"")
    until(lambda: entry("grow.bin") is not None, what="empty file on Drime")
    time.sleep(4)
    big = write(p, rnd(MiB, 14))
    until(lambda: entry("grow.bin")[1] == MiB, what="1 MiB on Drime")
    assert remote_bytes("grow.bin") == big
    time.sleep(4)
    write(p, b"")
    until(lambda: entry("grow.bin")[1] == 0, what="0 B again on Drime")


@test("E15", "file locked open here while Drime has a newer version -> applied after it is closed")
def e15():
    p = LOCAL / "locked.txt"
    write(p, b"locked v1\n")
    synced(p, "locked.txt")
    h = L.k32.CreateFileW(str(p), 0x80000000, 0, None, 3, 0x80, None)  # GENERIC_READ, no sharing, OPEN_EXISTING
    try:
        remote_replace(b"locked v2 from Drime, while open here\n", "locked.txt")
        time.sleep(75)
    finally:
        L.k32.CloseHandle(h)
    until(lambda: p.read_bytes() == b"locked v2 from Drime, while open here\n", timeout=150, what="update after close")


@test("E16", "reading a file that was deleted on Drime (before the app noticed) fails cleanly, no hang")
def e16():
    p = LOCAL / "ghost.bin"
    write(p, rnd(2 * MiB, 16))
    synced(p, "ghost.bin")
    free(p)
    cli("remote", "rm", rp("ghost.bin"))
    res = {}
    def rd():
        try:
            res["data"] = p.read_bytes()
        except OSError as e:
            res["err"] = e
    t = threading.Thread(target=rd, daemon=True)
    t.start()
    t.join(60)
    assert not t.is_alive(), "read of a deleted file hangs"
    assert "err" in res or len(res.get("data", b"")) == 2 * MiB, "read returned partial data"
    until(lambda: not p.exists(), what="placeholder removed after the remote delete")


@test("E17", "4 programs reading the same dehydrated 30 MiB file at once all get correct bytes")
def e17():
    p = LOCAL / "shared.bin"
    data = write(p, rnd(30 * MiB, 17))
    synced(p, "shared.bin")
    free(p)
    want = sha_bytes(data)
    got = []
    def rd():
        got.append(sha(p))
    ts = [threading.Thread(target=rd) for _ in range(4)]
    for t in ts:
        t.start()
    for t in ts:
        t.join(180)
    assert got == [want] * 4, f"{sum(g == want for g in got)}/4 readers got the right bytes"


# ------------------------------------------------------------------ names and shapes

@test("E18", "names Windows can't use on Drime (a:b, CON, trailing dot) are skipped, sync keeps working")
def e18():
    bad = ["bad:colon.txt", "CON.txt", "trailing."]
    made = []
    for i, n in enumerate(bad):
        remote_put(f"bad {i}\n".encode(), f"badsrc{i}.txt")
        try:
            cli("remote", "rename", rp(f"badsrc{i}.txt"), n)
            made.append(n)
        except RuntimeError:
            cli("remote", "rm", rp(f"badsrc{i}.txt"))  # Drime refused the name itself
    remote_put(b"normal file after the bad ones\n", "after-bad.txt")
    until(lambda: (LOCAL / "after-bad.txt").exists(), what="sync continues after unusable names")
    print(f"      Drime accepted: {made or 'none'}")
    locals_ = local_names(LOCAL)
    assert not any(n.startswith("badsrc") for n in locals_)
    for n in made:  # still on Drime, untouched
        assert n in remote_names(), f"{n} vanished from Drime"


@test("E19", "two files with the same name on Drime -> both appear here, nothing deleted")
def e19():
    (LOCAL / "dups").mkdir()
    until(lambda: rls(rp("dups")) is not None, what="dups folder")
    remote_put(b"first twin\n", "dups", "twin.txt")
    remote_put(b"second twin, newer\n", "dups", "twin.txt")
    r = remote_names("dups")
    until(lambda: len(local_names(LOCAL / "dups")) == len(r), what=f"{len(r)} twins locally")
    time.sleep(70)
    assert len(remote_names("dups")) == len(r), "a twin was deleted on Drime"
    assert len(local_names(LOCAL / "dups")) == len(r)


@test("E20", "path longer than 260 characters syncs")
def e20():
    seg = "deep-folder-name-" + "x" * 40
    d = LOCAL
    parts = []
    while len(str(d)) < 300:
        d = d / seg
        parts.append(seg)
    long = "\\\\?\\" + str(d / "deep-file.txt")
    os.makedirs("\\\\?\\" + str(d), exist_ok=True)
    with open(long, "wb") as f:
        f.write(b"deep\n")
    until(lambda: entry(*parts, "deep-file.txt") is not None, timeout=150, what="deep file on Drime")


@test("E21", "hidden and read-only files sync")
def e21():
    h, r = LOCAL / "hidden.txt", LOCAL / "readonly.txt"
    write(h, b"hidden\n")
    write(r, b"readonly\n")
    subprocess.run(["attrib", "+h", str(h)], check=True)
    subprocess.run(["attrib", "+r", str(r)], check=True)
    until(lambda: entry("hidden.txt") is not None and entry("readonly.txt") is not None, what="both on Drime")
    subprocess.run(["attrib", "-r", str(r)], check=True)


@test("E22", "case-only folder rename (Case -> case)")
def e22():
    d = LOCAL / "CaseDir"
    write(d / "in.txt", b"case\n")
    synced(d / "in.txt", "CaseDir", "in.txt")
    d.rename(LOCAL / "casedir")
    stable(lambda: "casedir" in remote_names() and "CaseDir" not in remote_names(), what="renamed on Drime")


@test("E23", "move a 50-file folder -> moved on Drime, no re-upload (same ids)")
def e23():
    src = LOCAL / "fifty"
    for i in range(50):
        write(src / f"f{i:02}.txt", f"{i}\n".encode())
    until(lambda: len(rls(rp("fifty")) or {}) == 50, timeout=300, what="50 files uploaded")
    time.sleep(5)
    ids = {n: v[2] for n, v in rls(rp("fifty")).items()}
    (LOCAL / "into").mkdir()
    until(lambda: entry("into") is not None, what="target folder")
    src.rename(LOCAL / "into" / "fifty")
    until(lambda: len(rls(rp("into", "fifty")) or {}) == 50 and entry("fifty") is None, what="folder moved on Drime")
    after = {n: v[2] for n, v in rls(rp("into", "fifty")).items()}
    assert after == ids, "files were re-uploaded instead of moved"


@test("E24", "move a file from Drive into the Vault -> encrypted copy in the Vault, nothing lost")
def e24():
    if not VAULT_T.parent.exists():
        print("      Vault not unlocked; skipped")
        return
    VAULT_T.mkdir(exist_ok=True)
    p = LOCAL / "to-vault.txt"
    data = write(p, b"moving from Drive into the Vault\n")
    synced(p, "to-vault.txt")
    q = VAULT_T / "to-vault.txt"
    try:
        shutil.move(str(p), str(q))
    except OSError as e:
        # refusing the move is fine as long as nothing is lost
        assert p.read_bytes() == data, f"move refused ({e}) and the source is damaged"
        print("      cross-area move refused; source intact")
        return
    vl = cli("remote", "vls", "_drime-od-tests")
    until(lambda: "to-vault.txt" in cli("remote", "vls", "_drime-od-tests"), what="file in the Vault on Drime")
    dst = TMP / "vget.bin"
    cli("remote", "vget", "_drime-od-tests/to-vault.txt", dst)
    assert dst.read_bytes() == data, "Vault copy differs"
    _ = vl
    q.unlink()
    until(lambda: "to-vault.txt" not in cli("remote", "vls", "_drime-od-tests"), what="Vault test file removed")


@test("E26", "new local file and a file renamed on Drime to the same name -> two files, nothing merged")
def e26():
    NL = bytes([10])
    other = LOCAL / "other.txt"
    write(other, b"B: the file that gets renamed on Drime" + NL)
    synced(other, "other.txt")
    time.sleep(70)  # one refresh, so the app knows other.txt at its path
    log = Path(os.environ["APPDATA"]) / "drime-od" / "drime-od.log"
    subprocess.run(["taskkill", "/IM", L.APP.name, "/F"], capture_output=True)
    time.sleep(3)
    try:
        write(LOCAL / "clash.txt", b"A: new here while the app was closed" + NL)
        cli("remote", "rename", rp("other.txt"), "clash.txt")
    finally:
        n = len(log.read_text(encoding="utf-8", errors="replace").splitlines())
        subprocess.Popen([str(L.APP), "--hidden"], creationflags=0x00000008)
        until(lambda: "initial sync done" in "/".join(log.read_text(encoding="utf-8", errors="replace").splitlines()[n:]), timeout=180, what="app restarted")
    conflict = "clash (local conflict).txt"
    stable(lambda: {"clash.txt", conflict} <= set(remote_names()) and (LOCAL / conflict).exists() and (LOCAL / "clash.txt").exists(), what="both files on both sides")
    assert remote_bytes("clash.txt") == b"B: the file that gets renamed on Drime" + NL, "Drime's file was overwritten"
    assert remote_bytes(conflict) == b"A: new here while the app was closed" + NL, "the local file's content is wrong"
    assert (LOCAL / "clash.txt").read_bytes().startswith(b"B:"), "local clash.txt is not Drime's file"
    assert not versions("clash.txt"), "the files were merged into one entry's versions"


@test("E25", "no errors in the engine log during the edge run")
def e25():
    L.t32()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--only")
    a = ap.parse_args()
    only = set(a.only.split(",")) if a.only else None
    if rls(rp()) is not None or LOCAL.exists():
        print("leftover edge folder found; cleaning it first")
        L.cleanup()
    with open(Path(os.environ["APPDATA"]) / "drime-od" / "drime-od.log", "a", encoding="utf-8") as f:
        f.write(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} TESTRUN-START\n")
    res = []
    for tid, title, fn in L.TESTS:
        if only and tid not in only and tid != "E00":
            continue
        t0 = time.time()
        try:
            fn()
            res.append(True)
            print(f"PASS {tid} {title} ({time.time() - t0:.1f}s)", flush=True)
        except Exception as e:  # noqa: BLE001
            res.append(False)
            print(f"FAIL {tid} {title}\n     {type(e).__name__}: {e}\n     log: {L.log_tail(3)}", flush=True)
    if not a.keep:
        try:
            L.cleanup()
        except Exception as e:  # noqa: BLE001
            print(f"cleanup failed: {e}")
    print(f"\n{sum(res)}/{len(res)} passed")
    return 0 if all(res) else 1


if __name__ == "__main__":
    sys.exit(main())
