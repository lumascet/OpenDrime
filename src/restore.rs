//! Restore from Drime backups (any device, any app): list backups, browse their files, and
//! download files or folders into a folder on this PC. Existing files are never overwritten:
//! identical ones are skipped, different ones are restored next to them as "name (restored).ext".

use crate::{api::Client, config::Config};
use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::{info, warn};

const STEP: u64 = 64 * 1024 * 1024;

/// A file in a backup on Drime.
#[derive(Clone, Debug, Serialize)]
pub struct RemoteItem {
    pub id: i64,
    /// path inside the backed-up folder, '/'-separated
    pub rel: String,
    pub size: u64,
    /// last-modified time on the PC it came from (Unix ms)
    pub modified: Option<i64>,
}

/// A backup on Drime.
#[derive(Clone, Debug, Serialize)]
pub struct RemoteBackup {
    pub id: i64,
    pub name: String,
    pub device: String,
    pub this_pc: bool,
    pub local_path: String,
    pub files: u64,
    pub bytes: u64,
}

pub async fn remote_backups(api: &Client) -> Result<Vec<RemoteBackup>> {
    let me = Config::load().device_id;
    let mut out = vec![];
    for d in api.devices().await? {
        let dev = d["name"].as_str().unwrap_or("PC").to_string();
        let did = d["id"].as_i64();
        for b in d["backups"].as_array().cloned().unwrap_or_default() {
            let Some(id) = b["id"].as_i64() else { continue };
            out.push(RemoteBackup {
                id,
                name: b["name"].as_str().unwrap_or("Backup").to_string(),
                device: dev.clone(),
                this_pc: did.is_some() && did == me,
                local_path: b["local_path_label"].as_str().or(b["localPathLabel"].as_str()).unwrap_or("").to_string(),
                files: b["file_count"].as_u64().unwrap_or(0),
                bytes: b["total_size"].as_u64().unwrap_or(0),
            });
        }
    }
    Ok(out)
}

pub async fn inventory(api: &Client, backup: i64) -> Result<Vec<RemoteItem>> {
    let mut out = vec![];
    let mut cursor = 0i64;
    loop {
        let v = api.device_backup_inventory(backup, cursor).await?;
        for e in v["entries"].as_array().cloned().unwrap_or_default() {
            if e["type"].as_str() == Some("folder") {
                continue;
            }
            let Some(id) = e["id"].as_i64() else { continue };
            let rel = e["backupRelativePath"].as_str().filter(|s| !s.is_empty()).or(e["name"].as_str()).unwrap_or("").to_string();
            out.push(RemoteItem { id, rel, size: e["size"].as_u64().unwrap_or(0), modified: e["clientLastModified"].as_i64() });
        }
        let next = v["nextCursor"].as_i64().unwrap_or(cursor);
        if !v["hasMore"].as_bool().unwrap_or(false) || next == cursor {
            break;
        }
        cursor = next;
    }
    out.sort_by_key(|a| a.rel.to_lowercase());
    Ok(out)
}

/// A server-provided relative path made safe to join under a target folder: no "..", no
/// absolute paths or drive letters, no characters Windows can't use.
pub fn safe_rel(rel: &str) -> Option<PathBuf> {
    let mut p = PathBuf::new();
    for seg in rel.split(['/', '\\']) {
        let seg = seg.trim();
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return None;
        }
        let clean: String = seg.chars().map(|c| if "<>\"|?*".contains(c) || (c as u32) < 32 { '_' } else { c }).collect();
        let clean = clean.trim_end_matches(['.', ' ']).to_string();
        if clean.is_empty() {
            return None;
        }
        p.push(clean);
    }
    (!p.as_os_str().is_empty()).then_some(p)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RestoreStatus {
    pub running: bool,
    pub total_files: u64,
    pub total_bytes: u64,
    pub done_files: u64,
    pub done_bytes: u64,
    pub skipped: u64,
    pub kept_both: u64,
    pub failed: u64,
    pub current: String,
    pub target: String,
    pub error: Option<String>,
}

fn cell() -> &'static Mutex<RestoreStatus> {
    static S: OnceLock<Mutex<RestoreStatus>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(RestoreStatus::default()))
}

pub fn status() -> RestoreStatus {
    cell().lock().clone()
}

fn keep_both_name(p: &Path) -> PathBuf {
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut i = 1;
    loop {
        let n = if i == 1 { format!("{stem} (restored){ext}") } else { format!("{stem} (restored {i}){ext}") };
        let c = p.with_file_name(n);
        if !c.exists() {
            return c;
        }
        i += 1;
    }
}

#[derive(PartialEq)]
enum Outcome {
    Restored,
    Skipped,
    KeptBoth,
}

async fn restore_one(api: &Client, it: &RemoteItem, dest: &Path) -> Result<Outcome> {
    use std::os::windows::fs::MetadataExt;
    let mut dest = dest.to_path_buf();
    let mut outcome = Outcome::Restored;
    // same size, different time: download first and compare (edited files keep their first
    // upload's time on Drime)
    let mut compare_with: Option<PathBuf> = None;
    if let Ok(m) = std::fs::metadata(&dest) {
        let local_ms = (m.last_write_time() as i64 - 116_444_736_000_000_000) / 10_000;
        if m.len() == it.size && it.modified.is_some_and(|ms| (local_ms - ms).abs() < 2000) {
            return Ok(Outcome::Skipped);
        }
        if m.len() == it.size {
            compare_with = Some(dest.clone());
        }
        dest = keep_both_name(&dest);
        outcome = Outcome::KeptBoth;
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = dest.with_file_name(format!(".{}.{}.opendrime-restore", dest.file_name().unwrap_or_default().to_string_lossy(), it.id));
    let hash = base64::Engine::encode(&base64::engine::general_purpose::STANDARD_NO_PAD, format!("{}|", it.id));
    let r: Result<()> = async {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        if it.size <= STEP {
            f.write_all(&api.download(&hash, None, false).await?)?;
        } else {
            let mut a = 0;
            while a < it.size {
                let b = (a + STEP).min(it.size) - 1;
                let chunk = api.download(&hash, Some((a, b)), false).await?;
                if chunk.is_empty() {
                    bail!("empty range {a}-{b}");
                }
                f.write_all(&chunk)?;
                a += chunk.len() as u64;
                cell().lock().done_bytes += chunk.len() as u64;
            }
        }
        let len = f.metadata()?.len();
        if len != it.size {
            bail!("got {len} bytes, expected {}", it.size);
        }
        if let Some(ms) = it.modified {
            let _ = f.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64));
        }
        Ok(())
    }
    .await;
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Some(existing) = compare_with {
        if same_content(&existing, &tmp).unwrap_or(false) {
            let _ = std::fs::remove_file(&tmp);
            return Ok(Outcome::Skipped);
        }
    }
    std::fs::rename(&tmp, &dest)?;
    Ok(outcome)
}

fn same_content(a: &Path, b: &Path) -> Result<bool> {
    use std::io::Read;
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let na = fa.read(&mut ba)?;
        let mut nb = 0;
        while nb < na {
            let n = fb.read(&mut bb[nb..na])?;
            if n == 0 {
                return Ok(false);
            }
            nb += n;
        }
        if na == 0 {
            return Ok(fb.read(&mut bb[..1])? == 0);
        }
        if ba[..na] != bb[..na] {
            return Ok(false);
        }
    }
}

/// Restore files of a backup into `target`. `only`: rel paths of files or folders (empty = all).
pub async fn restore(api: Arc<Client>, backup: i64, only: Vec<String>, target: PathBuf) -> Result<RestoreStatus> {
    {
        let mut s = cell().lock();
        if s.running {
            bail!("A restore is already running.");
        }
        *s = RestoreStatus { running: true, target: target.to_string_lossy().to_string(), ..Default::default() };
    }
    let r: Result<()> = async {
        let all = inventory(&api, backup).await?;
        let only: HashSet<String> = only.iter().map(|o| o.trim_matches('/').to_lowercase()).filter(|o| !o.is_empty()).collect();
        let picked: Vec<RemoteItem> = all.into_iter().filter(|it| only.is_empty() || chosen(&it.rel, &only)).collect();
        {
            let mut s = cell().lock();
            s.total_files = picked.len() as u64;
            s.total_bytes = picked.iter().map(|i| i.size).sum();
        }
        std::fs::create_dir_all(&target)?;
        use futures_util::stream::{self, StreamExt};
        // items that land on the same local path (names differing only in case, or in characters
        // Windows can't use) are restored one after another, so the later ones are kept next to
        // the first instead of racing it
        let mut groups: Vec<Vec<RemoteItem>> = vec![];
        let mut at: HashMap<String, usize> = HashMap::new();
        for it in picked {
            let k = safe_rel(&it.rel).map(|r| r.to_string_lossy().to_lowercase()).unwrap_or_else(|| format!("<unsafe {}>", it.id));
            match at.get(&k) {
                Some(&i) => groups[i].push(it),
                None => {
                    at.insert(k, groups.len());
                    groups.push(vec![it]);
                }
            }
        }
        let jobs = groups.into_iter().map(|group| {
            let api = api.clone();
            let target = target.clone();
            async move {
                let mut done = vec![];
                for it in group {
                    let r = match safe_rel(&it.rel) {
                        None => Err(anyhow!("unsafe path {:?} skipped", it.rel)),
                        Some(rel) => {
                            cell().lock().current = it.rel.clone();
                            restore_one(&api, &it, &target.join(rel)).await
                        }
                    };
                    done.push((it, r));
                }
                stream::iter(done)
            }
        });
        let mut st = stream::iter(jobs).buffer_unordered(6).flatten();
        while let Some((it, r)) = st.next().await {
            let mut s = cell().lock();
            s.done_files += 1;
            match r {
                Ok(o) => {
                    if it.size <= STEP || o == Outcome::Skipped {
                        s.done_bytes += it.size;
                    }
                    match o {
                        Outcome::Skipped => s.skipped += 1,
                        Outcome::KeptBoth => s.kept_both += 1,
                        Outcome::Restored => {}
                    }
                }
                Err(e) => {
                    warn!("restore {}: {e:#}", it.rel);
                    s.failed += 1;
                    s.error = Some(format!("{}: {e:#}", it.rel));
                }
            }
        }
        Ok(())
    }
    .await;
    let mut s = cell().lock();
    s.running = false;
    s.current.clear();
    if let Err(e) = r {
        s.error = Some(format!("{e:#}"));
    }
    info!("restore of backup {backup} into {}: {} files, {} skipped, {} kept both, {} failed", s.target, s.done_files, s.skipped, s.kept_both, s.failed);
    crate::history::log(crate::history::Record {
        ts: crate::events::now_ms(),
        kind: "restore".into(),
        path: format!("{} ({} files)", s.target, s.done_files),
        vault: false,
        bytes: s.done_bytes,
        error: s.error.clone(),
    });
    Ok(s.clone())
}

/// Is `rel` (or a folder above it) among the chosen paths (lowercase, '/'-separated)?
fn chosen(rel: &str, only: &HashSet<String>) -> bool {
    let r = rel.trim_matches('/').to_lowercase();
    let mut p = r.as_str();
    loop {
        if only.contains(p) {
            return true;
        }
        match p.rsplit_once('/') {
            Some((up, _)) => p = up,
            None => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choosing_folders_and_files() {
        let only: HashSet<String> = ["docs", "a/b.txt"].map(String::from).into_iter().collect();
        assert!(chosen("docs/x/y.pdf", &only));
        assert!(chosen("Docs/z.txt", &only));
        assert!(chosen("a/b.txt", &only));
        assert!(!chosen("a/bc.txt", &only));
        assert!(!chosen("docsx/y", &only));
        assert!(!chosen("other", &only));
    }
    #[test]
    fn safe_paths() {
        assert_eq!(safe_rel("a/b/c.txt"), Some(PathBuf::from("a").join("b").join("c.txt")));
        assert_eq!(safe_rel("../evil.txt"), None);
        assert_eq!(safe_rel("a/../../x"), None);
        assert_eq!(safe_rel("C:/Windows/x"), None);
        assert_eq!(safe_rel("/abs/x"), Some(PathBuf::from("abs").join("x")));
        assert_eq!(safe_rel("q?.txt"), Some(PathBuf::from("q_.txt")));
        assert_eq!(safe_rel(""), None);
    }
}
