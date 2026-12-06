"""Folder backup end to end with the installed build: plain (Drime Backups area) and encrypted
(Vault/_drime-od-tests), restore, incremental runs, keep-both, verify, waiting state, the app's own
scheduled run. Everything is test data in _drime-od-* folders and is removed at the end."""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import hashlib, json, os, shutil, subprocess, sys, time
sys.stdout.reconfigure(encoding='utf-8', errors='replace', line_buffering=True)
H = os.environ['USERPROFILE']
SRC, ENC, REST = (os.path.join(H, n) for n in ('_drime-od-backup-src', '_drime-od-backup-enc', '_drime-od-restore'))
PLAIN, ENCN = '_drime-od-backup-plain', '_drime-od-backup-enc'
VDEST = f'_drime-od-tests/{ENCN}'
DTEST = '_drime-od-backuptest'
fails = 0


def check(name, ok, extra=''):
    global fails
    fails += not ok
    print('ok  ' if ok else 'FAIL', name, extra)


ERRS = open(os.path.join(str(REPO / 'target'), 'backup_test-cli.log'), 'a', encoding='utf-8')


def run(*a, t=1500, both=True):
    r = subprocess.run([CLI, *a], capture_output=True, timeout=t)
    err = r.stderr.decode('utf-8', 'replace')
    ERRS.write(f'== {a}\n{err}\n'); ERRS.flush()
    return r.stdout.decode('utf-8', 'replace') + (err if both else '')


def js(*a, t=1500):
    o = run(*a, t=t, both=False)
    starts = [i for i, l in enumerate(o.splitlines()) if l[:1] in '[{']
    return json.loads('\n'.join(o.splitlines()[starts[0]:]))


def sha(p): return hashlib.sha256(open(p, 'rb').read()).hexdigest()


def tree(d):
    out = {}
    for r, _, fs in os.walk(d):
        for f in fs:
            p = os.path.join(r, f)
            out[os.path.relpath(p, d).replace('\\', '/')] = p
    return out


def write(p, data):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    open(p, 'wb').write(data)


def mine(): return [b for b in js('backup', 'remote') if b['name'] == PLAIN]


def protected(): return json.load(open(CFG, encoding='utf-8')).get('protected')


assert protected() == PROTECTED
assert not json.load(open(CFG, encoding='utf-8'))['backups'], 'there are backups configured already'
for d in (SRC, ENC, REST):
    assert not os.path.exists(d), d
# plain source: 5 files that belong in the backup, 4 that the built-in exclusions skip
want = {'a.txt': b'first version\n', 'sub/b.txt': b'b' * 1000, 'sub/deep/c.bin': os.urandom(300 * 1024),
        'big.bin': os.urandom(7 * 1024 * 1024 + 3), 'ünï cødé ✓.txt': 'unicode ✓\n'.encode()}
for rel, data in want.items(): write(os.path.join(SRC, rel), data)
for rel in ('~$doc.docx', 'x.tmp', 'node_modules/m.js', 'Thumbs.db'): write(os.path.join(SRC, rel), b'skip me')
write(os.path.join(ENC, 'e1.txt'), b'encrypted backup test\n')
e2 = os.urandom(2 * 1024 * 1024 + 7)
write(os.path.join(ENC, 'e2', 'e2.bin'), e2)
try:
    print('--', time.strftime('%H:%M:%S'), 'add both')
    print('  ', run('backup', 'add', SRC, '--name', PLAIN).strip())
    print('  ', run('backup', 'add', ENC, '--name', ENCN, '--encrypted', '--vault-dest', VDEST).strip())
    c = json.load(open(CFG, encoding='utf-8'))
    check('two jobs, Vault target set, protection kept', len(c['backups']) == 2 and c['backups'][1]['vault_dest'] == VDEST and protected() == PROTECTED, str([(j['name'], j['vault_dest']) for j in c['backups']]))
    print('--', time.strftime('%H:%M:%S'), 'first run')
    t0 = time.time()
    st = {j['name']: j for j in js('backup', 'run')}
    p, e = st.get(PLAIN, {}), st.get(ENCN, {})
    print(f'   {time.time() - t0:.0f} s')
    check('plain: 5 files uploaded, exclusions skipped', p.get('files') == 5 and p.get('done_files') == 5 and p.get('failed') == 0 and p.get('state') == 'idle', str({k: p.get(k) for k in ('state', 'files', 'done_files', 'failed', 'last_error')}))
    check('encrypted: 2 files uploaded', e.get('files') == 2 and e.get('done_files') == 2 and e.get('failed') == 0, str({k: e.get(k) for k in ('state', 'files', 'done_files', 'failed', 'last_error')}))
    m = mine()
    check('on Drime, as a backup of this PC', len(m) == 1 and m[0]['this_pc'] and m[0]['files'] == 5, str(m))
    bid = m[0]['id'] if m else None
    print('--', time.strftime('%H:%M:%S'), 'restore into an empty folder')
    r = js('backup', 'restore', str(bid), os.path.join(REST, 'one'))
    got = tree(os.path.join(REST, 'one'))
    check('restored: the 5 files, byte for byte', sorted(got) == sorted(want) and all(sha(got[k]) == hashlib.sha256(want[k]).hexdigest() for k in want) and r['failed'] == 0, f"{sorted(got)} {r}")
    dt = max(abs(os.path.getmtime(got[k]) - os.path.getmtime(os.path.join(SRC, k))) for k in got) if got else 99
    check('file times kept', dt < 2.5, f'max diff {dt:.1f} s')
    print('--', time.strftime('%H:%M:%S'), 'second run without changes')
    p = {j['name']: j for j in js('backup', 'run')}[PLAIN]
    check('nothing uploaded again', p['todo_files'] == 0 and p['done_files'] == 0, str({k: p[k] for k in ('todo_files', 'done_files')}))
    print('--', time.strftime('%H:%M:%S'), 'edit a.txt, add new.txt, delete sub/b.txt')
    time.sleep(2)
    write(os.path.join(SRC, 'a.txt'), b'second version, longer\n')
    write(os.path.join(SRC, 'new.txt'), b'new file\n')
    os.remove(os.path.join(SRC, 'sub', 'b.txt'))
    p = {j['name']: j for j in js('backup', 'run')}[PLAIN]
    check('2 uploaded', p['done_files'] == 2 and p['failed'] == 0, str({k: p[k] for k in ('todo_files', 'done_files', 'failed')}))
    m = mine()
    check('the deleted file stays in the backup (6 files)', m and m[0]['files'] == 6, str(m))
    r = js('backup', 'restore', str(bid), os.path.join(REST, 'one'))
    got = tree(os.path.join(REST, 'one'))
    check('restore again: unchanged skipped, the edit kept next to the old copy, the new file added',
          r['skipped'] == 4 and r['kept_both'] == 1 and r['failed'] == 0 and 'a (restored).txt' in got and open(got['a (restored).txt'], 'rb').read() == b'second version, longer\n'
          and open(got['a.txt'], 'rb').read() == want['a.txt'] and 'new.txt' in got, f"{r} {sorted(got)}")
    r = js('backup', 'restore', str(bid), os.path.join(REST, 'part'), '--only', 'sub')
    check('restore of one folder only', sorted(tree(os.path.join(REST, 'part'))) == ['sub/b.txt', 'sub/deep/c.bin'], str(sorted(tree(os.path.join(REST, 'part')))))
    print('--', time.strftime('%H:%M:%S'), 'verify')
    v = js('backup', 'verify', SRC)
    check('plain verify: all checked, none differ', v['checked'] == 5 and not v['mismatched'] and not v['errors'], str(v)[:200])
    v = js('backup', 'verify', ENC)
    check('encrypted verify (decrypted)', v['checked'] == 2 and not v['mismatched'] and not v['errors'], str(v)[:200])
    vl = run('remote', 'vls', VDEST)
    check('Vault shows the encrypted files with their real names and sizes', f'{VDEST}/e1.txt\tfile\t22' in vl and f'{VDEST}/e2/e2.bin\tfile\t{len(e2)}' in vl, vl[:300])
    out = os.path.join(REST, 'e2.bin')
    run('remote', 'vget', f'{VDEST}/e2/e2.bin', out)
    check('encrypted copy decrypts to the same bytes', os.path.exists(out) and open(out, 'rb').read() == e2)
    print('--', time.strftime('%H:%M:%S'), 'folder gone (unplugged drive)')
    os.rename(SRC, SRC + '-away')
    p = {j['name']: j for j in js('backup', 'run')}[PLAIN]
    os.rename(SRC + '-away', SRC)
    check('waits instead of failing', p['state'] == 'waiting' and 'Waiting' in (p['last_error'] or ''), str({k: p[k] for k in ('state', 'last_error')}))
    check('nothing was removed from the backup', mine()[0]['files'] == 6)
    print('--', time.strftime('%H:%M:%S'), 'the app runs it on its own (interval)')
    write(os.path.join(SRC, 'by-app.txt'), b'backed up by the app\n')
    n0 = os.path.getsize(LOG)
    end = time.time() + 45 * 60
    def applog():
        with open(LOG, encoding='utf-8', errors='replace') as f:
            f.seek(n0); return f.read()
    while time.time() < end and not ('_drime-od-backup-src done' in applog()):
        time.sleep(20)
    check('the app backed up the new file', '_drime-od-backup-src done: 1 uploaded, 0 failed' in applog() and mine()[0]['files'] == 7, [l[28:160] for l in applog().splitlines() if 'backup' in l][:4])
    check('settings still have the protected folder', protected() == PROTECTED)
finally:
    print('--', time.strftime('%H:%M:%S'), 'clean up')
    ids = [j.get('remote_id') for j in json.load(open(CFG, encoding='utf-8'))['backups'] if j['name'] == PLAIN and j.get('remote_id')]
    print('   plain backup id:', ids)
    for d in (SRC, ENC):
        print('  ', run('backup', 'remove', d).strip()[-120:] or 'removed', d)
    try:
        m = [{'id': i} for i in ids]
        if m:
            run('remote', 'mkdir', DTEST)
            tid = [l.split('\t')[3] for l in run('remote', 'ls', '').splitlines() if l.startswith(DTEST + '\t')][0]
            print('   convert:', run('probe-post', f'device-backups/{m[0]["id"]}/convert-to-drive', json.dumps({'targetParentId': int(tid), 'targetName': PLAIN})).strip()[:160])
            print('   Drive test folder:', run('remote', 'ls', DTEST).strip()[:160])
            print('  ', run('remote', 'rm', DTEST).strip()[:120])
        left = [b['name'] for b in js('backup', 'remote') if b['name'] == PLAIN]
        check('backup gone from the Backups area', not left and not mine(), str(left))
    except Exception as ex:  # noqa: BLE001
        check('backup gone from the Backups area', False, repr(ex))
    print('  ', run('remote', 'vrm', VDEST).strip()[:120])
    for d in (SRC, ENC, REST, SRC + '-away'):
        shutil.rmtree(d, ignore_errors=True)
    c = json.load(open(CFG, encoding='utf-8'))
    check('no backups configured any more, protection kept', not c['backups'] and c.get('protected') == PROTECTED, str(c['backups'])[:150])
print('FAILED' if fails else 'ALL OK', fails)
