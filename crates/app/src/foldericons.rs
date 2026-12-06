//! Own Explorer icons for the Drive (cloud) and Vault (padlock) folders, through the standard
//! folder customization: a hidden `desktop.ini` naming the icon, and the folder's read-only
//! attribute, which tells Explorer to read it. The engine never uploads `desktop.ini`.
//! Icons are drawn by `app/tools/make_folder_icons.py`.

use anyhow::Result;
use std::os::windows::process::CommandExt;
use std::path::Path;

const ICONS: &[(&str, &[u8])] = &[
    ("Drive", include_bytes!("../icons/folder-drive.ico")),
    ("Vault", include_bytes!("../icons/folder-vault.ico")),
];
const NO_WINDOW: u32 = 0x0800_0000;

/// Give `root\Drive` and `root\Vault` their icons (cheap when nothing changed).
pub fn apply(root: &Path, data_dir: &Path) -> Result<()> {
    let icon_dir = data_dir.join("icons");
    std::fs::create_dir_all(&icon_dir)?;
    let mut changed = false;
    for (name, bytes) in ICONS {
        let folder = root.join(name);
        if !folder.is_dir() {
            continue;
        }
        let ico = icon_dir.join(format!("folder-{}.ico", name.to_lowercase()));
        if std::fs::read(&ico).ok().as_deref() != Some(*bytes) {
            std::fs::write(&ico, bytes)?;
            changed = true;
        }
        let ini = folder.join("desktop.ini");
        let want = format!("[.ShellClassInfo]\r\nIconResource={},0\r\n", ico.display());
        // desktop.ini is UTF-16 with BOM, so non-ASCII user names work
        let bytes_ini: Vec<u8> = [0xFF, 0xFE].into_iter().chain(want.encode_utf16().flat_map(|u| u.to_le_bytes())).collect();
        if std::fs::read(&ini).ok() != Some(bytes_ini.clone()) {
            let _ = attrib(&["-h", "-s", "-r"], &ini); // an existing one is hidden/system: writable first
            std::fs::write(&ini, &bytes_ini)?;
            attrib(&["+h", "+s"], &ini)?;
            attrib(&["+r"], &folder)?;
            changed = true;
        }
        // A plain file inside the sync root counts as "needs upload": Explorer would show Drive and
        // Vault as "sync pending". Make it an in-sync placeholder with a local-only identity the
        // engine never maps to Drime, pinned so it is never freed up (after the attribute changes
        // above, which clear the in-sync flag).
        match drime_od::cf::placeholder_info(&ini) {
            Ok(None) => drime_od::cf::convert_to_placeholder(&ini, b"local:desktop.ini")?,
            Ok(Some(ph)) if !ph.in_sync => drime_od::cf::set_in_sync(&ini)?,
            _ => {}
        }
        let _ = drime_od::cf::set_pin(&ini, Some(true), false);
        let _ = drime_od::cf::set_not_content_indexed(&ini);
    }
    if changed {
        drime_od::cf::refresh_shell();
    }
    Ok(())
}

fn attrib(flags: &[&str], path: &Path) -> Result<()> {
    let st = std::process::Command::new("attrib").args(flags).arg(path).creation_flags(NO_WINDOW).status()?;
    anyhow::ensure!(st.success(), "attrib {flags:?} {} failed", path.display());
    Ok(())
}
