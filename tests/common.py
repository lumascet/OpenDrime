"""Shared paths and helpers for the live tests.

The live tests drive the real app against a real Drime account. They only create and remove items in
`_drime-od-*` test folders, and check that the settings' protected folders are the same afterwards as
before. Build first (`scripts/build.ps1`); the tests use target/<DRIME_OD_TEST_PROFILE> (default: fast).
"""
import base64, ctypes, json, os, socket, struct, subprocess, sys, time, urllib.request
from pathlib import Path

sys.stdout.reconfigure(encoding='utf-8', errors='replace', line_buffering=True)

REPO = Path(__file__).resolve().parents[1]
TARGET = REPO / 'target' / os.environ.get('DRIME_OD_TEST_PROFILE', 'fast')
APP = str(TARGET / 'drime-od-app.exe')
CLI = str(TARGET / 'drime-od.exe')

APPD = Path(os.environ['APPDATA']) / 'drime-od'
LOG = str(APPD / 'drime-od.log')
CFG = str(APPD / 'config.json')
BAK = str(APPD / 'config.bak.json')
_cfg = json.load(open(CFG, encoding='utf-8'))
ROOT = Path(_cfg.get('root') or Path(os.environ['USERPROFILE']) / 'DrimeOD')
DRIVE = str(ROOT / 'Drive')
VAULT = str(ROOT / 'Vault')
# the protected folders as the tests found them: they must be the same afterwards
PROTECTED = list(_cfg.get('protected') or [])

PORT = 9229          # WebView2 remote debugging, for tests that look into the app's windows
FAILS = []


def check(name, ok, extra=''):
    if not ok:
        FAILS.append(name)
    print('ok  ' if ok else 'FAIL', name, extra)


def summary():
    print('FAILED' if FAILS else 'ALL OK', len(FAILS))


def wait(c, t=180, step=3):
    e = time.time() + t
    while time.time() < e:
        try:
            if c():
                return True
        except OSError:
            pass
        time.sleep(step)
    return False


def protected():
    return json.load(open(CFG, encoding='utf-8')).get('protected')


def recycle(p):
    """Delete like Explorer does: to the Recycle Bin, without asking."""
    class S(ctypes.Structure):
        _fields_ = [('hwnd', ctypes.c_void_p), ('wFunc', ctypes.c_uint), ('pFrom', ctypes.c_wchar_p), ('pTo', ctypes.c_wchar_p),
                    ('fFlags', ctypes.c_ushort), ('aborted', ctypes.c_int), ('map', ctypes.c_void_p), ('title', ctypes.c_wchar_p)]
    s = S(None, 3, p + '\0', None, 0x40 | 0x10 | 0x4 | 0x400, 0, None, None)
    return ctypes.windll.shell32.SHFileOperationW(ctypes.byref(s))


class Page:
    """Minimal Chrome DevTools client (no extra packages): evaluates JavaScript in an app window."""
    def __init__(self, url):
        h, p = url.split('/', 3)[2], '/' + url.split('/', 3)[3]
        host, port = h.split(':')
        self.s = socket.create_connection((host, int(port)), 20)
        self.s.sendall(f'GET {p} HTTP/1.1\r\nHost: {h}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {base64.b64encode(os.urandom(16)).decode()}\r\nSec-WebSocket-Version: 13\r\n\r\n'.encode())
        b = b''
        while b'\r\n\r\n' not in b:
            b += self.s.recv(1)
        self.n = 0

    def rd(self, n):
        b = b''
        while len(b) < n:
            b += self.s.recv(n - len(b))
        return b

    def ev(self, js):
        self.n += 1
        d = json.dumps({'id': self.n, 'method': 'Runtime.evaluate', 'params': {'expression': f'(async()=>{{try{{return JSON.stringify(await (async()=>{{{js}}})())}}catch(e){{return JSON.stringify({{error:String(e)}})}}}})()', 'awaitPromise': True, 'returnByValue': True}}).encode()
        m = os.urandom(4)
        ln = bytes([0x80 | len(d)]) if len(d) < 126 else bytes([0x80 | 126]) + struct.pack('>H', len(d))
        self.s.sendall(b'\x81' + ln + m + bytes(c ^ m[i % 4] for i, c in enumerate(d)))
        self.s.settimeout(90)
        while True:
            h = self.rd(2)
            ln = h[1] & 127
            if ln == 126:
                ln = struct.unpack('>H', self.rd(2))[0]
            elif ln == 127:
                ln = struct.unpack('>Q', self.rd(8))[0]
            r = json.loads(self.rd(ln) or b'{}')
            if r.get('id') == self.n:
                v = r['result']['result'].get('value')
                return json.loads(v) if v else None


def pages():
    try:
        return json.loads(urllib.request.urlopen(f'http://127.0.0.1:{PORT}/json', timeout=5).read())
    except Exception:  # noqa: BLE001
        return []


def page(part):
    for p in pages():
        if part in p.get('url', ''):
            return Page(p['webSocketDebuggerUrl'])
