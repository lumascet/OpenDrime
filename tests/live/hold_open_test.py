"""Started while a sudden loss on Drime is held: files that are only online can still be opened.

Needs little else in Drive (the loss must be most of it). Test data: Drive/_drime-od-hold and
Vault/_drime-od-tests/_drime-od-hold."""
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
APP, CLI = REPO / 'target/fast/drime-od-app.exe', REPO / 'target/fast/drime-od.exe'
ROOT = Path(os.environ.get('DRIME_OD_ROOT', Path.home() / 'DrimeOD'))
LOG = Path(os.environ['APPDATA']) / 'drime-od' / 'drime-od.log'
NAME = '_drime-od-hold'
D, V = ROOT / 'Drive' / NAME, ROOT / 'Vault' / '_drime-od-tests' / NAME
TEXT = b'only online, opened during a hold\n'
bad = 0


def check(what, ok, extra=''):
    global bad
    bad += not ok
    print('ok  ' if ok else 'FAIL', what, extra, flush=True)


def wait(f, t, every=1.0):
    end = time.time() + t
    while time.time() < end:
        if f():
            return True
        time.sleep(every)
    return False


def cli(*a):
    return subprocess.run([str(CLI), *a], capture_output=True).stdout.decode('utf-8', 'replace')


def start():
    n = LOG.stat().st_size
    p = subprocess.Popen([str(APP), '--hidden'])

    def log():
        with open(LOG, encoding='utf-8', errors='replace') as f:
            f.seek(n if LOG.stat().st_size >= n else 0)
            return f.read()
    return p, log


app, log = start()
try:
    check('app started', wait(lambda: 'initial sync done' in log(), 600))
    for d in (D, V):
        shutil.rmtree(d, ignore_errors=True)
    D.mkdir(parents=True)
    V.mkdir(parents=True)
    for i in range(60):
        (D / f'{i:02}.txt').write_text(f'hold {i}')
    v = V / 'v.txt'
    v.write_bytes(TEXT)
    check('uploaded', wait(lambda: cli('remote', 'ls', NAME).count('.txt') == 60 and f'{NAME}/v.txt' in cli('remote', 'vls', f'_drime-od-tests/{NAME}'), 300, 5))
    time.sleep(75)  # one more listing, so that the state on disk knows them
    subprocess.run(['attrib', '+U', '-P', str(v)])
    check('only online', wait(lambda: os.stat(v).st_file_attributes & 0x400000, 60))
    app.kill()
    app.wait()
    cli('remote', 'rm', NAME)
    app, log = start()
    check('held at the start', wait(lambda: 'suddenly disappeared' in log(), 600))
    t = time.time()
    try:
        got = v.read_bytes()
    except OSError as e:
        got = e
    check('opened during the hold', got == TEXT and time.time() - t < 30, f'{time.time() - t:.1f} s')
    check('nothing was removed here', len(list(D.glob('*.txt'))) == 60)
    m = re.findall(r"(\d+) of \d+ items in Drive suddenly disappeared from Drime's list \(Drive\\_drime-od-hold: (\d+)\)", log(), re.I)
    if m and m[-1][0] == m[-1][1]:  # only test files are missing: confirm it
        cli('accept-missing')
    check('confirmed: removed here', wait(lambda: not D.exists(), 600))
finally:
    shutil.rmtree(V, ignore_errors=True)
    time.sleep(20)
    app.kill()
sys.exit(1 if bad else 0)
