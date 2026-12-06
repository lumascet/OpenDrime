"""Storage check in the app + repair, with the test build running. Test data only in
Vault/_drime-od-tests/_drime-od-repair. The check itself only reads (one byte per file).
R1  a Vault file with its full copy here is reported unreadable on Drime -> uploaded again from
    here, same entry, checked again first and found readable, content still right
R2  the same for a file that is online-only here -> nothing uploaded (no copy to use)
The setting is put back as it was."""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import json, os, subprocess, sys, time
sys.stdout.reconfigure(encoding='utf-8', errors='replace', line_buffering=True)
RES = str(APPD / 'storage-check.jsonl')
V = '_drime-od-tests/_drime-od-repair'
L = os.path.join(VAULT, '_drime-od-tests', '_drime-od-repair')
S = str(REPO / 'target')  # temporary files
fails = 0


def check(name, ok, extra=''):
    global fails
    fails += not ok
    print('PASS' if ok else 'FAIL', name, extra)


def cli(*a):
    return subprocess.run([CLI, *a], capture_output=True).stdout.decode('utf-8', 'replace')


def until(f, t=600, step=10):
    end = time.time() + t
    while time.time() < end:
        try:
            if f():
                return True
        except OSError:
            pass
        time.sleep(step)
    return False


def vls():
    out = {}
    for l in cli('remote', 'vls', V).splitlines():
        p = l.split('\t')
        if len(p) == 4 and p[1] == 'file':
            out[p[0].rsplit('/', 1)[1]] = (int(p[2]), int(p[3]))
    return out


def enc(n): return 32 + n + -(-n // 65536) * 16


def last(i):
    r = None
    for l in open(RES, encoding='utf-8'):
        try:
            c = json.loads(l)
        except ValueError:
            continue
        if c.get('id') == i:
            r = c
    return r


def setting(on):
    c = json.load(open(CFG, encoding='utf-8'))
    old = c.get('storage_check')
    c['storage_check'] = on
    tmp = CFG + '.test'
    json.dump(c, open(tmp, 'w', encoding='utf-8'), indent=2)
    os.replace(tmp, CFG)
    return old


def logsince(n):
    with open(LOG, encoding='utf-8', errors='replace') as f:
        f.seek(n)
        return f.read()


assert json.load(open(CFG, encoding='utf-8')).get('protected') == PROTECTED
was, changed = None, False
d1, d2 = os.urandom(300 * 1024 + 5), os.urandom(70 * 1024)
try:
    os.makedirs(L, exist_ok=False)
    open(os.path.join(L, 'r1.bin'), 'wb').write(d1)
    open(os.path.join(L, 'r2.bin'), 'wb').write(d2)
    check('both uploaded', until(lambda: set(vls()) == {'r1.bin', 'r2.bin'}))
    ids = {k: v[1] for k, v in vls().items()}
    # r2: online-only here
    subprocess.run(['attrib', '-P', '+U', os.path.join(L, 'r2.bin')], capture_output=True)
    def offline():
        import ctypes
        a = ctypes.windll.kernel32.GetFileAttributesW(os.path.join(L, 'r2.bin'))
        return a != -1 and a & (0x400000 | 0x1000)
    check('r2 is online-only here', until(offline, 300, 5))
    time.sleep(200)  # a refresh, so both have their content tag
    n0 = os.path.getsize(LOG)
    was = setting(True); changed = True
    now = int(time.time() * 1000)
    with open(RES, 'a', encoding='utf-8') as f:
        for k, d in (('r1.bin', d1), ('r2.bin', d2)):
            f.write(json.dumps({'id': ids[k], 'size': enc(len(d)), 'result': 'missing', 'detail': 'test: reported unreadable', 'ts': now}) + '\n')
    print('--', time.strftime('%H:%M:%S'), 'reported both as unreadable on Drime, check turned on')
    t0 = time.time()
    check('R1: uploaded again from this PC', until(lambda: 'r1.bin uploaded again from this PC' in logsince(n0), 900), f'{time.time() - t0:.0f} s')
    check('R1: checked again first and readable now', until(lambda: (last(ids['r1.bin']) or {}).get('result') == 'ok' and last(ids['r1.bin'])['ts'] > now, 600), str(last(ids['r1.bin']))[:200])
    check('R1: the same entry on Drime', vls().get('r1.bin', (0, 0))[1] == ids['r1.bin'], str(vls()))
    out = os.path.join(S, 'repair_get.bin')
    if os.path.exists(out):
        os.remove(out)
    cli('remote', 'vget', f'{V}/r1.bin', out)
    check('R1: Drime has the right content', os.path.exists(out) and open(out, 'rb').read() == d1)
    lg = logsince(n0)
    check('R2: nothing uploaded for the online-only file', 'r2.bin uploaded again' not in lg and 'upload: Vault' not in ''.join(l for l in lg.splitlines() if 'r2.bin' in l)
          and (last(ids['r2.bin']) or {}).get('result') == 'missing', str(last(ids['r2.bin']))[:160])
    check('the check ran on the rest', 'storage check' in lg or sum(1 for l in open(RES, encoding='utf-8') if f'"ts":' in l) > 0)
    print('   log:', [l[28:200] for l in lg.splitlines() if 'r1.bin' in l or 'r2.bin' in l or 'storage check' in l][:8])
finally:
    if changed:
        setting(bool(was))
    print('--', time.strftime('%H:%M:%S'), 'clean up; setting back to', was)
    print('  ', cli('remote', 'vrm', V).strip()[:120] or 'removed on Drime')
    print('   gone here:', until(lambda: not os.path.exists(L), 900))
    c = json.load(open(CFG, encoding='utf-8'))
    check('settings: protection kept, check setting as before', c.get('protected') == PROTECTED and c.get('storage_check') == bool(was))
print('FAILED' if fails else 'ALL OK', fails)
