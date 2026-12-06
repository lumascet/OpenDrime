"""Overnight endurance run for Drime OD against the real account.

Blocks (repeated in ~1 h cycles until --hours is used up):
  soak      random local file churn in Drive/_drime-od-soak and Vault/_drime-od-tests, plus
            remote-side changes (as another device would make them), with one app crash/restart
  check     local tree vs Drime tree vs the expected model; content round trips (free + re-read)
  bench     raw API throughput + through-the-app speed for Drive AND Vault (CSV)
  suite     tests/live/live_test.py every 3rd cycle
  monitor   app memory / handles / CPU / log errors / 429s every minute (CSV)
  auditor   every mutation the app logs must be inside a _drime-od-* test folder; the protected
            folder (DRIME_OD_TEST_PROTECTED) must never appear locally. A violation stops the app and the run immediately.

    python tests/live/overnight.py --hours 7
Results: target/overnight/<start time>/report.md (+ CSVs, log excerpts)
"""
import argparse
import csv
import hashlib
import json
import os
import random
import re
import shutil
import subprocess
import sys
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)
import threading
import time
import traceback
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
CLI = REPO / "target" / "release" / "drime-od.exe"
APP = REPO / "target" / "fast" / "drime-od-app.exe"
ROOT = Path(os.environ["USERPROFILE"]) / "DrimeOD"
LOG = Path(os.environ["APPDATA"]) / "drime-od" / "drime-od.log"
SOAK_D = ROOT / "Drive" / "_drime-od-soak"
SOAK_V = ROOT / "Vault" / "_drime-od-tests"
MiB = 1024 * 1024
RECALL = 0x400000

stop = threading.Event()
violation = []


# ------------------------------------------------------------------ plumbing

def now():
    return time.strftime("%H:%M:%S")


class Out:
    def __init__(self, d):
        self.d = d
        d.mkdir(parents=True, exist_ok=True)
        self.events = open(d / "events.log", "a", encoding="utf-8")

    def ev(self, *a):
        line = f"{now()} " + " ".join(map(str, a))
        print(line, flush=True)
        self.events.write(line + "\n")
        self.events.flush()

    def csv(self, name, row):
        p = self.d / name
        new = not p.exists()
        with open(p, "a", newline="", encoding="utf-8") as f:
            w = csv.DictWriter(f, fieldnames=list(row))
            if new:
                w.writeheader()
            w.writerow(row)


def run(args, timeout=900, check=True):
    r = subprocess.run([str(a) for a in args], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout)
    if check and r.returncode:
        raise RuntimeError(f"{' '.join(map(str, args[:3]))}: {r.stderr.strip()[-300:]}")
    return r.stdout


def cli(*a, **k):
    return run([CLI, *a], **k)


def sha_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(4 * MiB), b""):
            h.update(b)
    return h.hexdigest()


def dehydrated(p):
    return bool(os.stat(p).st_file_attributes & RECALL)


def free(p):
    cli("free", p, check=False)
    t0 = time.time()
    while not dehydrated(p) and time.time() - t0 < 30:
        time.sleep(0.3)
    return dehydrated(p)


def app_running():
    return "drime-od-app.exe" in run(["tasklist", "/FI", "IMAGENAME eq drime-od-app.exe"], check=False)


def start_app(out):
    if app_running():
        return
    pos = log_size()
    subprocess.Popen([str(APP), "--hidden"], creationflags=0x00000008)
    out.ev("app started")
    if not wait_log("initial sync done", 300, since=pos):
        out.ev("app did not finish its initial sync within 5 min")


def kill_app():
    run(["taskkill", "/IM", "drime-od-app.exe", "/F"], check=False)


def log_size():
    return LOG.stat().st_size if LOG.exists() else 0


def read_log_from(pos):
    with open(LOG, "rb") as f:
        f.seek(pos)
        data = f.read()
    return data.decode("utf-8", "replace"), pos + len(data)


def wait_log(pattern, timeout, since=None):
    pos = log_size() if since is None else since
    t0 = time.time()
    rx = re.compile(pattern)
    while time.time() - t0 < timeout:
        text, _ = read_log_from(pos)
        if rx.search(text):
            return True
        time.sleep(2)
    return False


def remote_ls(path):
    r = subprocess.run([str(CLI), "remote", "ls", path], capture_output=True, text=True, encoding="utf-8")
    if r.returncode:
        return None
    out = {}
    for line in r.stdout.splitlines():
        n, t, s, i = line.split("\t")
        out[n] = (t, int(s))
    return out


def remote_tree_drive(rel):
    """{path below rel: (type, size)} recursively."""
    res = {}
    stack = [""]
    while stack:
        sub = stack.pop()
        l = remote_ls("/".join(x for x in [rel, sub] if x))
        if l is None:
            continue
        for n, (t, s) in l.items():
            p = f"{sub}/{n}" if sub else n
            res[p] = (t, s)
            if t == "folder":
                stack.append(p)
    return res


def remote_tree_vault(rel):
    out = cli("remote", "vls", rel, check=False)
    res = {}
    for line in out.splitlines():
        p, t, s, _ = line.split("\t")
        if p == rel:
            continue
        res[p[len(rel) + 1:]] = (t, int(s))
    return res


def local_tree(root):
    res = {}
    for d, dirs, files in os.walk(root):
        for n in dirs:
            p = Path(d, n)
            res[p.relative_to(root).as_posix()] = ("folder", 0)
        for n in files:
            p = Path(d, n)
            res[p.relative_to(root).as_posix()] = ("file", p.stat().st_size)
    return res


# ------------------------------------------------------------------ auditor + monitor

MUT = re.compile(r"(upload|new folder|local delete|local move|local rename|remote delete|remote move|remote change): (?:C:\\Users\\[^\\]+\\DrimeOD\\)?(Drive|Vault)\\([^\\\s]+)")


def auditor(out, start_pos):
    pos = start_pos
    while not stop.is_set():
        text, pos = read_log_from(pos)
        for line in text.splitlines():
            m = MUT.search(line)
            if m and not m.group(3).startswith("_drime-od-"):
                violation.append(line.strip())
            if "local conflict" in line and "_drime-od-" not in line:
                violation.append(line.strip())
        prot = os.environ.get("DRIME_OD_TEST_PROTECTED", "").strip("/")
        if prot and (ROOT / "Drive" / Path(*prot.split("/"))).exists():
            violation.append(f"Drive/{prot} exists locally")
        if violation:
            kill_app()
            out.ev("SAFETY VIOLATION — app stopped:", violation[:5])
            stop.set()
            return
        stop.wait(5)


def monitor(out, start_pos):
    pos = start_pos
    while not stop.is_set():
        text, pos = read_log_from(pos)
        errs = sum(1 for l in text.splitlines() if " ERROR " in l)
        warns = sum(1 for l in text.splitlines() if " WARN " in l and "not base32" not in l)
        r429 = text.count("429")
        ps = run(["powershell", "-NoProfile", "-Command",
                  "Get-Process drime-od-app -ErrorAction SilentlyContinue | Select-Object -First 1 WorkingSet64,HandleCount,CPU,Id | ConvertTo-Json"], check=False, timeout=60)
        try:
            p = json.loads(ps) if ps.strip() else {}
        except ValueError:
            p = {}
        out.csv("monitor.csv", {
            "time": now(), "pid": p.get("Id", ""), "mem_mb": round((p.get("WorkingSet64") or 0) / MiB, 1),
            "handles": p.get("HandleCount", ""), "cpu_s": round(p.get("CPU") or 0, 1),
            "errors": errs, "warnings": warns, "http429": r429, "log_mb": round(log_size() / MiB, 1),
        })
        stop.wait(60)


# ------------------------------------------------------------------ soak workload

def rand_size(rng):
    x = rng.random()
    if x < 0.65:
        return rng.randrange(0, 64 * 1024)
    if x < 0.88:
        return rng.randrange(64 * 1024, 5 * MiB)
    if x < 0.98:
        return rng.randrange(5 * MiB, 50 * MiB)
    return rng.randrange(50 * MiB, 200 * MiB)


NAMES = ["report", "Ünïcødé", "notes 📝", "data#1", "a b c", "photo", "x" * 60, "Résumé", "plan[v2]", "τεστ"]
EXTS = [".txt", ".bin", ".pdf", ".jpg", ".docx", ".zip", ".md", ""]


class Soak:
    """Random churn in one soak root, keeping an expected model {rel: ('file', sha, size) | ('folder',)}."""

    def __init__(self, root, rng, out, label):
        self.root, self.rng, self.out, self.label = root, rng, out, label
        self.model = {}
        self.ops = 0
        root.mkdir(parents=True, exist_ok=True)

    def dirs(self):
        return [""] + [p for p, v in self.model.items() if v[0] == "folder"]

    def files(self):
        return [p for p, v in self.model.items() if v[0] == "file"]

    def fresh(self, parent):
        for _ in range(20):
            n = f"{self.rng.choice(NAMES)} {self.rng.randrange(10**5)}{self.rng.choice(EXTS)}"
            p = f"{parent}/{n}" if parent else n
            if p.lower() not in {k.lower() for k in self.model}:
                return p
        return None

    def write(self, rel, data, mode="wb"):
        p = self.root / rel
        with open(p, mode) as f:
            f.write(data)
        return p

    def step(self, allow_move=True):
        rng = self.rng
        files, dirs = self.files(), self.dirs()
        op = rng.choices(["create", "edit", "append", "mkdir", "rename", "move", "delete", "rmdir", "copy"],
                         [30, 12, 8, 6, 10 if allow_move else 0, 8 if allow_move else 0, 10 if allow_move else 0,
                          2 if allow_move else 0, 4])[0]
        try:
            if op == "create" or not files:
                rel = self.fresh(rng.choice(dirs))
                if not rel:
                    return
                data = rng.randbytes(rand_size(rng))
                self.write(rel, data)
                self.model[rel] = ("file", hashlib.sha256(data).hexdigest(), len(data))
            elif op == "edit":
                rel = rng.choice(files)
                data = rng.randbytes(rand_size(rng))
                self.write(rel, data)
                self.model[rel] = ("file", hashlib.sha256(data).hexdigest(), len(data))
            elif op == "append":
                rel = rng.choice(files)
                add = rng.randbytes(rng.randrange(1, 200_000))
                self.write(rel, add, "ab")
                self.model[rel] = ("file", sha_file(self.root / rel), (self.root / rel).stat().st_size)
            elif op == "mkdir":
                rel = self.fresh(rng.choice(dirs))
                if rel and len(Path(rel).parts) < 5:
                    rel = rel.rsplit(".", 1)[0] if "." in Path(rel).name else rel
                    if rel.lower() in {k.lower() for k in self.model}:
                        return
                    (self.root / rel).mkdir()
                    self.model[rel] = ("folder",)
            elif op == "rename":
                rel = rng.choice(files)
                new = self.fresh(str(Path(rel).parent.as_posix()) if "/" in rel else "")
                if new:
                    os.rename(self.root / rel, self.root / new)
                    self.model[new] = self.model.pop(rel)
            elif op == "move":
                rel = rng.choice(files)
                dest = rng.choice(dirs)
                new = f"{dest}/{Path(rel).name}" if dest else Path(rel).name
                if new.lower() in {k.lower() for k in self.model} or new == rel:
                    return
                os.rename(self.root / rel, self.root / new)
                self.model[new] = self.model.pop(rel)
            elif op == "delete":
                rel = rng.choice(files)
                os.remove(self.root / rel)
                del self.model[rel]
            elif op == "rmdir":
                cands = [d for d in dirs if d]
                if not cands:
                    return
                rel = rng.choice(cands)
                shutil.rmtree(self.root / rel)
                for k in [k for k in self.model if k == rel or k.startswith(rel + "/")]:
                    del self.model[k]
            elif op == "copy":
                rel = rng.choice(files)
                new = self.fresh(rng.choice(dirs))
                if new:
                    shutil.copyfile(self.root / rel, self.root / new)
                    self.model[new] = self.model[rel]
            self.ops += 1
        except OSError as e:
            self.out.ev(f"[{self.label}] op {op} failed locally: {e}")


def remote_churn(soak, rng, out):
    """Changes made directly on Drime (Drive soak only), applied to the model as the new truth."""
    files = soak.files()
    op = rng.choice(["put", "rename", "rm"]) if files else "put"
    rp = lambda rel: "/".join(["_drime-od-soak", rel])
    try:
        if op == "put":
            parent = rng.choice([d for d in soak.dirs()])
            rel = soak.fresh(parent)
            if not rel:
                return
            data = rng.randbytes(rand_size(rng) // 4)
            tmp = REPO / "target" / "_ov_put.bin"
            tmp.write_bytes(data)
            cli("remote", "put", tmp, rp(rel))
            soak.model[rel] = ("file", hashlib.sha256(data).hexdigest(), len(data))
        elif op == "rename":
            rel = rng.choice(files)
            new = soak.fresh(str(Path(rel).parent.as_posix()) if "/" in rel else "")
            if new:
                cli("remote", "rename", rp(rel), Path(new).name)
                soak.model[new] = soak.model.pop(rel)
        else:
            rel = rng.choice(files)
            cli("remote", "rm", rp(rel))
            del soak.model[rel]
    except Exception as e:  # noqa: BLE001
        out.ev(f"remote {op} failed: {e}")


def wait_quiet(out, quiet_s=90, timeout=1800):
    """Until the app has logged no upload/download/move activity for quiet_s seconds."""
    act = re.compile(r"upload:|new folder:|local (delete|move|rename)|remote (delete|move|change)|hydrate")
    t0 = time.time()
    last = time.time()
    pos = log_size()
    while time.time() - t0 < timeout:
        text, pos = read_log_from(pos)
        if act.search(text):
            last = time.time()
        if time.time() - last > quiet_s:
            return True
        time.sleep(5)
    out.ev("quiet period not reached")
    return False


def check(soak, remote_fn, rel_remote, out, cycle):
    skip = lambda t: {k: v for k, v in t.items() if not (k == "_speed" or k.startswith("_speed/"))}
    loc = skip(local_tree(soak.root))
    rem = skip(remote_fn(rel_remote))
    exp = {k: (("folder", 0) if v[0] == "folder" else ("file", v[2])) for k, v in soak.model.items()}
    # Drime reports a folder's size as the sum of its contents: compare folders by type only
    rem = {k: (("folder", 0) if t == "folder" else (t if t == "file" else "file", s)) for k, (t, s) in rem.items()}
    def diff(a, b):
        return sorted(set(a) - set(b)), sorted(set(b) - set(a)), sorted(k for k in set(a) & set(b) if a[k] != b[k])
    lm, le, ld = diff(exp, loc)
    rm_, re_, rd = diff(exp, rem)
    # content round trips through Drime (free + re-read) for a sample
    bad = []
    sample = [k for k, v in soak.model.items() if v[0] == "file" and v[2] > 0 and k in loc]
    for rel in soak.rng.sample(sample, min(8, len(sample))):
        p = soak.root / rel
        try:
            free(p)
            if sha_file(p) != soak.model[rel][1]:
                bad.append(rel)
        except OSError as e:
            bad.append(f"{rel} ({e})")
    ok = not (lm or le or ld or rm_ or re_ or rd or bad)
    row = {"cycle": cycle, "area": soak.label, "time": now(), "ok": ok, "model_items": len(exp), "ops": soak.ops,
           "missing_local": len(lm), "extra_local": len(le), "size_diff_local": len(ld),
           "missing_remote": len(rm_), "extra_remote": len(re_), "size_diff_remote": len(rd), "content_bad": len(bad)}
    out.csv("checks.csv", row)
    if not ok:
        with open(out.d / f"check-{cycle}-{soak.label}.json", "w", encoding="utf-8") as f:
            json.dump({"missing_local": lm, "extra_local": le, "size_diff_local": ld, "missing_remote": rm_,
                       "extra_remote": re_, "size_diff_remote": rd, "content_bad": bad}, f, indent=1, ensure_ascii=False)
    out.ev(f"check {soak.label}: {'OK' if ok else 'DIFF'} {row}")
    # adopt the observed local state as the model's baseline for the next cycle where they differ,
    # so one divergence doesn't cascade into every later check
    if not ok:
        for k in lm:
            soak.model.pop(k, None)
    return ok


# ------------------------------------------------------------------ bench

def bench(out, cycle):
    r = cli("bench", "--mib", 500, "--small", 50, "--small-kib", 64, "--small-par", 8, check=False, timeout=1800)
    nums = {}
    for line in r.splitlines():
        m = re.search(r"^(upload|download)\s+(\d+) (MiB|x).*?([\d.]+) Mbit/s", line)
        if m and m.group(3) == "MiB":
            nums[f"raw_{m.group(1)}_mbit"] = float(m.group(4))
        m = re.search(r"^(upload|download)\s+\d+ x .*?([\d.]+) files/s", line)
        if m:
            nums.setdefault(f"raw_small_{m.group(1)}_fps", float(m.group(2)))
    # download tuning sweep (raw API, parallel ranges straight from storage)
    combos = [(6, 4), (12, 8), (16, 8), (24, 8), (32, 8), (16, 16), (32, 16)]
    for down, win in combos[(cycle - 1) % 2::2] if cycle > 1 else combos:
        r2 = cli("bench", "--mib", 300, "--up", 12, "--down", down, "--window", win, check=False, timeout=900)
        m = re.search(r"^download .*?([\d.]+) Mbit/s.*?(OK|MISMATCH)", r2, re.M)
        out.csv("sweep.csv", {"cycle": cycle, "time": now(), "parallel": down, "window_mib": win,
                              "mbit": float(m.group(1)) if m else "", "ok": m.group(2) if m else "fail"})
    for label, root, remote_size in (("drive", SOAK_D / "_speed", lambda n: (remote_ls("_drime-od-soak/_speed") or {}).get(n, (None, None))[1]),
                                     ("vault", SOAK_V / "_speed", lambda n: remote_tree_vault("_drime-od-tests/_speed").get(n, (None, None))[1])):
        try:
            root.mkdir(parents=True, exist_ok=True)
            time.sleep(8)
            size = 300 * MiB
            data = os.urandom(size)
            want = hashlib.sha256(data).hexdigest()
            p = root / f"speed-{cycle}.bin"
            t0 = time.time()
            p.write_bytes(data)
            del data
            while remote_size(p.name) != size and time.time() - t0 < 1200:
                time.sleep(2)
            up = time.time() - t0 - 3
            free(p)
            t0 = time.time()
            got = sha_file(p)
            down = time.time() - t0
            nums[f"{label}_upload_mbit"] = round(size * 8 / 1e6 / up)
            nums[f"{label}_download_mbit"] = round(size * 8 / 1e6 / down)
            nums[f"{label}_ok"] = got == want
            os.remove(p)
        except Exception as e:  # noqa: BLE001
            out.ev(f"bench {label} failed: {e}")
    out.csv("bench.csv", {"cycle": cycle, "time": now(), **nums})
    out.ev("bench", nums)


# ------------------------------------------------------------------ main

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--hours", type=float, default=7)
    ap.add_argument("--until", help="HH:MM local time to stop at (overrides --hours)")
    ap.add_argument("--soak-min", type=float, default=35)
    ap.add_argument("--seed", type=int, default=int(time.time()))
    a = ap.parse_args()
    out = Out(REPO / "target" / "overnight" / time.strftime("%Y%m%d-%H%M"))
    rng = random.Random(a.seed)
    deadline = time.time() + a.hours * 3600
    if a.until:
        import datetime as _dt
        h, m = map(int, a.until.split(":"))
        t = _dt.datetime.now().replace(hour=h, minute=m, second=0, microsecond=0)
        if t <= _dt.datetime.now():
            t += _dt.timedelta(days=1)
        deadline = t.timestamp()
        a.hours = round((deadline - time.time()) / 3600, 2)
    out.ev(f"overnight run: {a.hours} h, seed {a.seed}, results in {out.d}")
    start_app(out)
    # leftovers from earlier runs would show up as unexpected items in the first check
    if remote_ls("_drime-od-soak") is not None:
        cli("remote", "rm", "_drime-od-soak", check=False)
    if SOAK_V.exists():
        shutil.rmtree(SOAK_V, ignore_errors=True)
    t0 = time.time()
    while (SOAK_D.exists() or SOAK_V.exists()) and time.time() - t0 < 180:
        time.sleep(5)
    if SOAK_D.exists():
        shutil.rmtree(SOAK_D, ignore_errors=True)
    if not (Path(os.environ["APPDATA"]) / "drime-od" / "vault.bin").exists():
        out.ev("vault keys not stored — Vault blocks will fail")
    pos = log_size()
    threading.Thread(target=auditor, args=(out, pos), daemon=True).start()
    threading.Thread(target=monitor, args=(out, pos), daemon=True).start()

    sd = Soak(SOAK_D, random.Random(rng.random()), out, "drive")
    sv = Soak(SOAK_V, random.Random(rng.random()), out, "vault")
    time.sleep(10)
    cycle = 0
    summary = []
    while time.time() < deadline and not stop.is_set():
        cycle += 1
        out.ev(f"=== cycle {cycle} ===")
        res = {"cycle": cycle}
        try:
            # soak with one crash/restart somewhere in the middle
            t_end = min(deadline, time.time() + a.soak_min * 60)
            crash_at = time.time() + rng.uniform(0.3, 0.7) * a.soak_min * 60
            crashed = False
            next_remote = time.time() + 60
            while time.time() < t_end and not stop.is_set():
                up = app_running()
                for s in (sd, sv):
                    if rng.random() < 0.5:
                        s.step(allow_move=up)
                if up and time.time() > next_remote:
                    remote_churn(sd, rng, out)
                    next_remote = time.time() + rng.uniform(45, 120)
                if not crashed and time.time() > crash_at:
                    out.ev("crash: killing the app")
                    kill_app()
                    crashed = True
                    restart_at = time.time() + rng.uniform(10, 60)
                if crashed and not up and time.time() > restart_at:
                    start_app(out)
                time.sleep(rng.uniform(2, 7))
            if not app_running():
                start_app(out)
            wait_quiet(out)
            time.sleep(70)  # one more remote refresh
            res["drive_ok"] = check(sd, remote_tree_drive, "_drime-od-soak", out, cycle)
            res["vault_ok"] = check(sv, remote_tree_vault, "_drime-od-tests", out, cycle)
            if stop.is_set():
                break
            bench(out, cycle)
            if cycle % 3 == 1 and time.time() + 1200 < deadline:
                r = subprocess.run([sys.executable, "-u", str(REPO / "tests" / "live" / "live_test.py")], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=3600)
                (out.d / f"suite-{cycle}.txt").write_text(r.stdout + r.stderr, encoding="utf-8")
                m = re.search(r"(\d+)/(\d+) passed", r.stdout)
                res["suite"] = m.group(0) if m else "did not finish"
                out.ev("suite:", res["suite"])
        except Exception as e:  # noqa: BLE001
            out.ev("cycle error:", e, traceback.format_exc()[-800:])
            res["error"] = str(e)
        summary.append(res)

    stop.set()
    # cleanup
    out.ev("cleanup")
    try:
        if not violation:
            start_app(out)
            if remote_ls("_drime-od-soak") is not None:
                cli("remote", "rm", "_drime-od-soak", check=False)
            if SOAK_V.exists():
                shutil.rmtree(SOAK_V, ignore_errors=True)
            time.sleep(90)
    except Exception as e:  # noqa: BLE001
        out.ev("cleanup error:", e)
    report(out, summary, a)


def report(out, summary, a):
    def table(name):
        p = out.d / name
        if not p.exists():
            return "_none_\n"
        rows = list(csv.reader(open(p, encoding="utf-8")))
        if not rows:
            return "_none_\n"
        head, body = rows[0], rows[1:]
        if len(body) > 40:
            body = body[:: max(1, len(body) // 40)]
        return "| " + " | ".join(head) + " |\n|" + "---|" * len(head) + "\n" + "".join("| " + " | ".join(r) + " |\n" for r in body)

    lines = [f"# Drime OD overnight run {out.d.name}", "",
             f"Planned {a.hours} h, seed {a.seed}. Cycles: {len(summary)}.", ""]
    if violation:
        lines += ["## SAFETY VIOLATION — run stopped", "", "```", *violation[:20], "```", ""]
    lines += ["## Cycles", "", "| cycle | drive check | vault check | suite | error |", "|---|---|---|---|---|"]
    for r in summary:
        lines.append(f"| {r['cycle']} | {r.get('drive_ok', '')} | {r.get('vault_ok', '')} | {r.get('suite', '')} | {r.get('error', '')[:80]} |")
    lines += ["", "## Consistency checks", "", table("checks.csv"), "## Throughput (Mbit/s, files/s)", "", table("bench.csv"),
              "## Download tuning sweep", "", table("sweep.csv"),
              "## Resources (sampled)", "", table("monitor.csv")]
    (out.d / "report.md").write_text("\n".join(lines), encoding="utf-8")
    out.ev(f"report: {out.d / 'report.md'}")


if __name__ == "__main__":
    main()
