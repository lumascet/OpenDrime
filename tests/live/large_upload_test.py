"""Large files upload from the disk piece by piece: little memory, pausable, and the same content on Drime.

    python -u tests/live/large_upload_test.py [MiB] [--measure app.exe]

--measure only uploads one Vault file with the given app and prints the memory it took (to compare builds).
"""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import ctypes, hashlib, shutil, subprocess, threading, time
from ctypes import wintypes
args = sys.argv[1:]
MEASURE = args[args.index('--measure') + 1] if '--measure' in args else None
MIB = int(args[0]) if args and args[0].isdigit() else 1536
EXE = MEASURE or APP
NAME = '_drime-od-large'
D, V = os.path.join(DRIVE, NAME), os.path.join(VAULT, '_drime-od-tests', NAME)
GROWTH = 700  # MiB the app may add meanwhile: mostly full listings of a big Drime; the upload alone is measured below
ALONE = 320    # MiB for an upload of any size: the uploader's buffers (UPLOAD_MEM_MIB, 256) and the program itself


class PMC(ctypes.Structure):
    _fields_ = [('cb', wintypes.DWORD), ('faults', wintypes.DWORD)] + [(n, ctypes.c_size_t) for n in
                ('peak_ws', 'ws', 'a', 'b', 'c', 'd', 'commit', 'peak_commit', 'private')]


k32, psapi = ctypes.WinDLL('kernel32'), ctypes.WinDLL('psapi')
k32.OpenProcess.restype = wintypes.HANDLE
psapi.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD]


class Mem(threading.Thread):
    """Highest private memory of the app while it runs (MiB)."""
    def __init__(self, pid):
        super().__init__(daemon=True)
        self.h, self.peak, self.start_at, self.on = k32.OpenProcess(0x1010, False, pid), 0, 0, True
        self.start_at = self.now()
        self.start()

    def now(self):
        m = PMC(); m.cb = ctypes.sizeof(m)
        psapi.GetProcessMemoryInfo(self.h, ctypes.byref(m), m.cb)
        return m.private >> 20

    def run(self):
        while self.on:
            self.peak = max(self.peak, self.now())
            time.sleep(0.1)

    def end(self):
        self.on = False
        return f'{self.start_at} MiB before, {self.peak} MiB at most'


def sha(p):
    h = hashlib.sha256()
    with open(p, 'rb') as f:
        while b := f.read(1 << 22):
            h.update(b)
    return h.hexdigest()


def make(p, mib, tail=b'end'):
    h = hashlib.sha256()
    with open(p, 'wb') as f:
        for _ in range(mib):
            b = os.urandom(1 << 20); h.update(b); f.write(b)
        f.write(tail); h.update(tail)   # an odd size: the last part and block are short
    return h.hexdigest()


assert protected() == PROTECTED
for n in ('OpenDrime.exe', 'drime-od-app.exe'):
    subprocess.run(['taskkill', '/F', '/IM', n], capture_output=True)
time.sleep(3)
n0 = os.path.getsize(LOG)


def log():
    with open(LOG, encoding='utf-8', errors='replace') as f:
        f.seek(n0 if os.path.getsize(LOG) >= n0 else 0); return f.read()


def item(name):
    """The newest upload of this file, as the popup knows it."""
    r = pop.ev("return (await window.__TAURI__.core.invoke('get_state')).recent")
    r = [a for a in r if a['kind'] == 'upload' and a['path'].endswith(name)]
    return max(r, key=lambda a: a['id']) if r else {}


def done(name, after=0):
    a = item(name)
    return a.get('done') and not a.get('error') and a['id'] > after


def settle():
    """Let a full listing end first: it takes a few hundred MiB of its own for a moment."""
    n = log().count('refresh: listing')
    pop.ev("await window.__TAURI__.core.invoke('refresh_now'); return 1")
    wait(lambda: log().count('refresh: listing') > n, 600, 1)
    time.sleep(5)


def status():
    return pop.ev("return (await window.__TAURI__.core.invoke('get_state')).status.state")


def back(p):
    """Free the local copy and read the file again from Drime."""
    subprocess.run([CLI, 'free', p], capture_output=True)
    freed = wait(lambda: os.stat(p).st_file_attributes & 0x400000, 60, 1)
    return freed and sha(p)


def shrink(*dirs):
    """Make the big files small before they are deleted: OpenDrime holds large deletes."""
    for d in dirs or (D, V, os.path.join(D, 'folder'), os.path.join(D, 'folder new')):
        for n in os.listdir(d) if os.path.isdir(d) else ():
            if os.path.isfile(os.path.join(d, n)) and os.path.getsize(os.path.join(d, n)) > 100 << 20:
                last = item(n).get('id', 0)
                with open(os.path.join(d, n), 'wb') as f:
                    f.write(b'small')
                wait(lambda: done(n, last), 300, 1)
                time.sleep(2)


app = subprocess.Popen([EXE, '--hidden'], env=dict(os.environ, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=f'--remote-debugging-port={PORT}'))
try:
    check('app started', wait(lambda: 'initial sync done' in log(), 900))
    wait(lambda: page('popup'), 60)
    pop = page('popup')
    os.makedirs(V, exist_ok=True)
    time.sleep(10)
    shrink()  # what an interrupted run left
    big = os.path.join(V, 'vault-big.bin')
    if MEASURE:
        make(big, MIB)
        m = Mem(app.pid)
        ok = wait(lambda: done('vault-big.bin'), 1800, 1)
        print(f'MEASURED {MIB} MiB Vault file, uploaded: {ok}: {m.end()}')
    else:
        os.makedirs(D, exist_ok=True)
        time.sleep(15)
        settle()
        t = time.time()
        h1 = make(big, MIB)
        m = Mem(app.pid)
        check('Vault: uploaded', wait(lambda: done('vault-big.bin'), 1800, 1), f'{time.time() - t:.0f} s')
        check('Vault: memory', m.peak - m.start_at < GROWTH, m.end())
        check('Vault: the same after downloading it again', back(big) == h1)

        db = os.path.join(D, 'drive-big.bin')
        settle()
        h2 = make(db, MIB)
        m = Mem(app.pid)
        check('Drive: upload under way', wait(lambda: 0 < item('drive-big.bin').get('bytes', 0) < MIB << 20, 300, .3))
        pop.ev("await window.__TAURI__.core.invoke('set_paused', {paused: true}); return 1")
        time.sleep(15)
        a = item('drive-big.bin'); time.sleep(10); b = item('drive-big.bin')
        check('paused: the upload waits', not b.get('done') and a['bytes'] == b['bytes'] and status() == 'paused', f"{b['bytes'] >> 20} MiB, {status()}")
        pop.ev("await window.__TAURI__.core.invoke('set_paused', {paused: false}); return 1")
        check('resumed: uploaded', wait(lambda: done('drive-big.bin'), 1800, 1))
        check('it went on where it was (one upload)', log().count('upload: Drive\\' + NAME + '\\drive-big.bin') == 1)
        check('Drive: memory', m.peak - m.start_at < GROWTH, m.end())
        check('Drive: the same after downloading it again', back(db) == h2)

        # the upload alone: the command line tool sends files with the same code, without listing Drime
        f = os.path.join(os.environ['TEMP'], '_drime-od-alone.bin')
        h = make(f, MIB)
        vls = subprocess.run([CLI, 'remote', 'vls', '_drime-od-tests/' + NAME], capture_output=True).stdout.decode('utf-8', 'replace')
        vid = [x.split('\t')[3] for x in vls.splitlines() if x.startswith('_drime-od-tests/' + NAME + '\tfolder')][0]
        for what, a in (('Drive', ['put', f, NAME + '/_drime-od-alone.bin']), ('Vault', ['vput', f, vid])):
            c = subprocess.Popen([CLI, 'remote', *a], stdout=subprocess.PIPE)
            m = Mem(c.pid)
            check(f'{what} upload alone', c.wait(900) == 0 and m.peak < ALONE, m.end())
        os.remove(f)
        for d in (D, V):
            a = os.path.join(d, '_drime-od-alone.bin')
            check(f'{d[len(str(ROOT)) + 1:]}: arrived here, the same content', wait(lambda: os.path.exists(a), 300) and sha(a) == h)
        shrink()
        for d in (D, V):
            os.remove(os.path.join(d, '_drime-od-alone.bin'))

        # edits of files that are on Drime already, and one while it uploads
        for p, n in ((big, 'vault-big.bin'), (db, 'drive-big.bin')):
            last = item(n)['id']
            h = make(p, 60, b'second version')
            check(f'edited {n}: uploaded', wait(lambda: done(n, last), 900, 1))
            check(f'edited {n}: the new content', back(p) == h)
        c = os.path.join(D, 'changing.bin')
        make(c, 700)
        check('changing file: upload under way', wait(lambda: 0 < item('changing.bin').get('bytes', 0) < 700 << 20, 300, .2))
        h = make(c, 40, b'newer')
        check('changed while it uploaded: the newer one is uploaded', wait(lambda: done('changing.bin') and item('changing.bin')['total'] == os.path.getsize(c), 600, 1))
        check('changed while it uploaded: its content', back(c) == h)
        ls = subprocess.run([CLI, 'remote', 'ls', NAME], capture_output=True).stdout.decode('utf-8', 'replace')
        names = sorted(x.split('\t')[0] for x in ls.splitlines() if '\t' in x)
        check('no copies on Drime', [n for n in names if n != '_drime-od-alone.bin'] == ['changing.bin', 'drive-big.bin'], names)

        # a large upload doesn't hold up anything else
        sub = os.path.join(D, 'folder')
        os.makedirs(sub)
        f1 = os.path.join(sub, 'beside.bin')
        h = make(f1, 2500)
        m = Mem(app.pid)
        check('beside: upload under way', wait(lambda: 0 < item('beside.bin').get('bytes', 0) < 2500 << 20, 300, .2))
        def busy(): return not item('beside.bin').get('done')
        open(os.path.join(D, 'small.txt'), 'w').write('small')
        ok = wait(lambda: done('small.txt'), 60, .3)
        check('beside: a small file uploads meanwhile', ok and busy())
        n = log().count('refresh: listing')
        pop.ev("await window.__TAURI__.core.invoke('refresh_now'); return 1")
        ok = wait(lambda: log().count('refresh: listing') > n or not busy(), 300, .5)
        print('     listed meanwhile:', log().count('refresh: listing') > n, 'still uploading:', busy())
        check('beside: uploaded once', wait(lambda: done('beside.bin'), 900, 1) and log().count('folder\\beside.bin (') == 1)
        check('beside: memory for 2,500 MiB', m.peak - m.start_at < GROWTH, m.end())
        check('beside: the same after downloading it again', back(f1) == h)
        check('beside: no conflict copies', sorted(os.listdir(sub)) == ['beside.bin'], os.listdir(sub))

        # its folder is renamed while it uploads
        f2 = os.path.join(sub, 'moving.bin')
        h = make(f2, 2000)
        check('rename: upload under way', wait(lambda: 0 < item('moving.bin').get('bytes', 0) < 2000 << 20, 300, .2))
        sub2 = sub + ' new'
        def ren():
            os.rename(sub, sub2); return True
        check('rename: the folder can be renamed', wait(ren, 20, .3))
        f2 = os.path.join(sub2, 'moving.bin')
        check('rename: uploaded in the new place', wait(lambda: (done('moving.bin') and 'folder new' in item('moving.bin')['path']), 900, 1), item('moving.bin').get('path'))
        check('rename: its content', back(f2) == h)
        ls = subprocess.run([CLI, 'remote', 'ls', NAME + '/folder new'], capture_output=True).stdout.decode('utf-8', 'replace')
        names = sorted(x.split('\t')[0] for x in ls.splitlines() if '\t' in x)
        check('rename: both files there once', names == ['beside.bin', 'moving.bin'], names)
        shrink(sub2)
        shutil.rmtree(sub2)

        # paused while Drime is being listed: it stays paused afterwards
        n = log().count('refresh: listing')
        pop.ev("await window.__TAURI__.core.invoke('refresh_now'); return 1")
        time.sleep(8)
        pop.ev("await window.__TAURI__.core.invoke('set_paused', {paused: true}); return 1")
        check('the listing ended', wait(lambda: log().count('refresh: listing') > n, 600))
        time.sleep(20)
        check('still shown as paused', status() == 'paused' and pop.ev("return document.querySelector('#b-pause').innerText") in ('Resume syncing', 'Sync fortsetzen'), status())
        pop.ev("await window.__TAURI__.core.invoke('set_paused', {paused: false}); return 1")
        # leaving while it uploads: quick, and it starts over at the next start
        q = os.path.join(D, 'quit.bin')
        make(q, 2000)
        wait(lambda: 0 < item('quit.bin').get('bytes', 0) < 2000 << 20, 300, .2)
        t = time.time()
        # not awaited: the window goes away without answering
        pop.ev("setTimeout(() => window.__TAURI__.core.invoke('quit'), 300); return 1")
        ended = wait(lambda: app.poll() is not None, 90, .3)
        check('quit during an upload', ended, f'{time.time() - t:.0f} s')
        n1 = os.path.getsize(LOG)
        app = subprocess.Popen([EXE, '--hidden'], env=dict(os.environ, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=f'--remote-debugging-port={PORT}'))
        def started():
            with open(LOG, encoding='utf-8', errors='replace') as f:
                f.seek(n1); return 'initial sync done' in f.read()
        check('started again', wait(started, 900))
        pop = page('popup')
        check('its upload runs again', wait(lambda: done('quit.bin'), 900, 1))
        check('no upload problems', not [l for l in log().splitlines() if ' ERROR ' in l], [l for l in log().splitlines() if ' ERROR ' in l][:2])
finally:
    try:
        page('popup').ev("await window.__TAURI__.core.invoke('set_paused', {paused: false}); return 1")
    except Exception as e:  # noqa: BLE001
        print('could not resume:', e)
    try:
        shrink()
    except Exception as e:  # noqa: BLE001
        print('could not shrink:', e)
    for p in (D, V):
        shutil.rmtree(p, ignore_errors=True)
    time.sleep(45)  # the app moves them to the trash on Drime
    left = subprocess.run([CLI, 'remote', 'ls', ''], capture_output=True).stdout.decode('utf-8', 'replace')
    check('test folder removed', NAME not in left)
    subprocess.run(['taskkill', '/F', '/PID', str(app.pid)], capture_output=True)
check('protected folders unchanged', protected() == PROTECTED)
summary()
