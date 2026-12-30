"""Files replaced here while Drime is being listed keep their new content, and a folder that Windows
refuses to delete (not empty) stays on Drime.

    python -u tests/live/stale_listing_test.py
"""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import shutil, stat, subprocess, time
NAME = '_drime-od-stale'
D, V = os.path.join(DRIVE, NAME), os.path.join(VAULT, '_drime-od-tests', NAME)

assert protected() == PROTECTED
out = subprocess.run(['tasklist'], capture_output=True).stdout.lower()
if b'opendrime.exe' in out or b'drime-od-app.exe' in out:
    sys.exit('close OpenDrime first')
n0 = os.path.getsize(LOG)


def log():
    with open(LOG, encoding='utf-8', errors='replace') as f:
        f.seek(n0 if os.path.getsize(LOG) >= n0 else 0); return f.read()


def uploads(name):
    r = pop.ev("return (await window.__TAURI__.core.invoke('get_state')).recent")
    return len([a for a in r if a['kind'] == 'upload' and a['path'].endswith(name) and a.get('done') and not a.get('error')])


def listed():
    return log().count('refresh: listing')


def refresh():
    pop.ev("window.__TAURI__.core.invoke('refresh_now'); return 1")


def remote(path):
    return subprocess.run([CLI, 'remote', 'ls', path], capture_output=True).stdout.decode('utf-8', 'replace')


def write(p, b):
    with open(p, 'wb') as f:
        f.write(b)


def read(p):
    with open(p, 'rb') as f:
        return f.read()


app = subprocess.Popen([APP, '--hidden'], env=dict(os.environ, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=f'--remote-debugging-port={PORT}'))
try:
    check('app started', wait(lambda: 'initial sync done' in log(), 900))
    wait(lambda: page('popup'), 60)
    pop = page('popup')
    files = {}
    for d in (D, V):
        os.makedirs(d, exist_ok=True)
        for what, new in (('shorter', b'short'), ('samesize', b'B' * 5000)):
            p = os.path.join(d, f'{what}-{"d" if d == D else "v"}.txt')
            write(p, b'A' * 5000)
            files[p] = new
    check('test files uploaded', wait(lambda: all(uploads(os.path.basename(p)) == 1 for p in files), 300))
    # let the listing that the uploads caused pass, then replace everything during the next one
    n = listed(); refresh()
    check('listed', wait(lambda: listed() > n, 600, 1))
    time.sleep(30)
    n = listed(); refresh()
    time.sleep(6)
    for p, new in files.items():
        write(p, new)
    ok = wait(lambda: all(uploads(os.path.basename(p)) == 2 for p in files), 300, .5)
    check('replaced and uploaded while Drime was listed', ok and listed() == n)
    for i in (1, 2):
        check(f'listing {i} ended', wait(lambda: listed() >= n + i, 900, 1))
        time.sleep(3)
        bad = [os.path.basename(p) for p, new in files.items() if os.path.getsize(p) != len(new) or read(p) != new]
        check(f'listing {i}: the new content is still here', not bad, bad)
        if i == 1:
            time.sleep(20); refresh()
    bad = [l for l in log().splitlines() if 'remote change' in l and NAME in l]
    check('not taken for changes on Drime', not bad, bad[:2])

    # Windows refuses to delete a folder with something in it: it must stay on Drime too
    sub = os.path.join(D, 'full')
    os.makedirs(sub)
    write(os.path.join(sub, 'inside.txt'), b'inside')
    check('folder uploaded', wait(lambda: uploads('inside.txt') == 1, 300))
    try:
        os.rmdir(sub); err = 0
    except OSError as e:
        err = e.winerror
    check('Windows says: not empty', err == 145, err)
    time.sleep(10)
    check('the folder is still on Drime', 'full' in remote(NAME) and 'inside.txt' in remote(NAME + '/full'))
    os.remove(os.path.join(sub, 'inside.txt')); os.rmdir(sub)
    check('emptied, it is deleted there as well', wait(lambda: '\nfull\t' not in '\n' + remote(NAME), 60))

    # a read-only file that Windows refuses to delete: it stays on Drime, too
    for d, ls in ((D, lambda: remote(NAME)), (V, lambda: subprocess.run([CLI, 'remote', 'vls', '_drime-od-tests/' + NAME], capture_output=True).stdout.decode('utf-8', 'replace'))):
        area = 'Drive' if d == D else 'Vault'
        name = f'readonly-{area}.txt'
        p = os.path.join(d, name)
        write(p, b'readonly')
        check(f'{area}: read-only file uploaded', wait(lambda: uploads(name) == 1, 300))
        os.chmod(p, stat.S_IREAD)
        time.sleep(8)
        try:
            os.remove(p); err = 0
        except OSError as e:
            err = e.winerror
        check(f'{area}: Windows refuses the delete', err == 5, err)
        time.sleep(10)
        check(f'{area}: still on Drime', name in ls())
        n = listed(); refresh()
        wait(lambda: listed() > n, 600, 1)
        time.sleep(5)
        check(f'{area}: still here after a listing, not uploaded again', os.path.exists(p) and read(p) == b'readonly' and uploads(name) == 1)
        os.chmod(p, stat.S_IWRITE)
        time.sleep(5)
        os.remove(p)
        time.sleep(8)
        check(f'{area}: a delete that works is one there as well', name not in ls())
finally:
    for p in (D, V):
        shutil.rmtree(p, ignore_errors=True)
    time.sleep(30)
    check('test folder removed', NAME not in remote(''))
    subprocess.run(['taskkill', '/F', '/PID', str(app.pid)], capture_output=True)
check('protected folders unchanged', protected() == PROTECTED)
summary()
