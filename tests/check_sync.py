import os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import *  # noqa: F401,F403  (paths, helpers)
import os,sys,ctypes,collections
from ctypes import wintypes
sys.stdout.reconfigure(encoding='utf-8',errors='replace')
LP=chr(92)*2+'?'+chr(92)
k=ctypes.WinDLL('kernel32'); cld=ctypes.WinDLL('cldapi')
k.CreateFileW.restype=wintypes.HANDLE; k.CreateFileW.argtypes=[wintypes.LPCWSTR,wintypes.DWORD,wintypes.DWORD,ctypes.c_void_p,wintypes.DWORD,wintypes.DWORD,wintypes.HANDLE]
k.CloseHandle.argtypes=[wintypes.HANDLE]
cld.CfGetPlaceholderInfo.argtypes=[wintypes.HANDLE,ctypes.c_int,ctypes.c_void_p,wintypes.DWORD,ctypes.POINTER(wintypes.DWORD)]; cld.CfGetPlaceholderInfo.restype=ctypes.c_long
c=collections.Counter(); ex=[]
for d,ds,fs in os.walk(LP+str(ROOT)):
    for x in ds+fs:
        p=os.path.join(d,x); h=k.CreateFileW(p,0x80,7,None,3,0x02200000,None); b=ctypes.create_string_buffer(512); r=wintypes.DWORD()
        hr=cld.CfGetPlaceholderInfo(h,0,b,512,ctypes.byref(r)); k.CloseHandle(h)
        s='not a placeholder' if hr not in(0,-2147024662) else 'in sync' if b.raw[4]==1 else 'NOT in sync'
        s+=' folder' if x in ds else ' file'; c[s]+=1
        if not s.startswith('in sync') and len(ex)<12: ex.append((s,p[4:][-120:]))
print(dict(c)); [print('  ',e) for e in ex]
