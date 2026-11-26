//! OpenDrime Setup: unpacks the embedded release files into a temporary folder and runs the app's
//! own installation (`OpenDrime.exe --install`), which copies them to
//! %LOCALAPPDATA%\Programs\OpenDrime, adds the Start menu entry and the uninstall entry, and
//! starts OpenDrime. Arguments (for example --quiet) are passed on.

#![windows_subsystem = "windows"]

include!(concat!(env!("OUT_DIR"), "/payload.rs"));

use std::path::PathBuf;

fn main() {
    std::process::exit(match run() {
        Ok(code) => code,
        Err(e) => {
            message_box(&format!("OpenDrime could not be installed:\n{e}"));
            1
        }
    });
}

fn run() -> Result<i32, String> {
    if FILES.is_empty() {
        return Err("this installer was built without the app (use release.ps1)".into());
    }
    let dir = std::env::temp_dir().join(format!("OpenDrime-Setup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let _cleanup = Cleanup(dir.clone());
    for (name, bytes) in FILES {
        let p = dir.join(name);
        std::fs::write(&p, bytes).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let status = std::process::Command::new(dir.join("OpenDrime.exe"))
        .arg("--install")
        .args(&args)
        .status()
        .map_err(|e| format!("starting the installation: {e}"))?;
    Ok(status.code().unwrap_or(1))
}

/// The unpacked files are only needed while the installation copies them.
struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for _ in 0..10 {
            if std::fs::remove_dir_all(&self.0).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
}

fn message_box(text: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: *mut core::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (t, c) = (w(text), w("OpenDrime Setup"));
    // MB_OK | MB_ICONERROR
    unsafe { MessageBoxW(core::ptr::null_mut(), t.as_ptr(), c.as_ptr(), 0x10) };
}
