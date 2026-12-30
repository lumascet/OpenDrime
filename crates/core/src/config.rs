//! Persistent settings (%APPDATA%\drime-od\config.json), shared by the CLI and the desktop app.

use anyhow::{bail, Context, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub root: PathBuf,
    /// Drive paths (relative, '/'-separated, case-insensitive) that are not synced
    pub excluded: Vec<String>,
    /// Drive paths of other software's data: never synced, and never deleted, moved, renamed or
    /// written to by this program (nor the folders above them)
    pub protected: Vec<String>,
    /// deletes of more than this many files, or this many MB, within a minute need a confirmation
    /// in OpenDrime (0 = no limit)
    pub confirm_delete_files: usize,
    pub confirm_delete_mb: u64,
    /// check in the background, slowly, that every Vault file can be read from Drime's storage
    pub storage_check: bool,
    /// files per minute for it (Drime locks downloads for minutes after about 180 quick requests)
    pub storage_check_per_minute: u32,
    /// the file exists but could not be read: these are defaults and must not be saved
    #[serde(skip)]
    pub damaged: bool,
    /// remote refresh interval, seconds
    pub interval: u64,
    /// API requests per minute for this client
    pub rate: usize,
    pub sync_drive: bool,
    pub sync_vault: bool,
    pub paused: bool,
    pub start_with_windows: bool,
    /// local folders backed up one-way to Drime's Backups
    pub backups: Vec<BackupJob>,
    /// minutes between backup runs
    pub backup_interval: u64,
    /// this install as a Drime backup device
    pub device_uuid: String,
    pub device_id: Option<i64>,
    /// Windows notifications (problems, large uploads, storage almost full, backup errors)
    pub notifications: bool,
    /// bandwidth limits in Mbit/s (0 = unlimited)
    pub up_limit_mbit: u64,
    pub down_limit_mbit: u64,
    /// limits apply only from 07:00 to 23:00
    pub limit_daytime_only: bool,
    /// pause syncing and backups on metered connections / on battery
    pub pause_on_metered: bool,
    pub pause_on_battery: bool,
    /// team workspaces synced into folders of their own next to the sync folder
    pub workspaces: Vec<WorkspaceSync>,
    /// GitHub repository ("owner/name") whose releases are checked for updates; empty = the
    /// project's own (DEFAULT_UPDATE_REPO)
    pub update_repo: String,
    /// "auto" (Windows display language), "en" or "de"
    pub language: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkspaceSync {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
}

/// Where the update check looks for releases unless the settings name another repository.
pub const DEFAULT_UPDATE_REPO: &str = "lumascet/OpenDrime";

/// Name of the sync folder of a new installation.
pub const FOLDER: &str = "Drime";

/// Where a new installation syncs to: "Drime" in the user's folder. Drime's own app uses that folder too
/// (with "Drime" and "Vault" in it): never sync into its files, take "OpenDrime" then. The folder that
/// versions up to 0.2.0 made ("DrimeOD") stays in use.
fn default_root(home: &Path) -> PathBuf {
    let ours = |p: &Path| p.join("Drive").is_dir() && !p.join("Drime").exists();
    let old = home.join("DrimeOD");
    if ours(&old) {
        return old;
    }
    let p = home.join(FOLDER);
    let free = match std::fs::read_dir(&p) {
        Ok(mut d) => d.next().is_none(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    if free || ours(&p) { p } else { home.join("OpenDrime") }
}

impl Config {
    /// The repository the update check uses.
    pub fn update_source(&self) -> String {
        let r = self.update_repo.trim();
        if r.is_empty() { DEFAULT_UPDATE_REPO.to_string() } else { r.to_string() }
    }

    /// Local folder of a synced team workspace: "<sync folder> - <name>" next to it.
    pub fn workspace_root(&self, name: &str) -> PathBuf {
        let clean: String = name.chars().map(|c| if "<>:\"/\\|?*".contains(c) || (c as u32) < 32 { '_' } else { c }).collect();
        let base = self.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| FOLDER.into());
        self.root.with_file_name(format!("{base} - {}", clean.trim()))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupJob {
    pub path: PathBuf,
    pub name: String,
    /// device backup id and its root folder on Drime, once created
    pub remote_id: Option<i64>,
    pub root_id: Option<i64>,
    pub paused: bool,
    /// names (wildcards) or '/'-paths inside the folder that are not backed up
    pub exclusions: Vec<String>,
    /// end-to-end encrypted into the Vault instead of Drime's (plaintext) Backups area
    pub encrypted: bool,
    /// folder inside the Vault ('/'-separated); default "OpenDrime Backups/<PC>/<name>"
    pub vault_dest: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            root: default_root(&PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default())),
            excluded: vec![],
            protected: vec![],
            confirm_delete_files: 100,
            confirm_delete_mb: 1000,
            storage_check: false,
            storage_check_per_minute: 60,
            damaged: false,
            interval: 60,
            rate: 4000,
            sync_drive: true,
            sync_vault: true,
            paused: false,
            start_with_windows: false,
            backups: vec![],
            backup_interval: 30,
            device_uuid: String::new(),
            device_id: None,
            notifications: true,
            up_limit_mbit: 0,
            down_limit_mbit: 0,
            limit_daytime_only: false,
            pause_on_metered: false,
            pause_on_battery: false,
            workspaces: vec![],
            update_repo: String::new(),
            language: "auto".into(),
        }
    }
}

fn path() -> Result<PathBuf> {
    Ok(crate::auth::data_dir()?.join("config.json"))
}

/// Copy of the last saved settings: a missing config.json next to it means the file got lost, not
/// that this is a new installation.
fn copy_of(p: &Path) -> PathBuf {
    p.with_file_name("config.bak.json")
}

/// Ok(None) = there are no settings yet. Unreadable, invalid or lost settings are an error: going on
/// with defaults would drop the protected folders.
fn read_config(p: &Path) -> Result<Option<Config>> {
    match std::fs::read(p) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b).with_context(|| format!("{} is damaged; repair it or restore {}", p.display(), copy_of(p).display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !copy_of(p).exists() => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("{} is missing; restore it from {}", p.display(), copy_of(p).display()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

fn write_config(p: &Path, c: &Config) -> Result<()> {
    let tmp = p.with_extension("tmp");
    let data = serde_json::to_vec_pretty(c)?;
    std::fs::write(&tmp, &data)?;
    std::fs::rename(tmp, p)?;
    std::fs::write(copy_of(p), &data)?;
    Ok(())
}

/// The protected paths of this process; None = not known (then everything counts as protected).
static KNOWN: RwLock<Option<Vec<String>>> = RwLock::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// `certain`: read from the settings. Otherwise (no settings file) only used if nothing is known.
fn note_protected(paths: &[String], certain: bool) {
    let new: Vec<String> = paths.iter().map(|p| norm(p)).filter(|p| !p.is_empty()).collect();
    let mut k = KNOWN.write();
    if k.is_none() || (certain && k.as_ref() != Some(&new)) {
        *k = Some(new);
        GENERATION.fetch_add(1, Ordering::Relaxed);
    }
}

/// Changes whenever the protected paths change (ids collected for older ones are outdated).
pub fn protection_generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

impl Config {
    pub fn load() -> Config {
        match path().and_then(|p| read_config(&p)) {
            Ok(Some(c)) => {
                note_protected(&c.protected, true);
                c
            }
            Ok(None) => {
                note_protected(&[], false);
                Config::default()
            }
            Err(e) => {
                // what was protected stays protected; nothing is written over the file
                tracing::warn!("settings: {e:#}");
                Config { damaged: true, ..Config::default() }
            }
        }
    }

    /// Load the settings, and write them down if there are none yet: from then on the sync folder is the
    /// one chosen now, whatever else appears next to it.
    pub fn load_or_create() -> Result<Config> {
        let c = Config::load();
        if !c.damaged && read_config(&path()?)?.is_none() {
            c.save()?;
        }
        Ok(c)
    }

    pub fn save(&self) -> Result<()> {
        let p = path()?;
        if self.damaged {
            bail!("the settings file could not be read, so it is not overwritten: {}", p.display());
        }
        read_config(&p)?; // an unreadable file is never overwritten
        write_config(&p, self)?;
        note_protected(&self.protected, true);
        Ok(())
    }

    /// Would deleting this drive path also delete something this client hides (a protected or an
    /// excluded folder above, at or below it)?
    pub fn hides_content_at(&self, drive_path: &str) -> bool {
        touches_protected(drive_path)
            || self.excluded.iter().any(|e| relation(&norm(drive_path), &norm(e)).is_some())
    }

    /// Is this drive path (relative to the drive root, '/'-separated) excluded or protected?
    pub fn is_excluded(&self, drive_path: &str) -> bool {
        let p = norm(drive_path);
        protection(&p) == Some(Relation::Inside)
            || self.excluded.iter().any(|e| relation(&p, &norm(e)) == Some(Relation::Inside))
    }
}

/// Where a path lies relative to a protected one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Relation {
    /// a folder that contains the protected path
    Above,
    /// the protected path itself or something in it
    Inside,
}

fn norm(p: &str) -> String {
    p.replace('\\', "/").split('/').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("/").to_lowercase()
}

fn relation(p: &str, e: &str) -> Option<Relation> {
    if p.is_empty() || e.is_empty() {
        None
    } else if p == e || p.starts_with(&format!("{e}/")) {
        Some(Relation::Inside)
    } else if e.starts_with(&format!("{p}/")) {
        Some(Relation::Above)
    } else {
        None
    }
}

/// The protected paths, or None if the settings can't be read. The environment can add one for tests.
pub fn protected_paths() -> Option<Vec<String>> {
    if cfg!(test) {
        return Some(vec!["backups/datastore".into()]);
    }
    if KNOWN.read().is_none() {
        Config::load();
    }
    let mut v = KNOWN.read().clone()?;
    v.extend(std::env::var("DRIME_OD_TEST_PROTECT").ok().map(|p| norm(&p)).filter(|p| !p.is_empty()));
    Some(v)
}

fn protection_in(paths: Option<&[String]>, drive_path: &str) -> Option<Relation> {
    let p = norm(drive_path);
    match paths {
        // unknown: better refuse too much
        None => (!p.is_empty()).then_some(Relation::Inside),
        Some(v) => v.iter().filter_map(|e| relation(&p, e)).max_by_key(|r| *r == Relation::Inside),
    }
}

/// Relation of a drive path ('/'- or '\\'-separated, any case) to the protected folders.
pub fn protection(drive_path: &str) -> Option<Relation> {
    protection_in(protected_paths().as_deref(), drive_path)
}

/// A path for the list of protected folders, as it is stored; None if it names no folder.
pub fn clean_path(p: &str) -> Option<String> {
    let v: Vec<&str> = p.split(['/', '\\']).map(str::trim).filter(|s| !s.is_empty()).collect();
    (!v.is_empty() && v.iter().all(|s| *s != "." && *s != "..")).then(|| v.join("/"))
}

/// Deleting, moving or renaming this drive path would hit a protected folder.
pub fn touches_protected(drive_path: &str) -> bool {
    protection(drive_path).is_some()
}

/// Names of the folders on protected paths (what they look like in the trash); None = unknown.
pub fn protected_names() -> Option<Vec<String>> {
    Some(protected_paths()?.iter().flat_map(|p| p.split('/').map(str::to_string).collect::<Vec<_>>()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protection_covers_parents_and_contents() {
        for p in ["backups", "Backups", "/backups/", "BACKUPS\\"] {
            assert_eq!(protection(p), Some(Relation::Above), "{p}");
        }
        for p in ["backups/datastore", "Backups\\Datastore", "backups/datastore/.chunks/0000/abc"] {
            assert_eq!(protection(p), Some(Relation::Inside), "{p}");
        }
        for p in ["", "/", "backup", "backups2", "backups/datastorex", "backups/other", "photos/backups", "photos/backups/datastore"] {
            assert_eq!(protection(p), None, "{p}");
        }
        let mut c = Config::default();
        c.excluded.push("Photos/Raw".into());
        assert!(c.hides_content_at("backups") && c.hides_content_at("photos") && c.hides_content_at("photos/raw/1.dng"));
        assert!(!c.hides_content_at("photos/jpg") && !c.hides_content_at("backups/other"));
    }

    #[test]
    fn without_settings_nothing_is_fixed_and_without_knowing_everything_is_protected() {
        assert!(Config::default().protected.is_empty(), "no path is built in");
        assert_eq!(protection_in(Some(&[]), "backups/datastore"), None);
        assert_eq!(protection_in(None, "backups"), Some(Relation::Inside));
        assert_eq!(protection_in(None, "photos/a.jpg"), Some(Relation::Inside));
        assert_eq!(protection_in(Some(&["photos/raw".to_string()]), "Photos"), Some(Relation::Above));
    }

    #[test]
    fn damaged_or_lost_settings_are_errors_and_survive() {
        let d = std::env::temp_dir().join(format!("od-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("config.json");
        assert!(read_config(&p).unwrap().is_none(), "new installation");
        let mut c = Config::default();
        c.protected.push("backups/datastore".into());
        write_config(&p, &c).unwrap();
        assert_eq!(read_config(&p).unwrap().unwrap().protected, vec!["backups/datastore"]);
        // older settings without the field, and unknown fields
        std::fs::write(&p, br#"{"rate": 5000, "something": 1}"#).unwrap();
        assert!(read_config(&p).unwrap().unwrap().protected.is_empty());
        for bad in [&b""[..], b"{", b"\0\0\0\0", br#"{"protected": "backups"}"#, br#"{"protected": ["#] {
            std::fs::write(&p, bad).unwrap();
            assert!(read_config(&p).is_err(), "{bad:?}");
        }
        std::fs::remove_file(&p).unwrap();
        assert!(read_config(&p).is_err(), "lost file, copy still there");
        assert!(Config { damaged: true, ..Config::default() }.save().is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_folder_of_a_new_installation() {
        let h = std::env::temp_dir().join(format!("od-root-test-{}", std::process::id()));
        std::fs::create_dir_all(&h).unwrap();
        assert_eq!(default_root(&h), h.join("Drime"));
        std::fs::create_dir_all(h.join("Drime")).unwrap();
        assert_eq!(default_root(&h), h.join("Drime"), "empty");
        std::fs::create_dir_all(h.join("Drime\\Vault")).unwrap();
        assert_eq!(default_root(&h), h.join("OpenDrime"), "somebody else's");
        std::fs::create_dir_all(h.join("Drime\\Drive")).unwrap();
        assert_eq!(default_root(&h), h.join("Drime"), "ours, from before");
        std::fs::create_dir_all(h.join("Drime\\Drime")).unwrap();
        assert_eq!(default_root(&h), h.join("OpenDrime"), "of Drime's own app");
        std::fs::create_dir_all(h.join("DrimeOD\\Drive")).unwrap();
        assert_eq!(default_root(&h), h.join("DrimeOD"), "an older version's");
        std::fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn paths_are_cleaned() {
        assert_eq!(clean_path(" /Backups\\datastore/ ").as_deref(), Some("Backups/datastore"));
        for bad in ["", "/", " / ", "..", "a/../b", "."] {
            assert_eq!(clean_path(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn exclusions() {
        let mut c = Config::default();
        assert!(c.is_excluded("backups/datastore"));
        assert!(c.is_excluded("Backups/Datastore/ct/100"));
        assert!(!c.is_excluded("backups"));
        assert!(!c.is_excluded("backups/datastorex"));
        c.excluded.push("/Photos/".into());
        assert!(c.is_excluded("photos/2026/a.jpg"));
    }
}
