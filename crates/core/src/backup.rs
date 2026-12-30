//! Folder backups: one-way copies of local folders (Documents, Desktop, a project...) into Drime's
//! Backups area, the same place Drime's own app backs up to (web: Backups > <device> > <folder>).
//!
//! - this PC registers once as a backup device; each folder becomes a device backup with a root
//!   folder on Drime
//! - a run walks the folder and uploads new and changed files (size + last-write time differ from
//!   the last run); changed files replace the previous copy in place, so Drime keeps the old
//!   content as a version
//! - files deleted on this PC stay in the backup (a backup must survive a local accident)
//! - online-only files (cloud placeholders of any provider) are skipped: a backup run must never
//!   download whole folders

use crate::{api::Client, auth, config::{BackupJob, Config}};
use anyhow::{anyhow, bail, Context, Result};
use crate::upload::{Data, FileSource};
use bytes::Bytes;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::{info, warn};

const PARALLEL: usize = 8;
const ATTR_HIDDEN_SYSTEM: u32 = 0x2 | 0x4;
const ATTR_REPARSE: u32 = 0x400;
const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_RECALL_ON_OPEN: u32 = 0x40000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

/// Live state of one backup, for the UI.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub path: String,
    pub name: String,
    /// idle | scanning | uploading | paused | error | waiting
    pub state: String,
    pub files: u64,
    pub bytes: u64,
    /// in the current run: files/bytes still to upload and done so far
    pub todo_files: u64,
    pub todo_bytes: u64,
    pub done_files: u64,
    pub done_bytes: u64,
    pub failed: u64,
    pub last_run: Option<i64>,
    pub last_error: Option<String>,
    pub remote_id: Option<i64>,
    pub encrypted: bool,
    pub vault_dest: Option<String>,
    pub last_verify: Option<Verify>,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    /// rel path ('/'-separated) -> (size, last-write FILETIME, Drime entry id)
    files: HashMap<String, (u64, u64, i64)>,
    /// rel folder path -> Drime folder id
    #[serde(default)]
    folders: HashMap<String, i64>,
    last_run: Option<i64>,
    #[serde(default)]
    last_verify: Option<Verify>,
}

/// Result of downloading a sample of backed-up files and comparing them with the originals.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Verify {
    pub ts: i64,
    pub checked: u64,
    pub bytes: u64,
    /// files whose copy on Drime differs from the file here (although it didn't change here)
    pub mismatched: Vec<String>,
    pub errors: Vec<String>,
}

fn statuses() -> &'static Mutex<HashMap<String, Status>> {
    static S: OnceLock<Mutex<HashMap<String, Status>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn wake() -> &'static Arc<Notify> {
    static N: OnceLock<Arc<Notify>> = OnceLock::new();
    N.get_or_init(|| Arc::new(Notify::new()))
}

/// Comparable form of a path: lowercase, backslashes, no trailing separator.
fn key(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// Status of every configured backup (configured order).
pub fn status() -> Vec<Status> {
    let cfg = Config::load();
    cfg.backups
        .iter()
        .map(|j| {
            // the saved state (one line per backed-up file) is read once, not at every poll
            let cached = statuses().lock().get(&key(&j.path)).cloned();
            let mut st = match cached {
                Some(st) if !st.path.is_empty() => st,
                _ => {
                    let saved = load_state(j);
                    let st = Status {
                        files: saved.files.len() as u64,
                        bytes: saved.files.values().map(|v| v.0).sum(),
                        last_run: saved.last_run,
                        last_verify: saved.last_verify,
                        state: "idle".into(),
                        path: j.path.to_string_lossy().to_string(),
                        ..Default::default()
                    };
                    statuses().lock().entry(key(&j.path)).or_insert_with(|| st.clone()).clone()
                }
            };
            st.path = j.path.to_string_lossy().to_string();
            st.name = j.name.clone();
            st.remote_id = j.remote_id;
            st.encrypted = j.encrypted;
            st.vault_dest = j.encrypted.then(|| j.vault_dest.clone().unwrap_or_else(|| default_vault_dest(&j.name)));
            if j.paused {
                st.state = "paused".into();
            }
            st
        })
        .collect()
}

/// Start a backup run now (all folders that aren't paused).
pub fn run_now() {
    wake().notify_one();
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// UTC ISO-8601 ("2026-11-19T22:41:00Z") from Unix milliseconds.
pub(crate) fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, sod) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil-from-days (H. Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", sod / 3600, sod % 3600 / 60, sod % 60)
}

fn state_path(job: &BackupJob) -> Option<PathBuf> {
    let dir = auth::data_dir().ok()?.join("backups");
    let _ = std::fs::create_dir_all(&dir);
    let h = crate::crypto::sha256_hex(key(&job.path).as_bytes());
    Some(dir.join(format!("{}.json", &h[..16])))
}

fn load_state(job: &BackupJob) -> State {
    state_path(job).and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_state(job: &BackupJob, s: &State) {
    if let Some(p) = state_path(job) {
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec(s).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// Can this folder be backed up? (exists, not inside / around the sync folder, no overlap with
/// another backup)
pub fn check_new(path: &Path, cfg: &Config) -> Result<()> {
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    let p = key(path);
    let root = key(&cfg.root);
    let inside = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}\\"));
    if inside(&p, &root) || inside(&root, &p) {
        bail!("The OpenDrime folder is already on Drime; choose a folder outside it.");
    }
    if path.parent().is_none() {
        bail!("Back up folders, not a whole drive.");
    }
    for j in &cfg.backups {
        let q = key(&j.path);
        if inside(&p, &q) || inside(&q, &p) {
            bail!("This folder overlaps the backup of {}.", j.path.display());
        }
    }
    Ok(())
}

/// Does `rel` ('/'-separated, lowercase) match one of the exclusions? A pattern with a '/' is a
/// path prefix inside the folder; otherwise it is matched against each name (* and ? wildcards).
pub fn excluded(rel: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| {
        let p = p.trim().to_lowercase().replace('\\', "/");
        if p.is_empty() {
            return false;
        }
        if p.contains('/') {
            let p = p.trim_matches('/');
            rel == p || rel.starts_with(&format!("{p}/"))
        } else {
            rel.split('/').any(|seg| glob(&p, seg))
        }
    })
}

fn glob(p: &str, s: &str) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (p.chars().collect(), s.chars().collect());
    let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
    while j < s.len() {
        if i < p.len() && (p[i] == '?' || p[i] == s[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            star = Some(i);
            mark = j;
            i += 1;
        } else if let Some(st) = star {
            i = st + 1;
            mark += 1;
            j = mark;
        } else {
            return false;
        }
    }
    while i < p.len() && p[i] == '*' {
        i += 1;
    }
    i == p.len()
}

/// Built-in exclusions: caches and temp files nobody wants in a backup.
pub const DEFAULT_EXCLUSIONS: &[&str] = &["~$*", "*.tmp", "thumbs.db", "desktop.ini", ".ds_store", "node_modules", "$recycle.bin"];

struct LocalFile {
    rel: String,
    abs: PathBuf,
    size: u64,
    mtime: u64,
}

/// Walk a folder: (files to consider, folders seen, files skipped because online-only).
fn scan(root: &Path, exclusions: &[String]) -> (Vec<LocalFile>, u64, u64) {
    use std::os::windows::fs::MetadataExt;
    let mut files = vec![];
    let (mut folders, mut online_only) = (0u64, 0u64);
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel_dir)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let rel = if rel_dir.is_empty() { name.clone() } else { format!("{rel_dir}/{name}") };
            let lrel = rel.to_lowercase();
            if excluded(&lrel, exclusions) || DEFAULT_EXCLUSIONS.iter().any(|d| lrel.split('/').any(|seg| glob(d, seg))) {
                continue;
            }
            let Ok(m) = e.metadata() else { continue };
            let a = m.file_attributes();
            if a & ATTR_REPARSE != 0 && a & (ATTR_RECALL_ON_DATA_ACCESS | ATTR_RECALL_ON_OPEN | ATTR_OFFLINE) == 0 {
                continue; // symlinks / junctions: don't follow
            }
            if m.is_dir() {
                if a & ATTR_HIDDEN_SYSTEM == ATTR_HIDDEN_SYSTEM {
                    continue; // hidden+system folders ($RECYCLE.BIN, System Volume Information)
                }
                folders += 1;
                stack.push((e.path(), rel));
            } else if a & (ATTR_RECALL_ON_DATA_ACCESS | ATTR_RECALL_ON_OPEN | ATTR_OFFLINE) != 0 {
                online_only += 1;
            } else {
                files.push(LocalFile { rel, abs: e.path(), size: m.len(), mtime: m.last_write_time() });
            }
        }
    }
    (files, folders, online_only)
}

/// Small files as a whole, larger ones piece by piece while they upload.
fn read_file(p: &Path, size: u64) -> Result<Data> {
    if size > crate::api::SMALL_UPLOAD_MAX {
        return Ok(Data::File(FileSource::new_shared(p)?));
    }
    Ok(Data::Mem(Bytes::from(std::fs::read(p)?)))
}

fn set_status(path: &Path, f: impl FnOnce(&mut Status)) {
    let mut s = statuses().lock();
    let st = s.entry(key(path)).or_default();
    f(st);
}

/// Make sure this PC is a registered device and the job has its backup on Drime.
async fn ensure_remote(api: &Client, idx: usize) -> Result<(i64, BackupJob)> {
    let mut cfg = Config::load();
    if cfg.device_uuid.is_empty() {
        use rand::Rng;
        let b: [u8; 16] = rand::thread_rng().gen();
        cfg.device_uuid = format!("{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}",
            u32::from_be_bytes([b[0], b[1], b[2], b[3]]), u16::from_be_bytes([b[4], b[5]]), u16::from_be_bytes([b[6], b[7]]) & 0xfff,
            u16::from_be_bytes([b[8], b[9]]) & 0xfff, u64::from_be_bytes([0, 0, b[10], b[11], b[12], b[13], b[14], b[15]]));
        cfg.save()?;
    }
    let device = match cfg.device_id {
        Some(d) => d,
        None => {
            // reuse a registration of this install if the server already has one
            let existing = api.devices().await.unwrap_or_default().into_iter().find(|d| d["device_uuid"].as_str() == Some(&cfg.device_uuid)).and_then(|d| d["id"].as_i64());
            let d = match existing {
                Some(d) => d,
                None => {
                    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
                    api.register_device(&cfg.device_uuid, &format!("{host} (OpenDrime)"), env!("CARGO_PKG_VERSION")).await.context("registering this PC for backups")?
                }
            };
            info!("backup device id {d}");
            let mut c = Config::load();
            c.device_id = Some(d);
            c.save()?;
            d
        }
    };
    let job = Config::load().backups.get(idx).cloned().ok_or_else(|| anyhow!("backup removed"))?;
    if job.remote_id.is_some() && job.root_id.is_some() {
        return Ok((device, job));
    }
    let hash = crate::crypto::sha256_hex(key(&job.path).as_bytes());
    let (id, root) = api
        .create_device_backup(device, &hash, &job.path.to_string_lossy(), &job.name, &job.exclusions)
        .await
        .context("creating the backup on Drime")?;
    info!("backup of {} is device backup {id} (root folder {root})", job.path.display());
    let mut c = Config::load();
    let mut out = job.clone();
    if let Some(j) = c.backups.iter_mut().find(|j| key(&j.path) == key(&job.path)) {
        j.remote_id = Some(id);
        j.root_id = Some(root);
        out = j.clone();
    }
    c.save()?;
    Ok((device, out))
}

/// Where a backup goes: a Drime device backup, or a folder in the Vault (end-to-end encrypted).
#[derive(Clone)]
enum Dest {
    Device { device: i64, backup: i64 },
    Vault(Arc<crate::engine::VaultCtx>),
}

fn vault_encrypt(v: &crate::engine::VaultCtx, data: &[u8]) -> (Bytes, String) {
    use crate::crypto;
    let fkey = crypto::random_key();
    let wrapped = v.keys.wrap_file_key(&fkey);
    let (mut enc, header) = crypto::Encryptor::new(fkey);
    let mut out = Vec::with_capacity(crypto::encrypted_size(data.len() as u64) as usize);
    out.extend(header);
    for b in data.chunks(crypto::BLOCK) {
        out.extend(enc.block(b));
    }
    (Bytes::from(out), wrapped)
}

impl Dest {
    async fn create_folder(&self, api: &Client, name: &str, parent: i64, rel: &str) -> Result<i64> {
        match self {
            Dest::Device { device, backup } => api.create_backup_folder(name, parent, *device, *backup, rel).await,
            Dest::Vault(v) => Ok(api.create_folder(&v.keys.encrypt_name(name)?, Some(parent), Some(v.id)).await?.id),
        }
    }

    /// Upload a new file, or a new version of `old`. Returns the entry id.
    async fn upload(&self, api: &Client, folder: i64, rel: &str, data: Data, mtime_ms: i64, old: Option<i64>) -> Result<i64> {
        let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        match self {
            Dest::Device { device, backup } => {
                if let Some(id) = old {
                    match api.replace_content(id, &name, data.clone()).await {
                        Ok(_) => return Ok(id),
                        Err(e) => warn!("backup: replacing {rel} failed ({e:#}); uploading it again"),
                    }
                }
                // the old copy goes only once the new one is safely there
                let new = api.upload_backup(folder, *device, *backup, rel, data, mtime_ms).await?.id;
                if let Some(id) = old.filter(|o| *o != new) {
                    let _ = api.delete(&[id], false).await;
                }
                Ok(new)
            }
            Dest::Vault(v) => {
                let data = match data {
                    Data::Mem(b) => b,
                    Data::File(src) => {
                        if let Some(id) = old {
                            match api.replace_vault_file(id, &src, &v.keys).await {
                                Ok(_) => return Ok(id),
                                Err(e) => warn!("backup: replacing {rel} in the Vault failed ({e:#}); uploading it again"),
                            }
                        }
                        let new = api.upload_vault_file(v.id, v.workspace, Some(folder), &v.keys.encrypt_name(&name)?, &src, &v.keys).await?.0.id;
                        if let Some(id) = old.filter(|o| *o != new) {
                            let _ = api.delete(&[id], true).await;
                        }
                        return Ok(new);
                    }
                };
                let v2 = v.clone();
                let (out, wrapped) = tokio::task::spawn_blocking(move || vault_encrypt(&v2, &data)).await?;
                if let Some(id) = old {
                    match api.replace_vault(id, out.clone(), &wrapped).await {
                        Ok(_) => return Ok(id),
                        Err(e) => warn!("backup: replacing {rel} in the Vault failed ({e:#}); uploading it again"),
                    }
                }
                // the old copy goes only once the new one is safely there
                let new = api.upload_vault(v.id, v.workspace, Some(folder), &v.keys.encrypt_name(&name)?, &wrapped, out).await?.id;
                if let Some(id) = old.filter(|o| *o != new) {
                    let _ = api.delete(&[id], true).await;
                }
                Ok(new)
            }
        }
    }
}

/// Default folder in the Vault for an encrypted backup.
pub fn default_vault_dest(name: &str) -> String {
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
    format!("OpenDrime Backups/{host}/{name}")
}

/// Resolve (creating what's missing) the job's folder in the Vault.
async fn ensure_vault_dest(api: &Client, idx: usize) -> Result<(Dest, BackupJob)> {
    let mut v = crate::runner::load_vault().ok_or_else(|| anyhow!("Unlock the Vault in OpenDrime to back up into it."))?;
    if v.workspace.is_none() {
        if let Ok(list) = api.vaults().await {
            v.workspace = list.iter().find(|x| x.id == v.id).and_then(|x| x.workspace_id);
        }
    }
    let job = Config::load().backups.get(idx).cloned().ok_or_else(|| anyhow!("backup removed"))?;
    if job.root_id.is_some() {
        return Ok((Dest::Vault(Arc::new(v)), job));
    }
    let dest = job.vault_dest.clone().unwrap_or_else(|| default_vault_dest(&job.name));
    let mut folders: HashMap<(Option<i64>, String), i64> = HashMap::new();
    for e in api.vault_index(v.id).await? {
        if e.is_folder() && e.deleted_at.is_none() {
            if let Ok(n) = v.keys.decrypt_name(&e.name) {
                folders.insert((e.parent_id, n.to_lowercase()), e.id);
            }
        }
    }
    let mut parent: Option<i64> = None;
    for seg in dest.split('/').map(str::trim).filter(|s| !s.is_empty()) {
        let id = match folders.get(&(parent, seg.to_lowercase())) {
            Some(id) => *id,
            None => api.create_folder(&v.keys.encrypt_name(seg)?, parent, Some(v.id)).await?.id,
        };
        parent = Some(id);
    }
    let root = parent.ok_or_else(|| anyhow!("empty Vault destination"))?;
    info!("encrypted backup of {} goes to Vault/{dest} (folder {root})", job.path.display());
    let mut c = Config::load();
    let mut out = job.clone();
    if let Some(j) = c.backups.iter_mut().find(|j| key(&j.path) == key(&job.path)) {
        j.root_id = Some(root);
        j.vault_dest = Some(dest);
        out = j.clone();
    }
    c.save()?;
    Ok((Dest::Vault(Arc::new(v)), out))
}

/// One backup run of one folder.
async fn run_job(api: &Arc<Client>, idx: usize) -> Result<()> {
    let Some(job) = Config::load().backups.get(idx).cloned() else { return Ok(()) };
    if job.paused {
        return Ok(());
    }
    if !job.path.is_dir() {
        // a USB drive that isn't plugged in, a network share that's offline: wait for it
        set_status(&job.path, |s| {
            s.state = "waiting".into();
            s.last_error = Some("Waiting for the folder (drive not connected, or the folder was moved).".into());
        });
        return Ok(());
    }
    set_status(&job.path, |s| {
        s.state = "scanning".into();
        s.last_error = None;
    });
    let (dest, job) = if job.encrypted {
        ensure_vault_dest(api, idx).await?
    } else {
        let (device, job) = ensure_remote(api, idx).await?;
        (Dest::Device { device, backup: job.remote_id.unwrap() }, job)
    };
    let root = job.root_id.ok_or_else(|| anyhow!("backup folder on Drime unknown"))?;
    let device_backup = if let Dest::Device { backup, .. } = &dest { Some(*backup) } else { None };
    let jp = job.path.clone();
    let ex = job.exclusions.clone();
    let (files, folders, online_only) = tokio::task::spawn_blocking(move || scan(&jp, &ex)).await?;
    let mut state = load_state(&job);
    let todo: Vec<LocalFile> = files.iter().filter(|f| state.files.get(&f.rel).is_none_or(|s| s.0 != f.size || s.1 != f.mtime)).map(|f| LocalFile { rel: f.rel.clone(), abs: f.abs.clone(), size: f.size, mtime: f.mtime }).collect();
    let total_bytes: u64 = files.iter().map(|f| f.size).sum();
    let (todo_files, todo_bytes) = (todo.len() as u64, todo.iter().map(|f| f.size).sum::<u64>());
    info!("backup {}: {} files ({} to upload, {} MiB), {online_only} online-only skipped", job.path.display(), files.len(), todo_files, todo_bytes >> 20);
    set_status(&job.path, |s| {
        s.state = if todo_files > 0 { "uploading".into() } else { "idle".into() };
        s.files = files.len() as u64;
        s.bytes = total_bytes;
        s.todo_files = todo_files;
        s.todo_bytes = todo_bytes;
        s.done_files = 0;
        s.done_bytes = 0;
        s.failed = 0;
    });
    if let Some(backup) = device_backup {
        let _ = api.update_device_backup(backup, serde_json::json!({ "status": "uploading", "motorPhase": "uploading", "queuedCount": todo_files,
            "fileCount": files.len(), "folderCount": folders, "totalSize": total_bytes })).await;
    }

    // folders first (parents before children), cached by path
    let mut need: Vec<String> = todo.iter().filter_map(|f| f.rel.rsplit_once('/').map(|(d, _)| d.to_string())).collect();
    need.sort();
    need.dedup();
    for dir in need {
        let mut acc = String::new();
        for seg in dir.split('/') {
            let parent = if acc.is_empty() { root } else { state.folders[&acc] };
            acc = if acc.is_empty() { seg.to_string() } else { format!("{acc}/{seg}") };
            if !state.folders.contains_key(&acc) {
                let id = dest.create_folder(api, seg, parent, &acc).await.with_context(|| format!("creating folder {acc}"))?;
                state.folders.insert(acc.clone(), id);
            }
        }
    }
    save_state(&job, &state);
    use futures_util::stream::{self, StreamExt};
    let known: HashMap<String, i64> = state.files.iter().map(|(k, v)| (k.clone(), v.2)).collect();
    let jobs = todo.into_iter().map(|f| {
        let api = api.clone();
        let dest = dest.clone();
        let old = known.get(&f.rel).copied();
        let folder = f.rel.rsplit_once('/').map(|(d, _)| state.folders[d]).unwrap_or(root);
        let jp = job.path.clone();
        async move {
            let r: Result<i64> = async {
                // paused/removed meanwhile: stop uploading
                let live = Config::load().backups.iter().find(|j| key(&j.path) == key(&jp)).map(|j| !j.paused).unwrap_or(false);
                if !live {
                    bail!("stopped");
                }
                let (abs, size) = (f.abs.clone(), f.size);
                let data = tokio::task::spawn_blocking(move || read_file(&abs, size)).await??;
                let mtime_ms = ((f.mtime as i64) - 116_444_736_000_000_000) / 10_000;
                // changed files become a new version of the same entry
                dest.upload(&api, folder, &f.rel, data, mtime_ms, old).await
            }
            .await;
            (f, r)
        }
    });
    let mut results = stream::iter(jobs).buffer_unordered(PARALLEL);
    let mut since_save = 0;
    let mut stopped = false;
    while let Some((f, r)) = results.next().await {
        match r {
            Ok(id) => {
                state.files.insert(f.rel.clone(), (f.size, f.mtime, id));
                set_status(&job.path, |s| {
                    s.done_files += 1;
                    s.done_bytes += f.size;
                });
                since_save += 1;
                if since_save >= 50 {
                    save_state(&job, &state);
                    since_save = 0;
                }
            }
            Err(e) if e.to_string() == "stopped" => stopped = true,
            Err(e) => {
                warn!("backup: {}: {e:#}", f.rel);
                set_status(&job.path, |s| {
                    s.failed += 1;
                    s.last_error = Some(format!("{}: {e:#}", f.rel));
                });
            }
        }
    }
    let now = now_ms();
    if !stopped {
        state.last_run = Some(now);
    }
    save_state(&job, &state);
    let failed = statuses().lock().get(&key(&job.path)).map(|s| s.failed).unwrap_or(0);
    set_status(&job.path, |s| {
        s.state = if stopped { "paused".into() } else if failed > 0 { "error".into() } else { "idle".into() };
        if !stopped {
            s.last_run = Some(now);
        }
    });
    if let Some(backup) = device_backup {
        if let Err(e) = api.update_device_backup(backup, serde_json::json!({ "status": if stopped { "paused" } else { "idle" }, "motorPhase": "idle",
            "queuedCount": 0, "uploadingCount": 0, "failedCount": failed, "fileCount": files.len(), "folderCount": folders, "totalSize": total_bytes,
            "lastScanAt": iso(now), "lastSuccessfulUploadAt": iso(now) })).await {
            warn!("backup: reporting the state to Drime failed: {e:#}");
        }
    }
    info!("backup {} done: {} uploaded, {failed} failed", job.path.display(), todo_files.saturating_sub(failed));
    if todo_files > 0 || failed > 0 {
        let done = statuses().lock().get(&key(&job.path)).map(|s| (s.done_files, s.done_bytes)).unwrap_or((0, 0));
        crate::history::log(crate::history::Record {
            ts: now as u64,
            kind: "backup".into(),
            path: format!("{} ({} files)", job.path.display(), done.0),
            vault: job.encrypted,
            bytes: done.1,
            error: (failed > 0).then(|| format!("{failed} files failed")),
        });
    }
    Ok(())
}

const VERIFY_EVERY_MS: i64 = 30 * 86_400_000;
const VERIFY_FILES: usize = 20;
const VERIFY_BYTES: u64 = 256 * 1024 * 1024;

fn sha(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).into()
}

/// Download a random sample of backed-up files that haven't changed here since their backup and
/// compare them byte for byte with the originals.
pub async fn verify(api: &Client, path: &Path) -> Result<Verify> {
    use rand::seq::SliceRandom;
    use std::os::windows::fs::MetadataExt;
    let job = Config::load().backups.into_iter().find(|j| key(&j.path) == key(path)).ok_or_else(|| anyhow!("{} is not backed up", path.display()))?;
    let mut state = load_state(&job);
    // only files still exactly as they were backed up
    let mut cands: Vec<(String, u64, i64)> = state
        .files
        .iter()
        .filter(|(rel, (size, mtime, _))| {
            std::fs::metadata(job.path.join(rel.replace('/', "\\"))).is_ok_and(|m| m.len() == *size && m.last_write_time() == *mtime)
        })
        .map(|(rel, (size, _, id))| (rel.clone(), *size, *id))
        .collect();
    cands.shuffle(&mut rand::thread_rng());
    let mut pick = vec![];
    let mut total = 0u64;
    for c in cands {
        if pick.len() >= VERIFY_FILES {
            break;
        }
        if total + c.1 <= VERIFY_BYTES || pick.is_empty() && c.1 <= VERIFY_BYTES {
            total += c.1;
            pick.push(c);
        }
    }
    // Vault backups: the per-file keys are in the Vault index
    let vault = if job.encrypted { crate::runner::load_vault() } else { None };
    if job.encrypted && vault.is_none() {
        bail!("Unlock the Vault to verify an encrypted backup.");
    }
    let keys: HashMap<i64, Option<String>> = match &vault {
        Some(v) => api.vault_index(v.id).await?.into_iter().map(|e| (e.id, e.wrapped_file_key)).collect(),
        None => HashMap::new(),
    };
    let mut res = Verify { ts: now_ms(), ..Default::default() };
    for (rel, size, id) in pick {
        let hash = base64::Engine::encode(&base64::engine::general_purpose::STANDARD_NO_PAD, format!("{id}|"));
        let remote: Result<Vec<u8>> = async {
            match &vault {
                Some(v) => {
                    let enc = api.download(&hash, None, true).await?;
                    let key = v.keys.file_key(keys.get(&id).cloned().flatten().as_deref())?;
                    let base = crate::crypto::parse_header(&enc)?;
                    crate::crypto::decrypt_blocks(&key, &base, 0, &enc[crate::crypto::HEADER_SIZE..])
                }
                None => Ok(api.download(&hash, None, false).await?.to_vec()),
            }
        }
        .await;
        let local = std::fs::read(job.path.join(rel.replace('/', "\\")));
        match (remote, local) {
            (Ok(r), Ok(l)) => {
                res.checked += 1;
                res.bytes += size;
                if r.len() != l.len() || sha(&r) != sha(&l) {
                    warn!("backup verify: {rel} differs on Drime");
                    res.mismatched.push(rel);
                }
            }
            (Err(e), _) => res.errors.push(format!("{rel}: {e:#}")),
            (_, Err(e)) => res.errors.push(format!("{rel}: {e}")),
        }
    }
    info!("backup verify {}: {} files ({} MiB) checked, {} differ, {} errors", job.path.display(), res.checked, res.bytes >> 20, res.mismatched.len(), res.errors.len());
    crate::history::log(crate::history::Record {
        ts: res.ts as u64,
        kind: "verify".into(),
        path: format!("{} ({} files checked)", job.path.display(), res.checked),
        vault: job.encrypted,
        bytes: res.bytes,
        error: (!res.mismatched.is_empty() || !res.errors.is_empty()).then(|| format!("{} differ, {} errors", res.mismatched.len(), res.errors.len())),
    });
    // changed copies get backed up again on the next run, as a new version of the same entry
    for m in &res.mismatched {
        if let Some(f) = state.files.get_mut(m) {
            f.0 = u64::MAX;
        }
    }
    state.last_verify = Some(res.clone());
    save_state(&job, &state);
    set_status(&job.path, |s| s.last_verify = Some(res.clone()));
    if !res.mismatched.is_empty() {
        set_status(&job.path, |s| {
            s.state = "error".into();
            s.last_error = Some(format!("Verification: {} backed-up file(s) differ from the originals; they are backed up again.", res.mismatched.len()));
        });
        run_now();
    }
    Ok(res)
}

/// Run all backups now and then; `run_now()` starts a run early.
pub async fn run_loop(api: Arc<Client>) {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return; // one loop per process (the sync session can restart)
    }
    tokio::time::sleep(Duration::from_secs(20)).await; // let the sync's initial listing go first
    loop {
        let cfg = Config::load();
        if !cfg.backups.is_empty() && !cfg.paused && crate::netpolicy::auto_paused().is_none() {
            if let Some(d) = cfg.device_id {
                let _ = api.device_heartbeat(d, env!("CARGO_PKG_VERSION")).await;
            }
            for i in 0..cfg.backups.len() {
                if let Some(j) = Config::load().backups.get(i).filter(|j| !j.paused && j.path.is_dir()) {
                    let st = load_state(j);
                    let due = st.last_run.is_some() && st.last_verify.as_ref().is_none_or(|v| now_ms() - v.ts > VERIFY_EVERY_MS);
                    if due {
                        if let Err(e) = verify(&api, &j.path).await {
                            warn!("backup verify: {e:#}");
                        }
                    }
                }
                if let Err(e) = run_job(&api, i).await {
                    warn!("backup: {e:#}");
                    if let Some(j) = Config::load().backups.get(i) {
                        set_status(&j.path, |s| {
                            s.state = "error".into();
                            s.last_error = Some(format!("{e:#}"));
                        });
                    }
                }
            }
        }
        // sleep until the next run, waking every minute to catch a drive that was plugged back in
        let until = std::time::Instant::now() + Duration::from_secs(Config::load().backup_interval.max(5) * 60);
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let woke = tokio::select! {
                _ = tokio::time::sleep(left.min(Duration::from_secs(60))) => false,
                _ = wake().notified() => true,
            };
            if woke {
                break;
            }
            let back = {
                let s = statuses().lock();
                Config::load().backups.iter().any(|j| !j.paused && j.path.is_dir() && s.get(&key(&j.path)).is_some_and(|st| st.state == "waiting"))
            };
            if back {
                info!("backup: a waiting folder is available again");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions() {
        let p = vec!["node_modules".to_string(), "*.iso".to_string(), "build/out".to_string()];
        assert!(excluded("src/node_modules/x.js", &p));
        assert!(excluded("disk.iso", &p));
        assert!(excluded("build/out/a.o", &p));
        assert!(!excluded("build/output.txt", &p));
        assert!(!excluded("docs/readme.md", &p));
        assert!(glob("~$*", "~$report.docx"));
        assert!(!glob("*.tmp", "tmp.txt"));
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(key(Path::new(r"C:\Users\x/Docs/")), key(Path::new(r"c:\users\X\docs")));
        assert_eq!(iso(1_795_127_883_102), "2026-11-19T22:38:03Z");
    }
}

/// Add a folder to back up (checked first). Returns its display name.
pub fn add(path: &Path, name: Option<String>) -> Result<String> {
    add_with(path, name, false)
}

/// Add a folder to back up, optionally end-to-end encrypted into the Vault.
pub fn add_with(path: &Path, name: Option<String>, encrypted: bool) -> Result<String> {
    if encrypted && crate::runner::load_vault().is_none() {
        bail!("Unlock the Vault first: encrypted backups go into your Vault.");
    }
    let path = crate::runner::normalize_root(path)?;
    let mut cfg = Config::load();
    check_new(&path, &cfg)?;
    let name = name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Backup".into()));
    cfg.backups.push(BackupJob { path, name: name.clone(), encrypted, ..Default::default() });
    cfg.save()?;
    run_now();
    Ok(name)
}

/// Stop backing up a folder. The copy on Drime stays (delete it on the web if wanted).
pub async fn remove(api: &Client, path: &Path) -> Result<()> {
    let mut cfg = Config::load();
    let Some(i) = cfg.backups.iter().position(|j| key(&j.path) == key(path)) else { bail!("{} is not backed up", path.display()) };
    let job = cfg.backups.remove(i);
    cfg.save()?;
    statuses().lock().remove(&key(path));
    if let Some(p) = state_path(&job) {
        let _ = std::fs::remove_file(p);
    }
    if let Some(id) = job.remote_id {
        let _ = api.update_device_backup(id, serde_json::json!({ "status": "stopped", "paused": true })).await;
    }
    Ok(())
}

pub fn set_paused(path: &Path, paused: bool) -> Result<()> {
    let mut cfg = Config::load();
    let j = cfg.backups.iter_mut().find(|j| key(&j.path) == key(path)).ok_or_else(|| anyhow!("{} is not backed up", path.display()))?;
    j.paused = paused;
    cfg.save()?;
    if !paused {
        run_now();
    }
    Ok(())
}

pub fn set_exclusions(path: &Path, exclusions: Vec<String>) -> Result<()> {
    let mut cfg = Config::load();
    let j = cfg.backups.iter_mut().find(|j| key(&j.path) == key(path)).ok_or_else(|| anyhow!("{} is not backed up", path.display()))?;
    j.exclusions = exclusions.into_iter().map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect();
    cfg.save()?;
    Ok(())
}

/// One run of every backup, now (CLI).
pub async fn run_once(api: Arc<Client>) -> Result<()> {
    for i in 0..Config::load().backups.len() {
        run_job(&api, i).await?;
    }
    Ok(())
}
