//! OpenDrime installs itself: `OpenDrime.exe --install` copies the program to
//! %LOCALAPPDATA%\Programs\OpenDrime, adds a Start menu shortcut (with the app's id, so Windows
//! notifications show as OpenDrime), an entry in "Installed apps" and the autostart entry.
//! `--uninstall` (what "Installed apps" runs) removes all of it; synced files stay.
//!
//! Also: a daily update check against a GitHub repository's latest release (if one is set).

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

pub const APP_ID: &str = "io.github.lumascet.opendrime";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenDrime";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "DrimeOD";

pub fn install_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Programs").join("OpenDrime")
}

fn start_menu_link() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(r"Microsoft\Windows\Start Menu\Programs\OpenDrime.lnk")
}

pub fn is_installed_copy() -> bool {
    std::env::current_exe().map(|e| e.starts_with(install_dir())).unwrap_or(false)
}

/// Autostart entry for `exe` (None removes it).
pub fn set_run(exe: Option<&Path>) -> Result<()> {
    let (k, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY)?;
    match exe {
        Some(e) => k.set_value(RUN_VALUE, &format!("\"{}\" --hidden", e.display()))?,
        None => {
            let _ = k.delete_value(RUN_VALUE);
        }
    }
    Ok(())
}

/// Start menu shortcut with System.AppUserModel.ID = APP_ID (toasts are attributed to it).
fn create_shortcut(target: &Path, link: &Path) -> Result<()> {
    use windows::core::{Interface, HSTRING, PROPVARIANT};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    if let Some(d) = link.parent() {
        std::fs::create_dir_all(d)?;
    }
    let target = target.to_path_buf();
    let link = link.to_path_buf();
    // COM wants its own (STA) thread here
    std::thread::spawn(move || -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            sl.SetPath(&HSTRING::from(target.as_os_str()))?;
            sl.SetDescription(&HSTRING::from("OpenDrime: Drime files on demand"))?;
            if let Some(d) = target.parent() {
                sl.SetWorkingDirectory(&HSTRING::from(d.as_os_str()))?;
            }
            let ps: IPropertyStore = sl.cast()?;
            ps.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(APP_ID))?;
            ps.Commit()?;
            let pf: IPersistFile = sl.cast()?;
            pf.Save(&HSTRING::from(link.as_os_str()), true)?;
        }
        Ok(())
    })
    .join()
    .map_err(|_| anyhow!("shortcut thread panicked"))?
}

/// Install (or update) this program for the current user; returns the installed exe.
pub fn install() -> Result<PathBuf> {
    let me = std::env::current_exe()?;
    let dir = install_dir();
    std::fs::create_dir_all(&dir)?;
    let exe = dir.join("OpenDrime.exe");
    if me != exe {
        // an older installed copy may be running: it is replaced on the next start
        let tmp = dir.join("OpenDrime.exe.new");
        std::fs::copy(&me, &tmp).context("copying OpenDrime")?;
        if std::fs::rename(&tmp, &exe).is_err() {
            let old = dir.join("OpenDrime.exe.old");
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&exe, &old).context("OpenDrime is running from the install folder; quit it first")?;
            std::fs::rename(&tmp, &exe)?;
        }
        // the command line tool, if it sits next to us
        if let Some(cli) = me.parent().map(|p| p.join("drime-od.exe")).filter(|p| p.exists()) {
            let _ = std::fs::copy(cli, dir.join("opendrime-cli.exe"));
        }
        // the Windows 11 context-menu extension (packaging/build-shellext.ps1), if built
        for f in ["WebView2Loader.dll", SHELL_DLL, SHELL_MSIX, SHELL_CER] {
            if let Some(src) = me.parent().map(|p| p.join(f)).filter(|p| p.exists()) {
                let _ = replace_file(&src, &dir.join(f));
            }
        }
    }
    if let Err(e) = register_shell_package(&dir) {
        tracing::warn!("context-menu package not registered: {e:#}");
    }
    create_shortcut(&exe, &start_menu_link()).context("Start menu shortcut")?;
    let (k, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(UNINSTALL_KEY)?;
    k.set_value("DisplayName", &"OpenDrime")?;
    k.set_value("DisplayVersion", &env!("CARGO_PKG_VERSION"))?;
    k.set_value("Publisher", &"OpenDrime (unofficial Drime client)")?;
    k.set_value("DisplayIcon", &format!("\"{}\",0", exe.display()))?;
    k.set_value("InstallLocation", &dir.to_string_lossy().to_string())?;
    k.set_value("UninstallString", &format!("\"{}\" --uninstall", exe.display()))?;
    k.set_value("QuietUninstallString", &format!("\"{}\" --uninstall --quiet", exe.display()))?;
    k.set_value("NoModify", &1u32)?;
    k.set_value("NoRepair", &1u32)?;
    let size_kb = std::fs::metadata(&exe).map(|m| (m.len() / 1024) as u32).unwrap_or(0);
    k.set_value("EstimatedSize", &size_kb)?;
    set_run(Some(&exe))?;
    let mut c = drime_od::config::Config::load();
    if !c.damaged && !c.start_with_windows {
        c.start_with_windows = true;
        c.save()?;
    }
    Ok(exe)
}

const SHELL_DLL: &str = "OpenDrimeShell.dll";
const SHELL_MSIX: &str = "OpenDrime.ShellExt.msix";
const SHELL_CER: &str = "OpenDrime-signing.cer";
const SHELL_PACKAGE: &str = "OpenDrime.ShellExtension";

/// Copy `src` over `dst`, moving a file in use (a DLL loaded by Explorer) out of the way first.
fn replace_file(src: &Path, dst: &Path) -> Result<()> {
    if std::fs::copy(src, dst).is_ok() {
        return Ok(());
    }
    let old = dst.with_extension("old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(dst, &old)?;
    std::fs::copy(src, dst)?;
    Ok(())
}

fn powershell(script: &str) -> Result<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("{}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Register the sparse package that puts "OpenDrime" into the compact Windows 11 context menu.
/// Windows refuses it until the signing certificate is trusted on this PC.
pub fn register_shell_package(dir: &Path) -> Result<()> {
    let msix = dir.join(SHELL_MSIX);
    if !msix.exists() || !dir.join(SHELL_DLL).exists() {
        return Ok(());
    }
    let q = |p: &Path| p.display().to_string().replace('\'', "''");
    powershell(&format!(
        "$ErrorActionPreference='Stop'; Get-AppxPackage {SHELL_PACKAGE} | Remove-AppxPackage; \
         Add-AppxPackage -Path '{}' -ExternalLocation '{}'",
        q(&msix),
        q(dir)
    ))?;
    Ok(())
}

/// Remove the program files, shortcut, "Installed apps" entry and autostart. The Explorer menu
/// and the sync root registration are removed by `--uninstall-cleanup` first.
pub fn uninstall_files() -> Result<()> {
    let _ = powershell(&format!("Get-AppxPackage {SHELL_PACKAGE} | Remove-AppxPackage"));
    let _ = std::fs::remove_file(start_menu_link());
    let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(UNINSTALL_KEY);
    set_run(None)?;
    // a running exe can't delete itself: a short-lived cmd removes the folder after we exit
    let dir = install_dir();
    if dir.exists() {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .raw_arg(format!("/C ping -n 3 127.0.0.1 >NUL & rmdir /S /Q \"{}\"", dir.display()))
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn()?;
    }
    Ok(())
}

/// Latest release of `repo` ("owner/name") if it is newer than this build: (version, page url).
pub async fn check_update(repo: &str) -> Result<Option<(String, String)>> {
    let repo = repo.trim().trim_matches('/');
    if repo.is_empty() || !repo.contains('/') {
        return Ok(None);
    }
    let v: serde_json::Value = reqwest_get(&format!("https://api.github.com/repos/{repo}/releases/latest")).await?;
    let tag = v["tag_name"].as_str().unwrap_or("").trim_start_matches('v').to_string();
    let url = v["html_url"].as_str().unwrap_or("").to_string();
    Ok((!tag.is_empty() && newer(&tag, env!("CARGO_PKG_VERSION"))).then_some((tag, url)))
}

async fn reqwest_get(url: &str) -> Result<serde_json::Value> {
    let url = url.to_string();
    tauri::async_runtime::spawn_blocking(move || -> Result<serde_json::Value> {
        // keep the app free of an HTTP stack of its own: curl ships with Windows 10+
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("curl")
            .args(["-fsSL", "-H", "Accept: application/vnd.github+json", "-H", "User-Agent: OpenDrime-update-check", &url])
            .creation_flags(0x0800_0000)
            .output()?;
        if !out.status.success() {
            return Err(anyhow!("update check failed ({})", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    })
    .await?
}

/// Is version `a` newer than `b` (numeric dotted compare)?
pub fn newer(a: &str, b: &str) -> bool {
    let p = |s: &str| s.split(['.', '-', '+']).map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (a, b) = (p(a), p(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions() {
        assert!(super::newer("0.2.0", "0.1.9"));
        assert!(super::newer("1.0", "0.9.9"));
        assert!(!super::newer("0.1.0", "0.1.0"));
        assert!(!super::newer("0.1.0", "0.1.1"));
    }
}
