"""The missing-items message must leave the issue list and the open popup once the hold is over."""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import json, shutil, subprocess, time
NAME = f'_drime-od-hold-{int(time.time())}'
D = os.path.join(DRIVE, NAME)
def cli(*a): return subprocess.run([CLI, 'remote', *a], capture_output=True).stdout.decode('utf-8', 'replace')
def ls(p): return [l.split('\t') for l in cli('ls', p).splitlines() if '\t' in l]
assert protected() == PROTECTED
subprocess.run(['taskkill', '/F', '/IM', 'OpenDrime.exe'], capture_output=True)
subprocess.run(['taskkill', '/F', '/IM', 'drime-od-app.exe'], capture_output=True)
time.sleep(3)
n0 = os.path.getsize(LOG)
def log():
    with open(LOG, encoding='utf-8', errors='replace') as f:
        f.seek(n0); return f.read()
env = dict(os.environ, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=f'--remote-debugging-port={PORT}')
subprocess.Popen([APP, '--hidden'], env=env)
made = False
try:
    check('app started', wait(lambda: 'initial sync done' in log(), 600))
    os.makedirs(D); made = True
    for i in range(60): open(os.path.join(D, f'f{i:02d}.txt'), 'w').write(f'content {i}')
    check('60 files on Drime', wait(lambda: len(ls(NAME)) == 60, 240))
    # a full listing that began after the uploads, so Drime's list has shown them and they are
    # ordinary items (the change check starts one; a second is asked for to be sure)
    pop = page('popup')
    n = log().count('refresh: listing')
    first = wait(lambda: log().count('refresh: listing') >= n + 1, 300)
    pop.ev("await window.__TAURI__.core.invoke('refresh_now'); return 1")
    check('two refreshes', first and wait(lambda: log().count('refresh: listing') >= n + 2, 300))
    iss = "return (await window.__TAURI__.core.invoke('get_state')).issues.map(i=>i.message)"
    dom = "document.querySelector('[data-tab=issues]').click(); await new Promise(r=>setTimeout(r,1500)); return [document.querySelector('#icount').hidden, document.body.innerText.includes('suddenly disappeared')]"
    check('no message before', pop.ev(iss) == [] , str(pop.ev(iss))[:200])
    fid = [x[3] for x in ls('') if x[0] == NAME][0]
    cli('rm', NAME)
    check('held', wait(lambda: 'suddenly disappeared' in log(), 900), [l for l in log().splitlines() if 'suddenly' in l][:1])
    time.sleep(3)
    a, b = pop.ev(iss), pop.ev(dom)
    check('message in the list and in the popup', len(a) == 1 and 'suddenly' in a[0] and b == [False, True], str((a, b))[:200])
    check('nothing removed here', len(os.listdir(D)) == 60)
    cli('restore', fid)
    check('restored on Drime', wait(lambda: len(ls(NAME)) == 60, 120))
    n = log().count('refresh: listing')
    check('next good refresh', wait(lambda: log().count('refresh: listing') > n, 900))
    time.sleep(3)
    a, b = pop.ev("await new Promise(r=>setTimeout(r,500)); return [document.querySelector('#icount').hidden, document.body.innerText.includes('suddenly disappeared')]"), pop.ev(iss)
    check('message gone from the open popup and the list', a == [True, False] and b == [], str((a, b))[:200])
    check('files still here', len(os.listdir(D)) == 60)
finally:
    if made and os.path.isdir(D) and [x for x in ls('') if x[0] == NAME]:
        shutil.rmtree(D)
        check('test folder removed (60 files, below the limit)', wait(lambda: not [x for x in ls('') if x[0] == NAME], 120))
    subprocess.run(['taskkill', '/F', '/IM', 'drime-od-app.exe'], capture_output=True)
summary()
