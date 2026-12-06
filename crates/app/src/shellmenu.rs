//! Explorer right-click commands for items in the OpenDrime Drive folder ("Copy Drime link",
//! "Open on drime.cloud", "Version history"). Per-user verbs under HKCU\Software\Classes, limited
//! to the Drive folder with an AppliesTo condition; on Windows 11 they are under "Show more options".

use anyhow::Result;
use std::path::Path;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

const VERBS: &[(&str, &str, &str, bool)] = &[
    // (key, label, argument, also for folders)
    ("OpenDrime.Link", "Copy Drime link", "--share", true),
    ("OpenDrime.Web", "Open on drime.cloud", "--web", true),
    ("OpenDrime.Versions", "Version history", "--versions", false),
];
const MARKER: &str = r"Software\OpenDrime";

/// Register (or update) the verbs for `drive_dir`, labelled through `label` (the UI language).
/// Skips the work when nothing changed.
pub fn install(exe: &Path, drive_dir: &Path, label: impl Fn(&str) -> String) -> Result<()> {
    let hk = RegKey::predef(HKEY_CURRENT_USER);
    let names: Vec<String> = VERBS.iter().map(|(_, l, _, _)| label(l)).collect();
    let stamp = format!("3|{}|{}|{}", exe.display(), drive_dir.display(), names.join("/"));
    let (marker, _) = hk.create_subkey(MARKER)?;
    // read by the packaged Windows 11 menu extension (shellext/) from next to its DLL; a file
    // because Explorer gives packaged extensions a virtualized registry view
    if let Some(dir) = exe.parent() {
        let cfg = format!("{}\n{}\n{}\n", exe.display(), drive_dir.to_string_lossy().replace('/', "\\"), names.join("|"));
        if std::fs::read_to_string(dir.join("OpenDrimeShell.cfg")).ok().as_deref() != Some(cfg.as_str()) {
            let _ = std::fs::write(dir.join("OpenDrimeShell.cfg"), cfg);
        }
    }
    for v in ["Exe", "DriveDir", "Labels"] {
        let _ = marker.delete_value(v);
    }
    if marker.get_value::<String, _>("ShellMenu").ok().as_deref() == Some(stamp.as_str()) {
        return Ok(());
    }
    let dir = drive_dir.to_string_lossy().trim_end_matches('\\').to_string();
    // AQS: only items whose path starts with the Drive folder
    let applies = format!("System.ItemPathDisplay:~<\"{dir}\\\"");
    let icon = format!("\"{}\",0", exe.display());
    for ((key, _, arg, folders), name) in VERBS.iter().zip(&names) {
        let classes: &[&str] = if *folders { &["*", "Directory"] } else { &["*"] };
        for class in classes {
            let (k, _) = hk.create_subkey(format!(r"Software\Classes\{class}\shell\{key}"))?;
            k.set_value("MUIVerb", name)?;
            k.set_value("Icon", &icon)?;
            k.set_value("AppliesTo", &applies)?;
            k.set_value("MultiSelectModel", &"Single")?;
            let (c, _) = k.create_subkey("command")?;
            c.set_value("", &format!("\"{}\" {arg} \"%1\"", exe.display()))?;
        }
    }
    marker.set_value("ShellMenu", &stamp)?;
    Ok(())
}

/// Remove the verbs (uninstall / sign out).
pub fn uninstall() {
    let hk = RegKey::predef(HKEY_CURRENT_USER);
    for (key, ..) in VERBS {
        for class in ["*", "Directory"] {
            let _ = hk.delete_subkey_all(format!(r"Software\Classes\{class}\shell\{key}"));
        }
    }
    if let Ok(m) = hk.open_subkey_with_flags(MARKER, winreg::enums::KEY_ALL_ACCESS) {
        let _ = m.delete_value("ShellMenu");
    }
}
