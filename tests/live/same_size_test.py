"""Same-size edits, with the test build running (test data in Drive/_drime-od-same only):
A  a file made here, then replaced on Drime with other content of the same size -> new content here
B  a file made on Drime and opened here, then replaced on Drime the same way -> new content here
C  while OpenDrime is closed, a synced file is replaced here by other content of the same size
   (not a placeholder any more) -> uploaded as the next version, not taken as unchanged
D  the same, but an exact copy with the same file time -> taken as unchanged, nothing uploaded"""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import os, subprocess, sys, time
sys.stdout.reconfigure(encoding='utf-8', errors='replace', line_buffering=True)
D = '_drime-od-same'
L = os.path.join(DRIVE, D)
S = str(REPO / 'target')  # temporary files
WAIT = 720
fails = 0


def check(name, ok, extra=''):
    global fails
    fails += not ok
    print('PASS' if ok else 'FAIL', name, extra)


def cli(*a):
    return subprocess.run([CLI, *a], capture_output=True).stdout.decode('utf-8', 'replace')


def remote(name):
    out = os.path.join(S, 'same_get.bin')
    if os.path.exists(out):
        os.remove(out)
    cli('remote', 'get', f'{D}/{name}', out)
    return open(out, 'rb').read() if os.path.exists(out) else None


def until(f, t=WAIT, step=10):
    end = time.time() + t
    while time.time() < end:
        try:
            if f():
                return True
        except OSError:
            pass
        time.sleep(step)
    return False


def read(name):
    with open(os.path.join(L, name), 'rb') as f:
        return f.read()


def tmp(data):
    p = os.path.join(S, 'same_src.bin')
    open(p, 'wb').write(data)
    return p


def stop():
    subprocess.run(['taskkill', '/F', '/IM', 'drime-od-app.exe'], capture_output=True)
    time.sleep(4)


def start():
    n = os.path.getsize(LOG)
    subprocess.run(['cmd', '/c', 'start', '', APP, '--hidden'])
    def done():
        with open(LOG, encoding='utf-8', errors='replace') as f:
            f.seek(n)
            return 'initial sync done' in f.read()
    ok = until(done, 900)
    with open(LOG, encoding='utf-8', errors='replace') as f:
        f.seek(n)
        return ok, f.read()


A, B, C = (bytes([c]) * 5000 for c in b'ABC')
try:
    os.makedirs(L, exist_ok=False)
    print('--', time.strftime('%H:%M:%S'), 'A: made here, replaced on Drime')
    open(os.path.join(L, 'a.txt'), 'wb').write(A)
    check('A uploaded', until(lambda: remote('a.txt') == A))
    check('A has its content here', read('a.txt') == A)
    cli('remote', 'replace', tmp(B), f'{D}/a.txt')
    t0 = time.time()
    check('A: the same-size edit on Drime arrives here', until(lambda: read('a.txt') == B), f'{time.time() - t0:.0f} s')

    print('--', time.strftime('%H:%M:%S'), 'B: made on Drime, opened here, replaced on Drime')
    cli('remote', 'put', tmp(A), f'{D}/b.txt')
    check('B arrives here', until(lambda: os.path.exists(os.path.join(L, 'b.txt'))))
    check('B opens with its content', read('b.txt') == A)
    time.sleep(5)
    cli('remote', 'replace', tmp(B), f'{D}/b.txt')
    t0 = time.time()
    check('B: the same-size edit on Drime arrives here', until(lambda: read('b.txt') == B), f'{time.time() - t0:.0f} s')

    print('--', time.strftime('%H:%M:%S'), 'C/D: replaced here while OpenDrime is closed')
    open(os.path.join(L, 'c.txt'), 'wb').write(A)
    check('C uploaded', until(lambda: remote('c.txt') == A))
    d_bytes, d_ns = read('b.txt'), os.stat(os.path.join(L, 'b.txt')).st_mtime_ns
    versions_b = cli('remote', 'versions', f'{D}/b.txt').count('\n')
    # a refresh after the upload, so the state on disk knows c.txt as this PC's own (else a
    # different file at its path after the restart is a name clash and kept as a conflict copy)
    n1 = os.path.getsize(LOG)
    def refreshed():
        with open(LOG, encoding='utf-8', errors='replace') as f:
            f.seek(n1)
            return 'refresh: listing' in f.read()
    check('a refresh after the uploads', until(refreshed, 600, 5))
    time.sleep(5)
    stop()
    os.remove(os.path.join(L, 'c.txt'))
    open(os.path.join(L, 'c.txt'), 'wb').write(C)
    os.remove(os.path.join(L, 'b.txt'))
    open(os.path.join(L, 'b.txt'), 'wb').write(d_bytes)
    os.utime(os.path.join(L, 'b.txt'), ns=(d_ns, d_ns))
    ok, log = start()
    check('restarted', ok)
    check('C: other content of the same size goes up as the next version', until(lambda: remote('c.txt') == C, 600), [l[28:170] for l in log.splitlines() if 'c.txt' in l][:3])
    check('C keeps its content here', read('c.txt') == C)
    check('D: the exact copy is taken as unchanged', 'adopted existing local item as Drive\\' + D + '\\b.txt' in log, [l[28:170] for l in log.splitlines() if 'b.txt' in l][:3])
    time.sleep(60)
    check('D: nothing uploaded for it', cli('remote', 'versions', f'{D}/b.txt').count('\n') == versions_b and remote('b.txt') == B)
finally:
    print('--', time.strftime('%H:%M:%S'), 'clean up')
    print('  ', cli('remote', 'rm', D).strip()[:120] or 'trashed on Drime')
    print('   gone here:', until(lambda: not os.path.exists(L), 900))
print('FAILED' if fails else 'ALL OK', fails)
