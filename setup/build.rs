//! Embeds the files of a release build into the installer.
//!
//! OPENDRIME_SETUP_PAYLOAD names a folder with OpenDrime.exe (the app), drime-od.exe (the command
//! line tool) and the optional extras (WebView2Loader.dll, the context-menu DLL, package and
//! certificate). Without it the installer is built empty and only says so when run; release.ps1
//! sets it.

use std::fmt::Write as _;
use std::path::PathBuf;

const REQUIRED: &[&str] = &["OpenDrime.exe", "drime-od.exe"];
const OPTIONAL: &[&str] = &["WebView2Loader.dll", "OpenDrimeShell.dll", "OpenDrime.ShellExt.msix", "OpenDrime-signing.cer"];

fn main() {
    println!("cargo:rerun-if-env-changed=OPENDRIME_SETUP_PAYLOAD");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let mut code = String::from("pub static FILES: &[(&str, &[u8])] = &[\n");
    if let Ok(dir) = std::env::var("OPENDRIME_SETUP_PAYLOAD") {
        let dir = PathBuf::from(dir);
        for name in REQUIRED.iter().chain(OPTIONAL) {
            let p = dir.join(name);
            println!("cargo:rerun-if-changed={}", p.display());
            if p.exists() {
                writeln!(code, "    ({name:?}, include_bytes!({:?})),", p.display().to_string()).unwrap();
            } else if REQUIRED.contains(name) {
                panic!("OPENDRIME_SETUP_PAYLOAD: {} is missing", p.display());
            }
        }
    }
    code.push_str("];\n");
    std::fs::write(out.join("payload.rs"), code).unwrap();

    // icon and version information of the installer exe
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut v4: Vec<String> = version.split(['.', '-', '+']).take(3).map(String::from).collect();
    while v4.len() < 4 {
        v4.push("0".into());
    }
    let icon = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("..").join("app").join("icons").join("icon.ico");
    let rc = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {c}
PRODUCTVERSION {c}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "FileDescription", "OpenDrime Setup"
      VALUE "ProductName", "OpenDrime"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "OriginalFilename", "OpenDrime-Setup.exe"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "\\\\"),
        c = v4.join(","),
    );
    let rc_path = out.join("setup.rc");
    std::fs::write(&rc_path, rc).unwrap();
    println!("cargo:rerun-if-changed={}", icon.display());
    let _ = embed_resource::compile(&rc_path, embed_resource::NONE);
}
