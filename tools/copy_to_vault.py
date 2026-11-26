"""Copy a local folder (OneDrive) into the OpenDrime Vault in batches, keeping the SSD free.

    python -I tools/copy_to_vault.py <source folder> [--exclude <top-level name>]... [--dry-run] [--resume-after <unix time>]

Rolling window (at most ~20 GB / 10,000 files copied but not yet uploaded):
  1. copy files whose Vault copy is missing or has another size (the source wins; same size = skipped)
  2. as soon as OpenDrime has uploaded a file (in-sync placeholder with a Drime id), free it up
     (unpinned -> OpenDrime turns it online-only), and copy more
  --resume-after: also wait for and free up copies an interrupted run made since that time
The source is only read. Re-running continues where it stopped (finished files are skipped).
Progress: target/copy_to_vault.log
"""
import ctypes, os, shutil, sys, time
from ctypes import wintypes

# long-path prefix: Vault paths can exceed 260 characters
LP = chr(92) * 2 + "?" + chr(92)
_args = [a for a in sys.argv[1:]]
_pos = [a for i, a in enumerate(_args) if not a.startswith("--") and (i == 0 or _args[i - 1] not in ("--exclude", "--resume-after"))]
if not _pos:
    sys.exit(__doc__)
SRC = LP + os.path.abspath(_pos[0])
DST = LP + os.path.join(os.environ["USERPROFILE"], "DrimeOD", "Vault")
EXCLUDE_TOP = {_args[i + 1].lower() for i, a in enumerate(_args[:-1]) if a == "--exclude"}
SKIP_NAMES = {"desktop.ini", "thumbs.db"}
SKIP_EXT = {".url", ".lnk"}
BATCH_BYTES = 20 * 1024**3
BATCH_FILES = 10_000
MIN_FREE = 60 * 1024**3          # never let C: go below this
UPLOAD_TIMEOUT = 6 * 3600        # per batch
LOG = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "target", "copy_to_vault.log")
DRY = "--dry-run" in sys.argv

k32 = ctypes.WinDLL("kernel32", use_last_error=True)
cld = ctypes.WinDLL("cldapi")
k32.CreateFileW.restype = wintypes.HANDLE
k32.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE]
k32.CloseHandle.argtypes = [wintypes.HANDLE]
k32.GetFileAttributesW.argtypes = [wintypes.LPCWSTR]; k32.GetFileAttributesW.restype = wintypes.DWORD
k32.SetFileAttributesW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
cld.CfGetPlaceholderInfo.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD)]
cld.CfGetPlaceholderInfo.restype = ctypes.c_long
PINNED, UNPINNED, NCI = 0x80000, 0x100000, 0x2000
SETTABLE = 0x1 | 0x2 | 0x4 | 0x20 | 0x100 | 0x1000 | 0x2000 | 0x80000 | 0x100000


sys.stdout.reconfigure(encoding="utf-8", errors="replace")   # file names with any character


def log(msg):
    line = time.strftime("%Y-%m-%d %H:%M:%S ") + msg
    print(line, flush=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(line + "\n")


def uploaded(p):
    """In-sync placeholder with a Drime identity ("v:<id>"): OpenDrime has uploaded it."""
    h = k32.CreateFileW(p, 0x80, 7, None, 3, 0x02000000 | 0x00200000, None)
    if h in (None, wintypes.HANDLE(-1).value):
        return False
    try:
        buf = ctypes.create_string_buffer(512)
        ret = wintypes.DWORD()
        hr = cld.CfGetPlaceholderInfo(h, 0, buf, 512, ctypes.byref(ret))
        if hr not in (0, -2147024662):
            return False
        in_sync = int.from_bytes(buf.raw[4:8], "little") == 1
        idlen = int.from_bytes(buf.raw[24:28], "little")
        return in_sync and buf.raw[28:28 + idlen].startswith(b"v:")
    finally:
        k32.CloseHandle(h)


def free_up(p):
    a = k32.GetFileAttributesW(p)
    if a != 0xFFFFFFFF:
        k32.SetFileAttributesW(p, ((a & SETTABLE) & ~PINNED) | UNPINNED)


def free_bytes():
    return shutil.disk_usage("C:\\").free


def created_at(p):
    try:
        return os.stat(p).st_birthtime
    except (OSError, AttributeError):
        return os.path.getctime(p)


def plan(resume_after=None):
    """Files to copy: (src, dst, size), in folder order; plus earlier copies (created after
    `resume_after`) that were not freed up yet, so a restart still waits for and frees them."""
    todo, skipped, skipped_b, resume = [], 0, 0, []
    for top in sorted(os.listdir(SRC)):
        if top.lower() in EXCLUDE_TOP:
            continue
        base = os.path.join(SRC, top)
        walk = [(SRC, [], [top])] if os.path.isfile(base) else os.walk(base)
        for d, dirs, files in walk:
            dirs.sort()
            for f in sorted(files):
                if f.lower() in SKIP_NAMES or os.path.splitext(f)[1].lower() in SKIP_EXT:
                    continue
                s = os.path.join(d, f)
                t = os.path.join(DST, os.path.relpath(s, SRC))
                try:
                    size = os.path.getsize(s)
                except OSError as e:
                    log(f"  cannot read, skipped: {s}: {e}")
                    continue
                try:
                    if os.path.getsize(t) == size:
                        skipped += 1; skipped_b += size
                        if resume_after and created_at(t) >= resume_after and not (k32.GetFileAttributesW(t) & UNPINNED):
                            resume.append(t)
                        continue
                except OSError:
                    pass
                todo.append((s, t, size))
    return todo, skipped, skipped_b, resume


def main():
    # --resume-after <unix time>: also watch and free up copies made by an earlier run since then
    ra = float(sys.argv[sys.argv.index("--resume-after") + 1]) if "--resume-after" in sys.argv else None
    todo, skipped, skipped_b, resume = plan(ra)
    total = sum(x[2] for x in todo)
    log(f"plan: copy {len(todo)} files / {total/1e9:.1f} GB; already in Vault: {skipped} files / {skipped_b/1e9:.1f} GB; "
        f"{len(resume)} earlier copies still to free up; C: free {free_bytes()/1e9:.0f} GB")
    if DRY:
        return
    # Rolling window: keep up to BATCH_FILES / BATCH_BYTES copied-but-not-uploaded files in flight,
    # free each one up as soon as it is uploaded, top the window up continuously.
    flight = {t: os.path.getsize(t) for t in resume}   # dst -> size
    since = {t: time.time() for t in flight}
    i, n_up, n_fail, last_log, last_check = 0, 0, 0, 0.0, 0.0
    while i < len(todo) or flight:
        f_bytes = sum(flight.values())
        while i < len(todo) and len(flight) < BATCH_FILES and (f_bytes < BATCH_BYTES or not flight):
            s, t, size = todo[i]
            if free_bytes() - size < MIN_FREE:
                break
            i += 1
            try:
                os.makedirs(os.path.dirname(t), exist_ok=True)
                shutil.copy2(s, t)
                a = k32.GetFileAttributesW(t)
                if a != 0xFFFFFFFF:
                    k32.SetFileAttributesW(t, (a & SETTABLE) | NCI)
                flight[t] = size; since[t] = time.time(); f_bytes += size
            except OSError as e:
                n_fail += 1
                log(f"  copy failed: {s}: {e}")
            if time.time() - last_check > 20:
                break   # look at finished uploads in between long copy runs
        gap = time.time() - last_check
        time.sleep(10)
        if gap > 120:
            # the PC slept (or the process was stopped): that time does not count as waiting
            for t in since:
                since[t] += gap
        last_check = time.time()
        for t in [t for t in flight if uploaded(t)]:
            free_up(t); del flight[t]; since.pop(t, None); n_up += 1
        stuck = [t for t in flight if time.time() - since[t] > UPLOAD_TIMEOUT]
        if stuck:
            # give up on these only once nothing else is moving any more
            if i >= len(todo) and len(stuck) == len(flight):
                for t in stuck:
                    log(f"  not uploaded after {UPLOAD_TIMEOUT//3600} h of waiting (kept on disk): {t}")
                    del flight[t]; since.pop(t, None)
        if time.time() - last_log >= 60:
            last_log = time.time()
            log(f"copied {i}/{len(todo)}, uploaded+freed {n_up}, in flight {len(flight)} / {sum(flight.values())/1e9:.1f} GB, "
                f"failed {n_fail}, C: free {free_bytes()/1e9:.0f} GB")
    log(f"finished: uploaded+freed {n_up}, copy failures {n_fail}")


if __name__ == "__main__":
    main()
