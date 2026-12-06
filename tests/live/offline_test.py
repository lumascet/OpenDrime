"""Renames/deletes made while OpenDrime is closed must reach Drime (and not be reverted)."""
import os, subprocess, sys, time
import os as _os, sys as _sys
_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))  # tests/: pkgsafe, common
import pkgsafe  # noqa: F401  (cleans dead Explorer entries at exit)
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
APP = str(REPO / 'target' / 'fast' / 'drime-od-app.exe')
CLI = str(REPO / 'target' / 'fast' / 'drime-od.exe')
ROOT = Path(os.environ['USERPROFILE']) / 'DrimeOD' / 'Drive'
T = '_drime-od-offline'
LOG = Path(os.environ['APPDATA']) / 'drime-od' / 'drime-od.log'


def remote(folder):
    r = subprocess.run([CLI, 'remote', 'ls', folder], capture_output=True, text=True)
    return {l.split('\t')[0] for l in r.stdout.splitlines() if l.strip()}


def wait(cond, what, t=180):
    end = time.time() + t
    while time.time() < end:
        if cond():
            return True
        time.sleep(2)
    print('TIMEOUT', what, flush=True)
    return False


def stop():
    subprocess.run(['powershell', '-c', 'Get-Process drime-od-app -EA 0 | Stop-Process -Force'])
    time.sleep(3)


def start():
    n = len(LOG.read_text(encoding='utf-8', errors='replace').splitlines())
    subprocess.Popen([APP, '--hidden'])
    wait(lambda: 'initial sync done' in '\n'.join(LOG.read_text(encoding='utf-8', errors='replace').splitlines()[n:]), 'initial sync')
    time.sleep(5)


ok = True
d = ROOT / T
if remote(T) or d.exists():  # leftovers of an earlier run
    subprocess.run([CLI, 'remote', 'rm', T], capture_output=True)
    wait(lambda: not d.exists(), 'leftover folder removed', 180)
d.mkdir(exist_ok=True)
(d / 'sub').mkdir(exist_ok=True)
for name in ['keep.txt', 'rename-me.txt', 'delete-me.txt', 'move-me.txt', 'sub/inner.txt', 'sub/del-inner.txt']:
    (d / name).write_text(f'offline test {name}')
(d / 'gone-folder').mkdir(exist_ok=True)
(d / 'gone-folder' / 'x.txt').write_text('x')
wait(lambda: {'keep.txt', 'rename-me.txt', 'delete-me.txt', 'move-me.txt', 'sub', 'gone-folder'} <= remote(T), 'uploads')
wait(lambda: {'inner.txt', 'del-inner.txt'} <= remote(T + '/sub'), 'inner upload')
time.sleep(70)  # one refresh so state.json knows the items
stop()
try:
    (d / 'rename-me.txt').rename(d / 'renamed.txt')
    (d / 'delete-me.txt').unlink()
    (d / 'move-me.txt').rename(d / 'sub' / 'moved.txt')
    (d / 'sub').rename(d / 'sub-renamed')
    (d / 'sub-renamed' / 'del-inner.txt').unlink()
    import shutil
    shutil.rmtree(d / 'gone-folder')
finally:
    start()  # never leave the app stopped
top = remote(T)
sub = remote(T + '/sub-renamed')
checks = {
    'rename reached Drime': 'renamed.txt' in top and 'rename-me.txt' not in top,
    'delete reached Drime': 'delete-me.txt' not in top,
    'folder rename reached Drime': 'sub-renamed' in top and 'sub' not in top,
    'move into renamed folder': {'moved.txt', 'inner.txt'} <= sub and 'move-me.txt' not in top,
    'delete inside renamed folder': 'del-inner.txt' not in sub and not (d / 'sub-renamed' / 'del-inner.txt').exists(),
    'folder delete reached Drime': 'gone-folder' not in top,
    'nothing came back locally': not (d / 'rename-me.txt').exists() and not (d / 'delete-me.txt').exists()
    and not (d / 'sub').exists() and not (d / 'gone-folder').exists(),
    'untouched file kept': 'keep.txt' in top and (d / 'keep.txt').exists(),
}
for k, v in checks.items():
    print('PASS' if v else 'FAIL', k, flush=True)
    ok &= v
print('remote:', sorted(top), sorted(sub), flush=True)
time.sleep(70)  # one more refresh with the offline changes applied
subprocess.run([CLI, 'remote', 'rm', T], capture_output=True)
gone = wait(lambda: not d.exists(), 'local folder removed after the remote delete', 180)
time.sleep(70)
gone = gone and not d.exists()
print('PASS' if gone else 'FAIL', 'deleting the folder on Drime afterwards removes it here (nothing resurrected)', flush=True)
ok &= gone
sys.exit(0 if ok else 1)
