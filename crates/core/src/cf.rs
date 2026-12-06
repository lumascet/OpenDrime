//! Thin safe-ish wrappers over the Windows Cloud Files API (cldapi.dll).

use anyhow::{anyhow, Context, Result};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HANDLE, NTSTATUS};
use windows::Win32::Storage::CloudFilters::*;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
};

/// shown in Explorer's navigation pane
pub const DISPLAY_NAME: &str = "OpenDrime";

pub const PROVIDER_ID: GUID = GUID::from_u128(0x6b3c1f0e_5d2a_4c8e_9a41_d71e0b0d0d01);

pub const ATTR_OFFLINE: u32 = 0x1000;
pub const ATTR_PINNED: u32 = 0x0008_0000;
pub const ATTR_UNPINNED: u32 = 0x0010_0000;
pub const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

pub const STATUS_SUCCESS: NTSTATUS = NTSTATUS(0);
pub const STATUS_UNSUCCESSFUL: NTSTATUS = NTSTATUS(0xC000_0001u32 as i32);
pub const STATUS_CLOUD_FILE_UNSUCCESSFUL: NTSTATUS = NTSTATUS(0xC000_CF06u32 as i32);
pub const STATUS_ACCESS_DENIED: NTSTATUS = NTSTATUS(0xC000_0022u32 as i32);

/// FILETIME ticks (100 ns since 1601) from an ISO-8601 UTC string like "2026-11-04T18:02:43.000000Z".
pub fn filetime(iso: Option<&str>) -> i64 {
    fn p(s: &str, a: usize, b: usize) -> Option<i64> {
        s.get(a..b)?.parse().ok()
    }
    let Some(s) = iso else { return 0 };
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) =
        (p(s, 0, 4), p(s, 5, 7), p(s, 8, 10), p(s, 11, 13), p(s, 14, 16), p(s, 17, 19))
    else {
        return 0;
    };
    // days from civil (Howard Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let unix = days * 86400 + h * 3600 + mi * 60 + se;
    (unix + 11_644_473_600) * 10_000_000
}

pub fn basic_info(is_dir: bool, ft: i64) -> FILE_BASIC_INFO {
    FILE_BASIC_INFO {
        CreationTime: ft,
        LastAccessTime: ft,
        LastWriteTime: ft,
        ChangeTime: ft,
        FileAttributes: if is_dir { FILE_ATTRIBUTE_DIRECTORY.0 } else { FILE_ATTRIBUTE_NORMAL.0 },
    }
}

/// Opt this process out of Windows power throttling ("efficiency mode"). A tray app without a
/// visible window is treated as background work and throttled; that cut hydration from ~530 to
/// ~230 Mbit/s (TLS decryption for many parallel downloads is CPU work).
pub fn disable_power_throttling() {
    use windows::Win32::System::Threading::*;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0, // 0 = throttling OFF for the controlled features
    };
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

pub fn register(root: &Path) -> Result<()> {
    let name = HSTRING::from("OpenDrime");
    let ver = HSTRING::from(env!("CARGO_PKG_VERSION"));
    let ident = b"drime-od";
    let reg = CF_SYNC_REGISTRATION {
        StructSize: std::mem::size_of::<CF_SYNC_REGISTRATION>() as u32,
        ProviderName: PCWSTR(name.as_ptr()),
        ProviderVersion: PCWSTR(ver.as_ptr()),
        SyncRootIdentity: ident.as_ptr() as _,
        SyncRootIdentityLength: ident.len() as u32,
        FileIdentity: std::ptr::null(),
        FileIdentityLength: 0,
        ProviderId: PROVIDER_ID,
    };
    let pol = CF_SYNC_POLICIES {
        StructSize: std::mem::size_of::<CF_SYNC_POLICIES>() as u32,
        Hydration: CF_HYDRATION_POLICY {
            Primary: CF_HYDRATION_POLICY_PROGRESSIVE,
            Modifier: CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED,
        },
        Population: CF_POPULATION_POLICY {
            Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
            Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
        },
        InSync: CF_INSYNC_POLICY_TRACK_ALL,
        HardLink: CF_HARDLINK_POLICY_NONE,
        PlaceholderManagement: CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT,
    };
    let w = HSTRING::from(root.as_os_str());
    unsafe { CfRegisterSyncRoot(&w, &reg, &pol, CF_REGISTER_FLAG_UPDATE | CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT | CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT) }
        .with_context(|| format!("CfRegisterSyncRoot({})", root.display()))
}

pub fn unregister(root: &Path) -> Result<()> {
    // shell-registered roots are removed through the StorageProvider API, plain ones through cfapi
    // (the shell lookup needs a clean Windows path: "C:\a/b" would silently miss it)
    let root = PathBuf::from(root.to_string_lossy().replace('/', "\\"));
    let root = root.as_path();
    let r = root.to_path_buf();
    if let Ok(Some(id)) = on_mta(move || shell_root_id(&r)) {
        on_mta(move || {
            windows::Storage::Provider::StorageProviderSyncRootManager::Unregister(&HSTRING::from(id.as_str())).map_err(|e| anyhow!("{e}"))
        })?;
        remove_stale_namespace(root);
        refresh_shell();
        return Ok(());
    }
    let w = HSTRING::from(root.as_os_str());
    let r = unsafe { CfUnregisterSyncRoot(&w) }.context("CfUnregisterSyncRoot");
    refresh_shell();
    r
}

/// Windows also writes the navigation-pane entry of a sync root into the 32-bit registry view and
/// does not always remove it on unregister; such a leftover shows up as a dead entry in Explorer
/// ("OpenDrime - Family"). Delete every per-user namespace CLSID (both views) pointing at `root`.
pub fn remove_stale_namespace(root: &Path) {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    let want = root.to_string_lossy().trim_end_matches('\\').to_lowercase();
    let hk = winreg::RegKey::predef(HKEY_CURRENT_USER);
    for view in [r"Software\Classes\CLSID", r"Software\Classes\WOW6432Node\CLSID"] {
        let Ok(base) = hk.open_subkey_with_flags(view, KEY_READ) else { continue };
        let ids: Vec<String> = base.enum_keys().flatten().collect();
        for id in ids {
            let target: Option<String> = base
                .open_subkey(format!(r"{id}\Instance\InitPropertyBag"))
                .ok()
                .and_then(|k| k.get_value("TargetFolderPath").ok());
            if target.map(|t| t.trim_end_matches('\\').to_lowercase()).as_deref() == Some(want.as_str()) {
                let _ = hk.delete_subkey_all(format!(r"{view}\{id}"));
                for ns in [
                    r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace",
                    r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace",
                ] {
                    let _ = hk.delete_subkey_all(format!(r"{ns}\{id}"));
                }
            }
        }
    }
}

/// Tell Explorer that namespace entries changed, so a removed sync root also disappears from an
/// open navigation pane (else it lingers and opening it shows an error).
pub fn refresh_shell() {
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

/// Run WinRT calls on a fresh multithreaded-apartment thread (safe from any caller, also STA UI threads).
fn on_mta<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    std::thread::spawn(move || {
        unsafe {
            let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
        }
        f()
    })
    .join()
    .map_err(|_| anyhow!("WinRT thread panicked"))?
}

fn shell_root_id(root: &Path) -> Result<Option<String>> {
    use windows::Storage::Provider::StorageProviderSyncRootManager;
    use windows::Storage::StorageFolder;
    let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(root.as_os_str()))?.get()?;
    let folder: windows::Storage::IStorageFolder = windows::core::Interface::cast(&folder)?;
    match StorageProviderSyncRootManager::GetSyncRootInformationForFolder(&folder) {
        Ok(info) => Ok(Some(info.Id()?.to_string())),
        Err(_) => Ok(None),
    }
}

fn current_user_sid() -> Result<String> {
    let out = std::process::Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).output()?;
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    s.rsplit(',')
        .next()
        .map(|x| x.trim().trim_matches('"').to_string())
        .filter(|x| x.starts_with("S-1-"))
        .ok_or_else(|| anyhow!("could not read the user SID"))
}

/// Register the sync root with the Windows shell as a cloud storage provider (like OneDrive):
/// navigation-pane entry, status column, and Explorer's own "Always keep on this device" /
/// "Free up space" commands.
pub fn register_shell(root: &Path, account: &str) -> Result<()> {
    register_shell_named(root, account, DISPLAY_NAME)
}

/// Same, with its own name in Explorer (team workspaces: "OpenDrime - Family").
pub fn register_shell_named(root: &Path, account: &str, display: &str) -> Result<()> {
    let display = display.to_string();
    use windows::Security::Cryptography::{BinaryStringEncoding, CryptographicBuffer};
    use windows::Storage::Provider::*;
    use windows::Storage::StorageFolder;
    let id = format!("DrimeOD!{}!{}", current_user_sid()?, account);
    let root = root.to_path_buf();
    let exe = std::env::current_exe()?;
    on_mta(move || {
        if let Ok(Some(existing)) = shell_root_id(&root) {
            if existing == id {
                // same registration: only refresh it in place when something visible changed (label,
                // icon) or it predates the "personal" protection mode
                let cur = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(root.as_os_str()))?.get()
                    .and_then(|f| windows::core::Interface::cast::<windows::Storage::IStorageFolder>(&f))
                    .and_then(|f| StorageProviderSyncRootManager::GetSyncRootInformationForFolder(&f));
                let label = cur.as_ref().ok().and_then(|i| i.DisplayNameResource().ok()).map(|h| h.to_string()).unwrap_or_default();
                let icon = cur.as_ref().ok().and_then(|i| i.IconResource().ok()).map(|h| h.to_string()).unwrap_or_default();
                let personal = cur.as_ref().ok().and_then(|i| i.ProtectionMode().ok()) == Some(StorageProviderProtectionMode::Personal);
                if label == display && personal && icon == format!("{},0", exe.display()) {
                    return Ok(());
                }
            } else {
                StorageProviderSyncRootManager::Unregister(&HSTRING::from(existing.as_str()))?;
            }
        } else {
            // an older plain cfapi registration of this folder
            let w = HSTRING::from(root.as_os_str());
            let _ = unsafe { CfUnregisterSyncRoot(&w) };
        }
        let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(root.as_os_str()))?.get()?;
        let info = StorageProviderSyncRootInfo::new()?;
        info.SetId(&HSTRING::from(id.as_str()))?;
        let folder: windows::Storage::IStorageFolder = windows::core::Interface::cast(&folder)?;
        info.SetPath(&folder)?;
        info.SetDisplayNameResource(&HSTRING::from(display.as_str()))?;
        info.SetIconResource(&HSTRING::from(format!("{},0", exe.display())))?;
        info.SetHydrationPolicy(StorageProviderHydrationPolicy::Progressive)?;
        info.SetHydrationPolicyModifier(StorageProviderHydrationPolicyModifier::AutoDehydrationAllowed)?;
        info.SetPopulationPolicy(StorageProviderPopulationPolicy::AlwaysFull)?;
        info.SetInSyncPolicy(StorageProviderInSyncPolicy::Default)?;
        info.SetHardlinkPolicy(StorageProviderHardlinkPolicy::None)?;
        info.SetVersion(&HSTRING::from(env!("CARGO_PKG_VERSION")))?;
        info.SetShowSiblingsAsGroup(false)?;
        let _ = info.SetAllowPinning(true);
        // like OneDrive: a personal sync root (Windows treats its placeholders as the user's own files)
        let _ = info.SetProtectionMode(StorageProviderProtectionMode::Personal);
        info.SetContext(&CryptographicBuffer::ConvertStringToBinary(&HSTRING::from(id.as_str()), BinaryStringEncoding::Utf8)?)?;
        StorageProviderSyncRootManager::Register(&info).map_err(|e| anyhow!("StorageProviderSyncRootManager.Register: {e}"))
    })
}

pub struct Connection(pub CF_CONNECTION_KEY);

pub type Callback = unsafe extern "system" fn(*const CF_CALLBACK_INFO, *const CF_CALLBACK_PARAMETERS);

/// `block_self`: our own process reading a placeholder must not hydrate it (walking the tree etc.).
pub fn connect(root: &Path, table: &[(CF_CALLBACK_TYPE, Callback)], block_self: bool) -> Result<Connection> {
    let mut regs: Vec<CF_CALLBACK_REGISTRATION> =
        table.iter().map(|(t, f)| CF_CALLBACK_REGISTRATION { Type: *t, Callback: Some(*f) }).collect();
    regs.push(CF_CALLBACK_REGISTRATION { Type: CF_CALLBACK_TYPE_NONE, Callback: None });
    // the table must outlive the connection
    let regs: &'static [CF_CALLBACK_REGISTRATION] = Box::leak(regs.into_boxed_slice());
    let w = HSTRING::from(root.as_os_str());
    let key = unsafe {
        CfConnectSyncRoot(&w, regs.as_ptr(), None, CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO | CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH | if block_self { CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION } else { CF_CONNECT_FLAG_NONE })
    }
    .context("CfConnectSyncRoot")?;
    Ok(Connection(key))
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe {
            let _ = CfDisconnectSyncRoot(self.0);
        }
    }
}

pub struct NewPlaceholder {
    pub name: String,
    pub identity: Vec<u8>,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

/// Create placeholders inside `dir`. Returns per-item results.
pub fn create_placeholders(dir: &Path, items: &[NewPlaceholder]) -> Vec<Result<()>> {
    if items.is_empty() {
        return vec![];
    }
    let names: Vec<HSTRING> = items.iter().map(|i| HSTRING::from(i.name.as_str())).collect();
    let mut infos: Vec<CF_PLACEHOLDER_CREATE_INFO> = items
        .iter()
        .zip(&names)
        .map(|(i, n)| CF_PLACEHOLDER_CREATE_INFO {
            RelativeFileName: PCWSTR(n.as_ptr()),
            FsMetadata: CF_FS_METADATA { BasicInfo: basic_info(i.is_dir, i.mtime), FileSize: if i.is_dir { 0 } else { i.size as i64 } },
            FileIdentity: i.identity.as_ptr() as _,
            FileIdentityLength: i.identity.len() as u32,
            Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
                | if i.is_dir { CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION } else { CF_PLACEHOLDER_CREATE_FLAG_NONE },
            Result: Default::default(),
            CreateUsn: 0,
        })
        .collect();
    let w = HSTRING::from(dir.as_os_str());
    let r = unsafe { CfCreatePlaceholders(&w, &mut infos, CF_CREATE_FLAG_NONE, None) };
    // the call stops at the first failure: the items after it keep their initial "ok" result
    // although nothing was created for them, so after a failed call only what exists counts
    infos
        .iter()
        .zip(items)
        .map(|(i, it)| {
            if i.Result.is_err() {
                Err(anyhow!("{}", windows::core::Error::from(i.Result)))
            } else if r.is_err() && std::fs::symlink_metadata(dir.join(&it.name)).is_err() {
                Err(anyhow!("not created ({})", r.as_ref().err().map(|e| e.to_string()).unwrap_or_default()))
            } else {
                Ok(())
            }
        })
        .collect()
}

fn open(path: &Path, write: bool) -> Result<std::fs::File> {
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_WRITE_DATA: u32 = 0x2;
    const READ_CONTROL: u32 = 0x20000;
    let access = if write { FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | FILE_WRITE_DATA | READ_CONTROL } else { FILE_READ_ATTRIBUTES };
    let try_open = || std::fs::OpenOptions::new().access_mode(access).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(path);
    match try_open() {
        // a read-only file can't be opened for writing; the handle keeps its access after the
        // attribute is put back, so clear it just for the open
        Err(e) if write && e.raw_os_error() == Some(5) => {
            let Ok(meta) = std::fs::metadata(path) else { return Err(e).with_context(|| format!("open {}", path.display())) };
            let mut perm = meta.permissions();
            if !perm.readonly() {
                return Err(e).with_context(|| format!("open {}", path.display()));
            }
            perm.set_readonly(false);
            std::fs::set_permissions(path, perm.clone())?;
            let r = try_open();
            perm.set_readonly(true);
            let _ = std::fs::set_permissions(path, perm);
            r.with_context(|| format!("open {} (read-only)", path.display()))
        }
        r => r.with_context(|| format!("open {}", path.display())),
    }
}

fn handle(f: &std::fs::File) -> HANDLE {
    HANDLE(f.as_raw_handle() as _)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct PlaceholderInfo {
    pub identity: Vec<u8>,
    pub in_sync: bool,
    pub pinned: bool,
}

/// `Ok(None)` if the path exists but is not a placeholder.
pub fn placeholder_info(path: &Path) -> Result<Option<PlaceholderInfo>> {
    let f = open(path, false)?;
    let mut buf = vec![0u8; 1024];
    let r = unsafe {
        CfGetPlaceholderInfo(handle(&f), CF_PLACEHOLDER_INFO_BASIC, buf.as_mut_ptr() as _, buf.len() as u32, None)
    };
    match r {
        Ok(()) => {}
        Err(e) if e.code().0 as u32 == 0x8007_0178 /* ERROR_NOT_A_CLOUD_FILE (376) */ => return Ok(None),
        Err(e) => return Err(anyhow!("CfGetPlaceholderInfo({}): {e}", path.display())),
    }
    let info = unsafe { &*(buf.as_ptr() as *const CF_PLACEHOLDER_BASIC_INFO) };
    let off = std::mem::offset_of!(CF_PLACEHOLDER_BASIC_INFO, FileIdentity);
    let len = info.FileIdentityLength as usize;
    let identity = buf[off..off + len.min(buf.len() - off)].to_vec();
    Ok(Some(PlaceholderInfo {
        identity,
        in_sync: info.InSyncState == CF_IN_SYNC_STATE_IN_SYNC,
        pinned: info.PinState == CF_PIN_STATE_PINNED,
    }))
}

pub fn attributes(path: &Path) -> Result<u32> {
    Ok(std::fs::symlink_metadata(path)?.file_attributes())
}

pub fn is_dehydrated(path: &Path) -> bool {
    attributes(path).map(|a| a & (ATTR_RECALL_ON_DATA_ACCESS | ATTR_OFFLINE) != 0).unwrap_or(false)
}

pub fn convert_to_placeholder(path: &Path, identity: &[u8]) -> Result<()> {
    let f = open(path, true)?;
    unsafe {
        CfConvertToPlaceholder(handle(&f), Some(identity.as_ptr() as _), identity.len() as u32, CF_CONVERT_FLAG_MARK_IN_SYNC, None, None)
    }
    .with_context(|| format!("CfConvertToPlaceholder({})", path.display()))
}

/// Convert to a placeholder but leave it NOT in sync (its local content still has to be uploaded).
pub fn convert_to_placeholder_dirty(path: &Path, identity: &[u8]) -> Result<()> {
    let f = open(path, true)?;
    unsafe { CfConvertToPlaceholder(handle(&f), Some(identity.as_ptr() as _), identity.len() as u32, CF_CONVERT_FLAG_NONE, None, None) }
        .with_context(|| format!("CfConvertToPlaceholder({})", path.display()))
}

/// Turn a placeholder back into a normal file/folder (its content stays as it is locally).
pub fn revert_placeholder(path: &Path) -> Result<()> {
    let f = open(path, true)?;
    unsafe { CfRevertPlaceholder(handle(&f), CF_REVERT_FLAG_NONE, None) }.with_context(|| format!("CfRevertPlaceholder({})", path.display()))
}

pub fn set_in_sync(path: &Path) -> Result<()> {
    let f = open(path, true)?;
    unsafe { CfSetInSyncState(handle(&f), CF_IN_SYNC_STATE_IN_SYNC, CF_SET_IN_SYNC_FLAG_NONE, None) }
        .with_context(|| format!("CfSetInSyncState({})", path.display()))
}

/// Maintenance: one named Cloud Files state change on `path` (see `--folder-state`).
pub fn folder_state_op(path: &Path, mode: &str) -> Result<()> {
    let f = open(path, true)?;
    let h = handle(&f);
    unsafe {
        match mode {
            "insync" => CfSetInSyncState(h, CF_IN_SYNC_STATE_IN_SYNC, CF_SET_IN_SYNC_FLAG_NONE, None)?,
            "notinsync" => CfSetInSyncState(h, CF_IN_SYNC_STATE_NOT_IN_SYNC, CF_SET_IN_SYNC_FLAG_NONE, None)?,
            "complete" => CfUpdatePlaceholder(h, None, None, 0, None, CF_UPDATE_FLAG_MARK_IN_SYNC | CF_UPDATE_FLAG_DISABLE_ON_DEMAND_POPULATION, None, None)?,
            "ondemand" => CfUpdatePlaceholder(h, None, None, 0, None, CF_UPDATE_FLAG_MARK_IN_SYNC | CF_UPDATE_FLAG_ENABLE_ON_DEMAND_POPULATION, None, None)?,
            "mark" => CfUpdatePlaceholder(h, None, None, 0, None, CF_UPDATE_FLAG_MARK_IN_SYNC, None, None)?,
            "pin" => CfSetPinState(h, CF_PIN_STATE_PINNED, CF_SET_PIN_FLAG_NONE, None)?,
            "unspecified" => CfSetPinState(h, CF_PIN_STATE_UNSPECIFIED, CF_SET_PIN_FLAG_NONE, None)?,
            "reconvert" => {
                // rebuild the placeholder record: plain folder again, then the same identity, in sync
                let identity = placeholder_info(path)?.ok_or_else(|| anyhow!("not a placeholder"))?.identity;
                drop(f);
                revert_placeholder(path)?;
                convert_to_placeholder(path, &identity)?;
                return Ok(());
            }
            other => anyhow::bail!("unknown mode {other}"),
        }
    }
    Ok(())
}

/// Mark an item "contents not indexed". Windows Search extracts file contents in a helper
/// process that sees fully downloaded placeholders as plain local files and records them so;
/// Explorer then shows the folders above as "sync pending". Without content extraction the
/// indexer records them as the cloud files they are. Folders pass it on to new items.
pub fn set_not_content_indexed(path: &Path) -> Result<()> {
    use windows::Win32::Storage::FileSystem::{GetFileAttributesW, SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES};
    const NCI: u32 = 0x2000;
    const SETTABLE: u32 = 0x1 | 0x2 | 0x4 | 0x20 | 0x100 | 0x1000 | 0x2000 | 0x80000 | 0x100000;
    let w = HSTRING::from(path.as_os_str());
    let a = unsafe { GetFileAttributesW(&w) };
    if a == u32::MAX {
        anyhow::bail!("GetFileAttributes({})", path.display());
    }
    if a & NCI == 0 {
        unsafe { SetFileAttributesW(&w, FILE_FLAGS_AND_ATTRIBUTES((a & SETTABLE) | NCI))? };
    }
    Ok(())
}

/// Ask Windows Search to index everything under `dir` again (only the index is refreshed).
pub fn reindex_search(dir: &Path) -> Result<()> {
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED};
    use windows::Win32::System::Search::{CSearchManager, ISearchManager};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let m: ISearchManager = CoCreateInstance(&CSearchManager, None, CLSCTX_LOCAL_SERVER)?;
        let cat = m.GetCatalog(&HSTRING::from("SystemIndex"))?;
        let url = format!("file:{}/*", dir.to_string_lossy().replace('\\', "/").trim_end_matches('/'));
        cat.ReindexMatchingURLs(&HSTRING::from(url.as_str()))?;
    }
    Ok(())
}

/// Update metadata + identity of a placeholder that is in sync; optionally dehydrate it
/// (remote content changed). Fails (by design) if the local file was modified meanwhile.
pub fn update_placeholder(path: &Path, identity: &[u8], is_dir: bool, size: u64, mtime: i64, dehydrate: bool) -> Result<()> {
    let f = open(path, true)?;
    let meta = CF_FS_METADATA { BasicInfo: basic_info(is_dir, mtime), FileSize: if is_dir { 0 } else { size as i64 } };
    let mut flags = CF_UPDATE_FLAG_MARK_IN_SYNC | CF_UPDATE_FLAG_VERIFY_IN_SYNC;
    if dehydrate && !is_dir {
        flags |= CF_UPDATE_FLAG_DEHYDRATE;
    }
    unsafe { CfUpdatePlaceholder(handle(&f), Some(&meta), Some(identity.as_ptr() as _), identity.len() as u32, None, flags, None, None) }
        .with_context(|| format!("CfUpdatePlaceholder({})", path.display()))
}

/// After uploading a new version: record the uploaded size (Windows only ever re-downloads
/// `[0, recorded size)` when a file is freed and opened again) and mark it in sync. Times and
/// attributes are left as they are (zero = unchanged).
pub fn update_placeholder_meta(path: &Path, identity: &[u8], size: u64) -> Result<()> {
    let f = open(path, true)?;
    let meta = CF_FS_METADATA { BasicInfo: FILE_BASIC_INFO::default(), FileSize: size as i64 };
    unsafe { CfUpdatePlaceholder(handle(&f), Some(&meta), Some(identity.as_ptr() as _), identity.len() as u32, None, CF_UPDATE_FLAG_MARK_IN_SYNC, None, None) }
        .with_context(|| format!("CfUpdatePlaceholder(size, {})", path.display()))
}

/// Set the identity but leave the placeholder NOT in sync (the file changed during the upload).
pub fn set_identity_dirty(path: &Path, identity: &[u8]) -> Result<()> {
    let f = open(path, true)?;
    unsafe { CfUpdatePlaceholder(handle(&f), None, Some(identity.as_ptr() as _), identity.len() as u32, None, CF_UPDATE_FLAG_NONE, None, None) }
        .with_context(|| format!("CfUpdatePlaceholder(identity, {})", path.display()))
}

pub fn set_identity(path: &Path, identity: &[u8]) -> Result<()> {
    let f = open(path, true)?;
    unsafe { CfUpdatePlaceholder(handle(&f), None, Some(identity.as_ptr() as _), identity.len() as u32, None, CF_UPDATE_FLAG_MARK_IN_SYNC, None, None) }
        .with_context(|| format!("CfUpdatePlaceholder(identity, {})", path.display()))
}

pub fn dehydrate(path: &Path) -> Result<()> {
    let f = open(path, true)?;
    unsafe { CfDehydratePlaceholder(handle(&f), 0, -1, CF_DEHYDRATE_FLAG_NONE, None) }
        .with_context(|| format!("CfDehydratePlaceholder({})", path.display()))
}

pub fn hydrate(path: &Path) -> Result<()> {
    let f = open(path, false)?;
    unsafe { CfHydratePlaceholder(handle(&f), 0, -1, CF_HYDRATE_FLAG_NONE, None) }
        .with_context(|| format!("CfHydratePlaceholder({})", path.display()))
}

pub fn set_pin(path: &Path, pinned: Option<bool>, recurse: bool) -> Result<()> {
    let f = open(path, true)?;
    let st = match pinned {
        Some(true) => CF_PIN_STATE_PINNED,
        Some(false) => CF_PIN_STATE_UNPINNED,
        None => CF_PIN_STATE_UNSPECIFIED,
    };
    let fl = if recurse { CF_SET_PIN_FLAG_RECURSE } else { CF_SET_PIN_FLAG_NONE };
    unsafe { CfSetPinState(handle(&f), st, fl, None) }.with_context(|| format!("CfSetPinState({})", path.display()))
}

// ------------------------------------------------------------------ callback plumbing

/// What a callback needs to answer later from another thread.
#[derive(Clone, Copy, Debug)]
pub struct OpKeys {
    pub connection: i64,
    pub transfer: i64,
    pub request: i64,
}

pub struct CallbackData {
    pub keys: OpKeys,
    pub path: PathBuf,
    pub identity: Vec<u8>,
    pub file_size: i64,
    /// the program behind the operation, e.g. "explorer.exe (pid 1234)"; empty if unknown
    pub process: String,
}

/// Copy everything out of a CF_CALLBACK_INFO (only valid during the callback).
pub unsafe fn read_info(info: *const CF_CALLBACK_INFO) -> CallbackData {
    let i = &*info;
    let dos = if i.VolumeDosName.is_null() { String::new() } else { i.VolumeDosName.to_string().unwrap_or_default() };
    let norm = if i.NormalizedPath.is_null() { String::new() } else { i.NormalizedPath.to_string().unwrap_or_default() };
    let identity = if i.FileIdentity.is_null() {
        vec![]
    } else {
        std::slice::from_raw_parts(i.FileIdentity as *const u8, i.FileIdentityLength as usize).to_vec()
    };
    CallbackData {
        keys: OpKeys { connection: i.ConnectionKey.0, transfer: i.TransferKey, request: i.RequestKey },
        path: PathBuf::from(format!("{dos}{norm}")),
        identity,
        file_size: i.FileSize,
        process: if i.ProcessInfo.is_null() {
            String::new()
        } else {
            let p = &*i.ProcessInfo;
            let image = if p.ImagePath.is_null() { String::new() } else { p.ImagePath.to_string().unwrap_or_default() };
            format!("{} (pid {})", image.rsplit('\\').next().unwrap_or(""), p.ProcessId)
        },
    }
}

pub unsafe fn full_path(volume_dos: &Path, normalized: PCWSTR) -> PathBuf {
    let n = normalized.to_string().unwrap_or_default();
    PathBuf::from(format!("{}{}", volume_dos.display(), n))
}

fn op_info(k: &OpKeys, ty: CF_OPERATION_TYPE) -> CF_OPERATION_INFO {
    CF_OPERATION_INFO {
        StructSize: std::mem::size_of::<CF_OPERATION_INFO>() as u32,
        Type: ty,
        ConnectionKey: CF_CONNECTION_KEY(k.connection),
        TransferKey: k.transfer,
        CorrelationVector: std::ptr::null(),
        SyncStatus: std::ptr::null(),
        RequestKey: k.request,
    }
}

/// Hand hydration data to the filter. `offset` must be 4 KiB aligned; `data.len()` too unless it ends at EOF.
pub fn transfer_data(k: &OpKeys, offset: u64, data: &[u8], status: NTSTATUS) -> Result<()> {
    let info = op_info(k, CF_OPERATION_TYPE_TRANSFER_DATA);
    let mut p = CF_OPERATION_PARAMETERS {
        ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            TransferData: CF_OPERATION_PARAMETERS_0_6 {
                Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                CompletionStatus: status,
                Buffer: data.as_ptr() as _,
                Offset: offset as i64,
                Length: data.len() as i64,
            },
        },
    };
    unsafe { CfExecute(&info, &mut p) }.context("CfExecute(TRANSFER_DATA)")
}

pub fn fail_transfer(k: &OpKeys, offset: u64, len: u64) {
    let info = op_info(k, CF_OPERATION_TYPE_TRANSFER_DATA);
    let mut p = CF_OPERATION_PARAMETERS {
        ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            TransferData: CF_OPERATION_PARAMETERS_0_6 {
                Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                CompletionStatus: STATUS_CLOUD_FILE_UNSUCCESSFUL,
                Buffer: std::ptr::null(),
                Offset: offset as i64,
                Length: len as i64,
            },
        },
    };
    let _ = unsafe { CfExecute(&info, &mut p) };
}

pub fn ack_delete(k: &OpKeys, ok: bool) -> Result<()> {
    let info = op_info(k, CF_OPERATION_TYPE_ACK_DELETE);
    let mut p = CF_OPERATION_PARAMETERS {
        ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            AckDelete: CF_OPERATION_PARAMETERS_0_2 {
                Flags: CF_OPERATION_ACK_DELETE_FLAG_NONE,
                CompletionStatus: if ok { STATUS_SUCCESS } else { STATUS_ACCESS_DENIED },
            },
        },
    };
    unsafe { CfExecute(&info, &mut p) }.context("CfExecute(ACK_DELETE)")
}

pub fn ack_rename(k: &OpKeys, ok: bool) -> Result<()> {
    let info = op_info(k, CF_OPERATION_TYPE_ACK_RENAME);
    let mut p = CF_OPERATION_PARAMETERS {
        ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            AckRename: CF_OPERATION_PARAMETERS_0_3 {
                Flags: CF_OPERATION_ACK_RENAME_FLAG_NONE,
                CompletionStatus: if ok { STATUS_SUCCESS } else { STATUS_ACCESS_DENIED },
            },
        },
    };
    unsafe { CfExecute(&info, &mut p) }.context("CfExecute(ACK_RENAME)")
}

pub fn ack_dehydrate(k: &OpKeys, identity: &[u8], ok: bool) -> Result<()> {
    let info = op_info(k, CF_OPERATION_TYPE_ACK_DEHYDRATE);
    let mut p = CF_OPERATION_PARAMETERS {
        ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            AckDehydrate: CF_OPERATION_PARAMETERS_0_1 {
                Flags: CF_OPERATION_ACK_DEHYDRATE_FLAG_NONE,
                CompletionStatus: if ok { STATUS_SUCCESS } else { STATUS_UNSUCCESSFUL },
                FileIdentity: identity.as_ptr() as _,
                FileIdentityLength: identity.len() as u32,
            },
        },
    };
    unsafe { CfExecute(&info, &mut p) }.context("CfExecute(ACK_DEHYDRATE)")
}

#[cfg(test)]
mod tests {
    #[test]
    fn filetime_epoch() {
        // 1970-01-01T00:00:00Z == 116444736000000000
        assert_eq!(super::filetime(Some("1970-01-01T00:00:00.000000Z")), 116_444_736_000_000_000);
        assert_eq!(super::filetime(Some("2026-11-18T20:00:00Z")), (1_795_032_000i64 + 11_644_473_600) * 10_000_000);
        assert_eq!(super::filetime(None), 0);
    }
}
