"""Changes on Drime arrive through its change feeds, without full listings in between.

With the test build running (it is started here, the installed OpenDrime is stopped):
F1  while nothing changes, no full listing runs (only the cheap change checks)
F2  a file put on Drime from outside appears here within two minutes (a check, then one full listing)
F3  a Vault folder deleted on Drime disappears here within two minutes
Test data only in Drive/_drime-od-feed and Vault/_drime-od-tests/_drime-od-feed."""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import shutil, subprocess, time

D = '_drime-od-feed'
LD = os.path.join(DRIVE, D)
VD = f'_drime-od-tests/{D}'
LV = os.path.join(VAULT, '_drime-od-tests', D)
TMP = str(REPO / 'target' / 'feed_src.txt')


def cli(*a):
    return subprocess.run([CLI, *a], capture_output=True).stdout.decode('utf-8', 'replace')


class Log:
    """The app's log from a point on (the log may be rotated meanwhile)."""
    def __init__(self):
        self.n = os.path.getsize(LOG)

    def text(self):
        if os.path.getsize(LOG) < self.n:
            self.n = 0
        with open(LOG, encoding='utf-8', errors='replace') as f:
            f.seek(self.n)
            return f.read()

    def full_listings(self):
        return self.text().count('refresh: listing')


assert protected() == PROTECTED
for d in (LD, LV):
    assert not os.path.exists(d), f'{d} is left from an earlier run'
for e in ('OpenDrime.exe', 'drime-od-app.exe'):
    subprocess.run(['taskkill', '/F', '/IM', e], capture_output=True)
time.sleep(3)
log = Log()
subprocess.Popen([APP, '--hidden'])
check('started, first full listing done', wait(lambda: 'initial sync done' in log.text(), 900, 5))
try:
    print('--', time.strftime('%H:%M:%S'), 'F1: idle')
    time.sleep(20)  # the refresh that follows the start may still run
    quiet = Log()
    time.sleep(75)
    check('F1: no full listing while nothing changes', quiet.full_listings() == 0, f'{quiet.full_listings()} in 75 s')

    print('--', time.strftime('%H:%M:%S'), 'F2: a file put on Drime')
    open(TMP, 'w', encoding='utf-8').write('from outside\n')
    cli('remote', 'mkdir', D)
    t0 = time.time()
    cli('remote', 'put', TMP, f'{D}/outside.txt')
    seen = wait(lambda: os.path.exists(os.path.join(LD, 'outside.txt')), 240, 2)
    check('F2: it appears here within two minutes', seen and time.time() - t0 < 120, f'{time.time() - t0:.0f} s')
    check('F2: with its content', seen and open(os.path.join(LD, 'outside.txt'), encoding='utf-8').read() == 'from outside\n')

    print('--', time.strftime('%H:%M:%S'), 'F3: a Vault folder deleted on Drime')
    os.makedirs(LV)
    open(os.path.join(LV, 'v.txt'), 'w', encoding='utf-8').write('vault test\n')
    check('F3: uploaded to the Vault', wait(lambda: f'{VD}/v.txt' in cli('remote', 'vls', VD), 180, 5))
    time.sleep(20)  # let the refresh that follows the upload pass
    t0 = time.time()
    cli('remote', 'vrm', VD)
    gone = wait(lambda: not os.path.exists(LV), 240, 2)
    check('F3: it disappears here within two minutes', gone and time.time() - t0 < 120, f'{time.time() - t0:.0f} s')
    print('   full listings during the test:', log.full_listings(), '| failed change checks:', log.text().count('change check failed'))
finally:
    print('--', time.strftime('%H:%M:%S'), 'clean up')
    cli('remote', 'rm', D)
    cli('remote', 'vrm', VD)
    print('   gone here:', wait(lambda: not os.path.exists(LD) and not os.path.exists(LV), 300, 5))
    if os.path.exists(TMP):
        os.remove(TMP)
    check('protected folders unchanged', protected() == PROTECTED)
summary()
