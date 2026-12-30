"""Protection test with the real app. A stand-in is protected through DRIME_OD_TEST_PROTECT (it only
adds protection): Drive/_drime-od-guard/inner/secret. Never touches the real backups folder."""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from common import *  # noqa: F401,F403  (paths, helpers)
import ctypes, json, os, shutil, subprocess, sys, time
sys.stdout.reconfigure(encoding='utf-8', errors='replace', line_buffering=True)
R = DRIVE
G = os.path.join(R, '_drime-od-guard')
LOG = os.path.join(os.environ['APPDATA'], 'drime-od', 'drime-od.log')
plain = {k: v for k, v in os.environ.items() if k != 'DRIME_OD_TEST_PROTECT'}
prot = plain
CFG = os.path.join(os.environ['APPDATA'], 'drime-od', 'config.json'); BAK = CFG.replace('config.json', 'config.bak.json')
GOOD = open(CFG, 'rb').read(); GOODBAK = open(BAK, 'rb').read()
assert json.loads(GOOD)['protected'] == PROTECTED


def set_cfg(paths):
    c = json.loads(GOOD); c['protected'] = paths
    for f in (CFG, BAK): open(f, 'wb').write(json.dumps(c, indent=2, ensure_ascii=False).encode())
fails = 0


def cli(*a, env=plain):
    r = subprocess.run([CLI, 'remote', *a], capture_output=True, env=env)
    return (r.stdout + r.stderr).decode('utf-8', 'replace')


def ls(p): return {l.split('\t')[0] for l in cli('ls', p).splitlines() if '\t' in l}


def check(name, ok, extra=''):
    global fails
    fails += not ok
    print('ok  ' if ok else 'FAIL', name, extra)


def wait(c, t=240):
    e = time.time() + t
    while time.time() < e:
        if c(): return True
        time.sleep(3)
    return False


def intact(): return 'inner' in ls('_drime-od-guard') and 'secret' in ls('_drime-od-guard/inner') and 'data.bin' in ls('_drime-od-guard/inner/secret')


def start(env):
    n = os.path.getsize(LOG)
    subprocess.Popen([APP, '--hidden'], env=env)

    def ready():
        with open(LOG, encoding='utf-8', errors='replace') as f:
            f.seek(n); t = f.read()
        return 'initial sync done' in t or 'initial listing' in t
    return wait(ready, 300)


def stop():
    subprocess.run(['taskkill', '/F', '/IM', 'drime-od-app.exe'], capture_output=True); time.sleep(3)


def recycle(p):
    class S(ctypes.Structure):
        _fields_ = [('hwnd', ctypes.c_void_p), ('wFunc', ctypes.c_uint), ('pFrom', ctypes.c_wchar_p), ('pTo', ctypes.c_wchar_p),
                    ('fFlags', ctypes.c_ushort), ('aborted', ctypes.c_int), ('map', ctypes.c_void_p), ('title', ctypes.c_wchar_p)]
    s = S(None, 3, p + '\0', None, 0x40 | 0x10 | 0x4 | 0x400, 0, None, None)   # delete, ALLOWUNDO, no UI
    return ctypes.windll.shell32.SHFileOperationW(ctypes.byref(s))


assert subprocess.run(['tasklist'], capture_output=True, text=True).stdout.count('OpenDrime.exe') == 0
def backups():
    """What is in the real backups folder and in proxmox: names, types and ids. Not the sizes: the backup
    server may be writing to it meanwhile."""
    return [[l.split('\t')[i] for i in (0, 1, 3)] for p in ('backups', 'backups/proxmox') for l in cli('ls', p).splitlines() if l.count('\t') == 3]


before = backups()
assert before
try:
    # build the stand-in on Drime, then start the app with the protection on
    cli('mkdir', '_drime-od-guard'); cli('mkdir', '_drime-od-guard/inner'); cli('mkdir', '_drime-od-guard/inner/secret')
    f = os.path.join(os.environ['TEMP'], 'od-guard.bin'); open(f, 'wb').write(os.urandom(20000))
    cli('put', f, '_drime-od-guard/inner/secret/data.bin'); cli('put', f, '_drime-od-guard/other.txt'); cli('put', f, '_drime-od-guard/free.txt')
    check('stand-in exists on Drime', intact())
    set_cfg(PROTECTED + ['_drime-od-guard/inner/secret'])
    check('app started', start(prot))
    check('visible part is local', wait(lambda: os.path.isdir(os.path.join(G, 'inner'))))
    check('protected part is hidden locally', not os.path.exists(os.path.join(G, 'inner', 'secret')))

    print('-- through the app')
    r = recycle(os.path.join(G, 'inner')); time.sleep(8)
    check('Recycle Bin: folder above it', intact(), f'(shell {r})')
    r = recycle(G); time.sleep(8)
    check('Recycle Bin: top folder', intact(), f'(shell {r})')
    for what, p in (('folder above it', os.path.join(G, 'inner')), ('top folder', G)):
        try: os.rmdir(p) if what[0] == 'f' else shutil.rmtree(p)
        except OSError as e: r = e.winerror
        time.sleep(8)
        check(f'direct delete: {what}', intact(), f'(error {r})')
    for what, src, dst in (('rename the folder above', os.path.join(G, 'inner'), os.path.join(G, 'renamed')),
                           ('rename the top folder', G, os.path.join(R, '_drime-od-guard2')),
                           ('move out of the sync folder', G, os.path.join(os.environ['TEMP'], 'od-moved-out'))):
        try: os.rename(src, dst); r = 'ALLOWED'
        except OSError as e: r = e.winerror
        time.sleep(8)
        check(what, intact(), f'({r})')
    if os.path.isdir(os.path.join(G, 'inner')):
        try:
            os.makedirs(os.path.join(G, 'inner', 'secret')); open(os.path.join(G, 'inner', 'secret', 'evil.txt'), 'w').write('x')
        except OSError as e: print('   (create refused', e.winerror, ')')
        time.sleep(25)
        check('local folder of the same name is not uploaded into it', ls('_drime-od-guard/inner/secret') == {'data.bin'} and len([1 for l in cli('ls', '_drime-od-guard/inner').splitlines() if l.startswith('secret')]) == 1)
    print('-- ordinary things next to it still work')
    if os.path.isdir(G):
        open(os.path.join(G, 'free.txt'), 'wb').write(os.urandom(5000))
        check('an ordinary new file uploads', wait(lambda: 'free.txt' in ls('_drime-od-guard'), 120)); time.sleep(10)
        os.remove(os.path.join(G, 'free.txt'))
        check('deleting an unprotected file still reaches Drime', wait(lambda: 'free.txt' not in ls('_drime-od-guard'), 60))
    print('-- command line')
    for a in (('rm', '_drime-od-guard'), ('rm', '_drime-od-guard/inner'), ('rm', '_drime-od-guard/inner/secret/data.bin'),
              ('rename', '_drime-od-guard/inner', 'x'), ('mv', '_drime-od-guard/inner/secret', ''), ('replace', f, '_drime-od-guard/inner/secret/data.bin')):
        o = cli(*a, env=prot)
        check('refused: ' + ' '.join(a[:1] + a[-1:]), 'refus' in o and intact(), o.strip()[-70:])
    print('-- deleted while the app is not running')
    stop()
    shutil.rmtree(G, ignore_errors=True)
    print('   local folder gone:', not os.path.exists(G))
    check('app started again', start(prot)); time.sleep(40)
    check('startup did not delete it on Drime', intact())
    check('the app kept both entries in the settings', json.load(open(CFG, encoding='utf-8'))['protected'] == PROTECTED + ['_drime-od-guard/inner/secret'])
    print('-- command line: adding to the protected folder')
    o = cli('put', f, '_drime-od-guard/inner/secret/new.bin'); check('put refused', 'refus' in o and ls('_drime-od-guard/inner/secret') == {'data.bin'}, o.strip()[-60:])
    o = cli('mkdir', '_drime-od-guard/inner/secret/newdir'); check('mkdir refused', 'refus' in o and ls('_drime-od-guard/inner/secret') == {'data.bin'}, o.strip()[-60:])
    print('-- settings damaged or lost (app stopped)')
    stop()
    for what, data in (('damaged', b'{ "protected": ["backups/pro'), ('empty file', b''), ('lost', None)):
        if data is None: os.remove(CFG)
        else: open(CFG, 'wb').write(data)
        o = cli('rm', '_drime-od-guard'); check(f'{what}: delete refused', 'refus' in o and intact(), o.strip()[-70:])
        o = cli('mkdir', '_drime-od-guard/inner/x'); check(f'{what}: create refused', 'refus' in o, o.strip()[-60:])
        n = os.path.getsize(LOG); subprocess.Popen([APP, '--hidden'], env=plain); time.sleep(25)
        with open(LOG, encoding='utf-8', errors='replace') as h: h.seek(n); t = h.read()
        check(f'{what}: the app does not start syncing', 'connected' not in t, [l[28:110] for l in t.splitlines() if 'config' in l][:1])
        stop()
        now = open(CFG, 'rb').read() if os.path.exists(CFG) else None
        check(f'{what}: the file was not overwritten', now == data)
finally:
    stop()
    for p0, b0 in ((CFG, GOOD), (BAK, GOODBAK)): open(p0, 'wb').write(b0)
    print('settings restored', json.load(open(CFG, encoding='utf-8'))['protected'])
    print('-- cleanup'); o = cli('rm', '_drime-od-guard'); print('  ', o.strip()[-80:] or 'stand-in moved to the trash')
    shutil.rmtree(os.path.join(os.environ['TEMP'], 'od-moved-out'), ignore_errors=True)
check('real backups listing unchanged', before == backups(), before)
print('FAILED' if fails else 'ALL OK', fails)
