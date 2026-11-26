"""Keep test runs from writing into the Microsoft Store Python's private registry.

`python` on this PC can be the Store app. Everything it starts runs inside its package, and
registry writes under HKCU\\Software\\Classes then land in a private copy that `reg.exe` can't
see but Explorer may show. That is how a test-registered sync root ("OpenDrime - Family")
lingered in the navigation pane for days.

    import pkgsafe   # registers pkgsafe.cleanup() to run at exit: drops dead OpenDrime entries

(Starting children outside the package doesn't help: they share Python's registry view.)

`python tests/pkgsafe.py` reports the current state; `--clean` removes dead entries.
"""
import ctypes
import os
import subprocess
import sys
import winreg
from ctypes import wintypes

k32 = ctypes.WinDLL("kernel32", use_last_error=True)


def in_package() -> bool:
    """Does this process run inside an app package (Store Python)?"""
    n = wintypes.UINT(0)
    return k32.GetCurrentPackageFullName(ctypes.byref(n), None) != 15700  # APPMODEL_ERROR_NO_PACKAGE


# ---------------------------------------------------------------- private registry clean-up

VIEWS = (r"Software\Classes\CLSID", r"Software\Classes\WOW6432Node\CLSID")
NAMESPACE = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace"
PREFIX = os.path.join(os.environ["USERPROFILE"], "DrimeOD").lower()


def _delete_tree(path):
    try:
        k = winreg.OpenKey(winreg.HKEY_CURRENT_USER, path, 0, winreg.KEY_ALL_ACCESS)
    except OSError:
        return
    while True:
        try:
            sub = winreg.EnumKey(k, 0)
        except OSError:
            break
        _delete_tree(path + "\\" + sub)
    winreg.CloseKey(k)
    winreg.DeleteKey(winreg.HKEY_CURRENT_USER, path)


def dead_entries():
    """(clsid, target) of OpenDrime navigation-pane entries whose folder no longer exists."""
    found = {}
    for view in VIEWS:
        try:
            base = winreg.OpenKey(winreg.HKEY_CURRENT_USER, view)
        except OSError:
            continue
        i = 0
        while True:
            try:
                cid = winreg.EnumKey(base, i)
            except OSError:
                break
            i += 1
            try:
                k = winreg.OpenKey(base, cid + r"\Instance\InitPropertyBag")
                target = winreg.QueryValueEx(k, "TargetFolderPath")[0]
            except OSError:
                continue
            t = os.path.expandvars(target).rstrip("\\")
            if t.lower().startswith(PREFIX) and not os.path.isdir(t):
                found[cid] = t
    return sorted(found.items())


def cleanup(verbose=False):
    """Remove dead OpenDrime entries (as seen by this process) and tell Explorer."""
    dead = dead_entries()
    for cid, target in dead:
        for view in VIEWS:
            _delete_tree(view + "\\" + cid)
        _delete_tree(NAMESPACE + "\\" + cid)
        if verbose:
            print(f"removed {cid} -> {target}")
    if dead:
        ctypes.windll.shell32.SHChangeNotify(0x08000000, 0, None, None)
    return dead


if __name__ != "__main__":
    import atexit
    atexit.register(cleanup)

if __name__ == "__main__":
    print("inside a package (Store Python):", in_package())
    if "--clean" in sys.argv:
        print("removed:", len(cleanup(verbose=True)))
    else:
        for cid, t in dead_entries():
            print("dead:", cid, "->", t)
