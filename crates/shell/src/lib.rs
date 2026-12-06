//! "OpenDrime" entry of the Windows 11 context menu (the compact one), with the sub-commands
//! "Copy Drime link", "Open on drime.cloud" and "Version history".
//!
//! Windows 11 only shows packaged IExplorerCommand handlers there, so this DLL is registered through
//! a sparse MSIX package (see `packaging/`), which Explorer loads in a dllhost surrogate. The
//! commands only appear for single items inside the OpenDrime Drive folder and just start
//! `OpenDrime.exe --share|--web|--versions <path>`; the running app does the work.
//!
//! The app writes what the extension needs to `OpenDrimeShell.cfg` next to the DLL.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::core::{implement, Interface, Result, GUID, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOTIMPL, E_POINTER, S_FALSE, S_OK};
use windows::Win32::System::Com::{IBindCtx, IClassFactory, IClassFactory_Impl};
use windows::Win32::UI::Shell::{
    IEnumExplorerCommand, IEnumExplorerCommand_Impl, IExplorerCommand, IExplorerCommand_Impl, IShellItemArray, SHStrDupW,
    ECF_DEFAULT, ECF_HASSUBCOMMANDS, ECS_ENABLED, ECS_HIDDEN, SIGDN_FILESYSPATH,
};

/// CLSID of the root command; must match `packaging/AppxManifest.xml`.
pub const CLSID_OPENDRIME_MENU: GUID = GUID::from_u128(0x6f1c2a3d_8b47_4e59_9a0b_3c7d5e2f1a84);

static OBJECTS: AtomicUsize = AtomicUsize::new(0);

struct Settings {
    exe: String,
    drive: String,
    labels: [String; 3],
}

/// Diagnostics for debug builds only (%TEMP%\opendrime-shell.log).
fn debug(msg: &str) {
    if !cfg!(debug_assertions) {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("opendrime-shell.log")) {
        let _ = writeln!(f, "{msg}");
    }
}

/// Directory of this DLL (the OpenDrime install folder).
fn own_dir() -> Option<std::path::PathBuf> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };
    let mut h = HMODULE::default();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(own_dir as *const u16),
            &mut h,
        )
        .ok()?;
        let mut buf = [0u16; 1024];
        let n = GetModuleFileNameW(h, &mut buf) as usize;
        let p = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n]));
        p.parent().map(|d| d.to_path_buf())
    }
}

/// Settings written by the app to `OpenDrimeShell.cfg` next to the DLL (the registry is not usable
/// here: Explorer runs packaged extensions with a virtualized view of HKCU).
/// Lines: exe path, Drive folder, labels "link|web|versions".
fn settings() -> Option<Settings> {
    let text = std::fs::read_to_string(own_dir()?.join("OpenDrimeShell.cfg")).ok()?;
    let mut lines = text.lines().map(str::trim);
    let exe = lines.next().filter(|s| !s.is_empty())?.to_string();
    let drive = lines.next().filter(|s| !s.is_empty())?.to_string();
    let raw = lines.next().unwrap_or("");    let mut it = raw.split('|').map(str::to_string);
    let mut next = |d: &str| it.next().filter(|s| !s.is_empty()).unwrap_or_else(|| d.to_string());
    let labels = [next("Copy Drime link"), next("Open on drime.cloud"), next("Version history")];
    Some(Settings { exe, drive: drive.trim_end_matches('\\').to_string(), labels })
}

/// The selected path, when exactly one item is selected.
fn single_path(items: Option<&IShellItemArray>) -> Option<String> {
    let items = items?;
    unsafe {
        let n = items.GetCount().map_err(|e| debug(&format!("count: {e}"))).ok()?;
        if n != 1 {
            debug(&format!("count {n}"));
            return None;
        }
        // GetItemAt can fail on a marshalled array (out-of-process extension): enumerate instead
        let item = match items.GetItemAt(0) {
            Ok(i) => i,
            Err(e) => {
                debug(&format!("item: {e}"));
                let en = items.EnumItems().map_err(|e| debug(&format!("enum: {e}"))).ok()?;
                let mut one = [None];
                let mut got = 0u32;
                let _ = en.Next(&mut one, Some(&mut got));
                one[0].take()?
            }
        };
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).map_err(|e| debug(&format!("name: {e}"))).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

fn inside_drive(path: &str, drive: &str) -> bool {
    let (p, d) = (path.to_lowercase(), drive.to_lowercase());
    p.len() > d.len() + 1 && p.starts_with(&d) && p.as_bytes()[d.len()] == b'\\'
}

fn dup(s: &str) -> Result<PWSTR> {
    let w: Vec<u16> = s.encode_utf16().chain(Some(0)).collect();
    unsafe { SHStrDupW(PCWSTR(w.as_ptr())) }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Root,
    Link,
    Web,
    Versions,
}

impl Kind {
    fn arg(self) -> &'static str {
        match self {
            Kind::Link => "--share",
            Kind::Web => "--web",
            Kind::Versions => "--versions",
            Kind::Root => "",
        }
    }
}

#[implement(IExplorerCommand)]
struct Command {
    kind: Kind,
}

impl Command {
    fn new(kind: Kind) -> Self {
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        Command { kind }
    }
}

impl Drop for Command {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

impl IExplorerCommand_Impl for Command_Impl {
    fn GetTitle(&self, _items: Option<&IShellItemArray>) -> Result<PWSTR> {
        let s = settings();
        let label = |i: usize| s.as_ref().map(|s| s.labels[i].clone()).unwrap_or_default();
        dup(&match self.kind {
            Kind::Root => "OpenDrime".to_string(),
            Kind::Link => label(0),
            Kind::Web => label(1),
            Kind::Versions => label(2),
        })
    }

    fn GetIcon(&self, _items: Option<&IShellItemArray>) -> Result<PWSTR> {
        match settings() {
            Some(s) if self.kind == Kind::Root => dup(&format!("{},0", s.exe)),
            _ => Err(E_NOTIMPL.into()),
        }
    }

    fn GetToolTip(&self, _items: Option<&IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(match self.kind {
            Kind::Root => CLSID_OPENDRIME_MENU,
            Kind::Link => GUID::from_u128(0x6f1c2a3d_8b47_4e59_9a0b_3c7d5e2f1a85),
            Kind::Web => GUID::from_u128(0x6f1c2a3d_8b47_4e59_9a0b_3c7d5e2f1a86),
            Kind::Versions => GUID::from_u128(0x6f1c2a3d_8b47_4e59_9a0b_3c7d5e2f1a87),
        })
    }

    fn GetState(&self, items: Option<&IShellItemArray>, _slow: BOOL) -> Result<u32> {
        let show = (|| {
            let s = settings()?;
            let path = single_path(items);
            debug(&format!("state: path={path:?} drive={:?}", s.drive));
            let path = path?;
            if !inside_drive(&path, &s.drive) {
                return None;
            }
            // versions exist for files only
            if self.kind == Kind::Versions && std::path::Path::new(&path).is_dir() {
                return None;
            }
            Some(())
        })()
        .is_some();
        Ok(if show { ECS_ENABLED.0 as u32 } else { ECS_HIDDEN.0 as u32 })
    }

    fn Invoke(&self, items: Option<&IShellItemArray>, _bind: Option<&IBindCtx>) -> Result<()> {
        if self.kind == Kind::Root {
            return Ok(());
        }
        let s = settings().ok_or(windows::core::Error::from(E_FAIL))?;
        let path = single_path(items).ok_or(windows::core::Error::from(E_FAIL))?;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        std::process::Command::new(&s.exe)
            .arg(self.kind.arg())
            .arg(&path)
            .creation_flags(DETACHED_PROCESS)
            .spawn()
            .map(|_| ())
            .map_err(|_| E_FAIL.into())
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(if self.kind == Kind::Root { ECF_HASSUBCOMMANDS.0 as u32 } else { ECF_DEFAULT.0 as u32 })
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        if self.kind != Kind::Root {
            return Err(E_NOTIMPL.into());
        }
        Ok(SubCommands::new(0).into())
    }
}

#[implement(IEnumExplorerCommand)]
struct SubCommands {
    pos: std::cell::Cell<usize>,
}

impl SubCommands {
    fn new(pos: usize) -> Self {
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        SubCommands { pos: std::cell::Cell::new(pos) }
    }
}

impl Drop for SubCommands {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

const SUBS: [Kind; 3] = [Kind::Link, Kind::Web, Kind::Versions];

impl IEnumExplorerCommand_Impl for SubCommands_Impl {
    fn Next(&self, celt: u32, out: *mut Option<IExplorerCommand>, fetched: *mut u32) -> HRESULT {
        if out.is_null() {
            return E_POINTER;
        }
        let mut n = 0u32;
        while n < celt && self.pos.get() < SUBS.len() {
            let cmd: IExplorerCommand = Command::new(SUBS[self.pos.get()]).into();
            unsafe { out.add(n as usize).write(Some(cmd)) };
            self.pos.set(self.pos.get() + 1);
            n += 1;
        }
        if !fetched.is_null() {
            unsafe { *fetched = n };
        }
        if n == celt {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn Skip(&self, celt: u32) -> Result<()> {
        self.pos.set((self.pos.get() + celt as usize).min(SUBS.len()));
        Ok(())
    }

    fn Reset(&self) -> Result<()> {
        self.pos.set(0);
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumExplorerCommand> {
        Ok(SubCommands::new(self.pos.get()).into())
    }
}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Option<&windows::core::IUnknown>, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *out = std::ptr::null_mut() };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let cmd: IExplorerCommand = Command::new(Kind::Root).into();
        unsafe { cmd.query(iid, out).ok() }
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            OBJECTS.fetch_add(1, Ordering::SeqCst);
        } else {
            OBJECTS.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(clsid: *const GUID, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if clsid.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    *out = std::ptr::null_mut();
    if *clsid != CLSID_OPENDRIME_MENU {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let f: IClassFactory = Factory.into();
    f.query(iid, out)
}

#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if OBJECTS.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(test)]
mod tests {
    use super::inside_drive;

    #[test]
    fn drive_paths() {
        let d = r"C:\Users\x\DrimeOD\Drive";
        assert!(inside_drive(r"C:\Users\x\DrimeOD\Drive\a.txt", d));
        assert!(inside_drive(r"c:\users\x\drimeod\drive\sub\b", d));
        assert!(!inside_drive(r"C:\Users\x\DrimeOD\Drive", d));
        assert!(!inside_drive(r"C:\Users\x\DrimeOD\Drive2\a", d));
        assert!(!inside_drive(r"C:\Users\x\DrimeOD\Vault\a", d));
    }
}
