"""Hold at start + uploads while held + early confirmation + button (real app, own test folders)."""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import json, shutil, subprocess, time
T = int(time.time())
NAME, KEEP, NEW = f'_drime-od-hold-{T}', f'_drime-od-keep-{T}', f'_drime-od-new-{T}'
DR = DRIVE
D, K = os.path.join(DR, NAME), os.path.join(DR, KEEP)
FLAG = os.path.join(os.environ['APPDATA'], 'drime-od', 'accept-missing')


def cli(*a): return subprocess.run([CLI, 'remote', *a], capture_output=True).stdout.decode('utf-8', 'replace')
def ls(p): return [l.split('\t') for l in cli('ls', p).splitlines() if '\t' in l]
def names(p): return sorted(x[0] for x in ls(p))


assert protected() == PROTECTED
assert not os.path.exists(FLAG)
ROOT0 = names('')  # the Drive root as it was: test folders come and go, the rest stays
assert not any(n.startswith('_drime-od-') for n in ROOT0), ROOT0
n0 = 0


def log():
    with open(LOG, encoding='utf-8', errors='replace') as f:
        f.seek(n0); return f.read()


def stop():
    for e in ('OpenDrime.exe', 'drime-od-app.exe'): subprocess.run(['taskkill', '/F', '/IM', e], capture_output=True)
    time.sleep(3)


def start():
    global n0
    n0 = os.path.getsize(LOG)
    subprocess.Popen([APP, '--hidden'], env=dict(os.environ, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=f'--remote-debugging-port={PORT}'))


def held(): return [l for l in log().splitlines() if 'WARN' in l and 'suddenly disappeared' in l]


stop(); start()
try:
    check('app started, nothing held', wait(lambda: 'initial sync done' in log(), 600) and not held(), str(held())[:200])
    os.makedirs(D); os.makedirs(K)
    for i in range(60): open(os.path.join(D, f'f{i:02d}.txt'), 'w').write(f'content {i}')
    for i in range(3): open(os.path.join(K, f'k{i}.txt'), 'w').write(f'keep {i}')
    check('files on Drime', wait(lambda: len(ls(NAME)) == 60 and len(ls(KEEP)) == 3, 240))
    # a full listing that began after the uploads (the change check starts one; a second is asked for)
    n = log().count('refresh: listing')
    first = wait(lambda: log().count('refresh: listing') >= n + 1, 300)
    page('popup').ev("await window.__TAURI__.core.invoke('refresh_now'); return 1")
    check('two refreshes', first and wait(lambda: log().count('refresh: listing') >= n + 2, 300))
    time.sleep(5)
    stop()
    print('-- closed: 60 files deleted on Drime; here a rename and a delete; a confirmation before any report')
    cli('rm', NAME)
    os.rename(os.path.join(K, 'k0.txt'), os.path.join(K, 'k0-renamed.txt'))
    os.remove(os.path.join(K, 'k1.txt'))
    subprocess.run([CLI, 'accept-missing'], capture_output=True)
    check('confirmation written', os.path.exists(FLAG))
    start()
    check('held at start', wait(lambda: held(), 600) and 'accepted by the user' not in log(), str(held()[:1])[:230])
    print('-- uploads while held')
    open(os.path.join(K, 'new-while-held.txt'), 'w').write('new')
    os.makedirs(os.path.join(DR, NEW))
    for i in range(3): open(os.path.join(DR, NEW, f'n{i}.txt'), 'w').write(f'new {i}')
    check('new top-level folder uploaded while held', wait(lambda: len(ls(NEW)) == 3, 240) and 'refresh: listing' not in log())
    h = len(held())
    check('STILL held at the next two refreshes', wait(lambda: len(held()) >= h + 2 or 'refresh: listing' in log(), 1500) and 'refresh: listing' not in log() and 'accepted by the user' not in log(), str([l[:27] for l in held()]))
    check('nothing removed here', os.path.isdir(D) and len(os.listdir(D)) == 60)
    check('no offline change applied yet', 'k1.txt' in names(KEEP) and 'k0.txt' in names(KEEP))
    if os.path.exists(FLAG): os.remove(FLAG)
    print('-- the button')
    pop = page('popup')
    iss = "return (await window.__TAURI__.core.invoke('get_state')).issues.map(i=>i.message).filter(m=>m.includes('suddenly'))"
    btn = "document.querySelector('[data-tab=issues]').click(); await new Promise(r=>setTimeout(r,1500)); return [...document.querySelectorAll('.gone')].map(b=>b.textContent)"
    a, b = pop.ev(iss), pop.ev(btn)
    ok = isinstance(a, list) and len(a) == 1 and a[0].startswith('61 of ') and f'(drive\\{NAME}: 61)' in a[0].replace('(Drive', '(drive')
    check('one message, names the folder, one button', ok and len(b) == 1, f'{a} {b}')
    v = pop.ev("return await window.__TAURI__.core.invoke('accept_missing',{message:'something else'})")
    check('another message confirms nothing', isinstance(v, dict) and 'error' in v, str(v))
    b = pop.ev("document.querySelector('.gone').click(); await new Promise(r=>setTimeout(r,500)); return [...document.querySelectorAll('.gone')].map(b=>b.textContent)")
    check('one click only asks again', len(b) == 1 and 'confirmed by the user' not in log(), str(b))
    if ok:
        r = pop.ev("""for (let i=0;i<3;i++){const x=document.querySelector('.gone'); if(!x) break; x.click(); await new Promise(r=>setTimeout(r,700));} return document.querySelectorAll('.gone').length""")
        check('confirmed: message gone at once', r == 0 and pop.ev(iss) == [] and 'missing items confirmed by the user' in log(), str(r))
        check('applied: folder removed here', wait(lambda: 'accepted by the user' in log() and not os.path.exists(D), 900))
        check('changes made while closed arrive', wait(lambda: names(KEEP) == ['k0-renamed.txt', 'k2.txt', 'new-while-held.txt'], 120), str(names(KEEP)))
        check('and are the same here', sorted(os.listdir(K)) == ['k0-renamed.txt', 'k2.txt', 'new-while-held.txt'], str(os.listdir(K)))
        n = log().count('refresh: listing')
        pop.ev("await window.__TAURI__.core.invoke('refresh_now'); return 1")
        check('next refresh is normal', wait(lambda: log().count('refresh: listing') > n, 900) and pop.ev(iss) == [])
        check('no conflict copies', not [x for x in os.listdir(K) if 'conflict' in x])
    check('new folder intact', len(ls(NEW)) == 3 and sorted(os.listdir(os.path.join(DR, NEW))) == ['n0.txt', 'n1.txt', 'n2.txt'], str(names(NEW)))
    check('the rest of the Drive root still listed', all(n in names('') for n in ROOT0))
    e = [l for l in log().splitlines() if ' ERROR ' in l and 'suddenly disappeared' not in l]
    check('no other errors', not e, str(e[:2]))
finally:
    if os.path.exists(FLAG): os.remove(FLAG)
    if os.path.isdir(K) and KEEP in names(''):
        shutil.rmtree(K); shutil.rmtree(os.path.join(DR, NEW), ignore_errors=True)
        check('keep folder removed', wait(lambda: names('') == ROOT0, 180))
        n = log().count('refresh: listing')
        wait(lambda: log().count('refresh: listing') > n, 600)
    stop()
summary()
