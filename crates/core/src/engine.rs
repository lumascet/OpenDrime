//! Sync engine: remote index -> placeholders, hydration, local changes -> Drime.
//!
//! Layout under the sync root:
//!   <root>\Drive\...   the Drime drive (workspace 0)
//!   <root>\Vault\...   the encrypted vault (only while unlocked)
//!
//! Placeholder identity = "d:<entry id>" or "v:<entry id>" (UTF-8).

use crate::api::{Client, Entry};
use crate::cf;
use crate::crypto::{self, VaultKeys};
use crate::events::{Bus, Kind, Status};
use std::sync::atomic::{AtomicBool, Ordering};
use anyhow::{anyhow, bail, Result};
use crate::upload::Data;
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::runtime::Handle;
use tracing::{debug, error, info, warn};
use windows::Win32::Storage::CloudFilters::*;

pub const DRIVE_DIR: &str = "Drive";
pub const VAULT_DIR: &str = "Vault";

/// A full listing at least this often, even when Drime's change feeds report nothing (safety net)
const FULL_EVERY: Duration = Duration::from_secs(30 * 60);
/// state.json is saved at most this often between full listings
const STATE_SAVE_EVERY: Duration = Duration::from_secs(30);
/// Pages of Drime's change feed read per check (500 events each) before a full listing is cheaper
const CHANGE_PAGES: usize = 20;

/// Where Drime's change feeds stood at the last full listing: the next checks only ask what changed
/// since then, and the full listing runs only when something did.
#[derive(Clone, Debug)]
struct ChangeMarks {
    /// Drive: the sync/tree listing's sn (the change feed's position)
    drive_sn: Option<i64>,
    /// Vault: the time to ask for changes from (ISO-8601 UTC)
    vault_since: Option<String>,
    /// when the last full listing was applied
    full_at: Instant,
}

const HYDRATE_WINDOW: u64 = 8 * 1024 * 1024;
/// fetched beyond what Windows asked for, so sequential reads keep every connection busy
const READ_AHEAD: u64 = 256 * 1024 * 1024;
/// files up to this size download whole through a batch manifest (no per-file download call)
const MANIFEST_MAX: u64 = 8 * 1024 * 1024;
/// how long a minted manifest token is reused
const MANIFEST_TTL: Duration = Duration::from_secs(600);
/// folder read burst detection: this many small-file opens in one folder within PREFETCH_WINDOW
const PREFETCH_TRIGGER: u32 = 3;
const PREFETCH_WINDOW: Duration = Duration::from_secs(3);
/// memory for prefetched small files, and how long they are kept
const PREFETCH_CAP: u64 = 256 * 1024 * 1024;
const PREFETCH_TTL: Duration = Duration::from_secs(120);
const PREFETCH_PARALLEL: usize = 32;
/// concurrent range requests per hydration
const HYDRATE_PARALLEL: usize = 24; // overnight sweep 2026-11-19: 24 x 8 MiB best (median 685, max 789 Mbit/s)

/// Range downloads in flight for the whole process. Drime's storage collapses with too many at
/// once and serves many files better than many ranges of one file (measured: 8 files x 4 = 654
/// Mbit/s, 4 x 8 = 564, 4 x 12 = 55, 1 x 24 = 500-640), so all hydrations (all files, all engines,
/// Drive and Vault) share DL_TOTAL, and each file gets a fair part of it (see file_share()).
// 24 in total: repeated back-to-back runs (4 x 6, 8 x 3) beat 32 (4 x 8, 8 x 4) on average and
// never collapsed
const DL_TOTAL: usize = 24;

fn dl_slots() -> Arc<tokio::sync::Semaphore> {
    static S: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    S.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(DL_TOTAL))).clone()
}

/// Files being hydrated right now (for the per-file share).
static DL_FILES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Range requests one file may have in flight: everything a single file can use well (24), or an
/// even part of the total when several files download at once (at least 3).
fn file_share() -> usize {
    let n = DL_FILES.load(Ordering::Relaxed).max(1);
    (DL_TOTAL / n).clamp(3, HYDRATE_PARALLEL)
}

/// Counts a file as downloading while alive.
struct DlFile;
impl DlFile {
    fn start() -> Self {
        DL_FILES.fetch_add(1, Ordering::Relaxed);
        DlFile
    }
}
impl Drop for DlFile {
    fn drop(&mut self) {
        DL_FILES.fetch_sub(1, Ordering::Relaxed);
    }
}
/// local changes (mostly small uploads) processed at once
// 2026-11-19 bench: 64 KiB uploads 13 -> 33 files/s at 8 -> 32. 2026-11-22: a vault upload is 4 API
// calls + 1 S3 PUT in a row. 2026-11-24: small vault files share batch requests, so many can be under
// way at once; the API client limits the requests themselves (API_IN_FLIGHT, ENTRIES_IN_FLIGHT)
const LOCAL_PARALLEL: usize = 192;
/// files above this take their share of the upload memory (see upload.rs); above
/// SMALL_UPLOAD_MAX they are sent piece by piece from the disk
const BIG_UPLOAD: u64 = 1024 * 1024;
/// more unknown local items than this in one refresh holds uploads (see reconcile)
const UNKNOWN_BRAKE: usize = 25;
/// more items deleted locally while the app was closed than this: don't delete them on Drime
const OFFLINE_DELETE_BRAKE: usize = 25;
const STORAGE_URL_TTL: Duration = Duration::from_secs(20);
const ALIGN: u64 = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Area {
    Drive,
    Vault,
}

impl Area {
    fn prefix(self) -> &'static str {
        match self {
            Area::Drive => "d",
            Area::Vault => "v",
        }
    }
    fn dir(self) -> &'static str {
        match self {
            Area::Drive => DRIVE_DIR,
            Area::Vault => VAULT_DIR,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Id {
    pub area: Area,
    pub id: i64,
}

impl Id {
    pub fn encode(&self) -> Vec<u8> {
        format!("{}:{}", self.area.prefix(), self.id).into_bytes()
    }
    pub fn decode(b: &[u8]) -> Option<Id> {
        let s = std::str::from_utf8(b).ok()?;
        let (p, n) = s.split_once(':')?;
        let area = match p {
            "d" => Area::Drive,
            "v" => Area::Vault,
            _ => return None,
        };
        Some(Id { area, id: n.parse().ok()? })
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub entry: Entry,
    /// plaintext name (decrypted for vault entries)
    pub name: String,
    /// path relative to the sync root, e.g. "Drive\\a\\b.txt"
    pub rel: PathBuf,
    /// plaintext size
    pub size: u64,
    /// local last-write time (FILETIME) right after we uploaded this file; None if it came from Drime
    pub synced_mtime: Option<i64>,
}

#[derive(Default)]
pub struct Index {
    pub nodes: HashMap<Id, Node>,
    pub by_path: HashMap<String, Id>,
    /// counts the changes made to it, so a save can tell whether state.json is behind
    pub changes: u64,
}

/// When to try again what couldn't be applied here `n` times in a row: 1, 2, 4 ... 30 minutes.
fn retry_after(n: u32) -> Duration {
    Duration::from_secs(60 << n.min(5)).min(FULL_EVERY)
}

/// A folder with something in it.
fn holds_items(p: &Path) -> bool {
    std::fs::read_dir(p).is_ok_and(|mut d| d.next().is_some())
}

fn key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

impl Index {
    fn insert(&mut self, id: Id, n: Node) {
        self.changes += 1;
        self.by_path.insert(key(&n.rel), id);
        self.nodes.insert(id, n);
    }

    /// Re-root a node (and its subtree) after a local rename/move.
    fn move_node(&mut self, id: Id, new_rel: PathBuf, new_name: String, new_parent: Option<i64>) {
        let Some(old) = self.nodes.get(&id).map(|n| n.rel.clone()) else { return };
        self.changes += 1;
        let affected: Vec<Id> = self
            .nodes
            .iter()
            .filter(|(i, n)| i.area == id.area && (n.rel == old || n.rel.starts_with(&old)))
            .map(|(i, _)| *i)
            .collect();
        for i in affected {
            let n = self.nodes.get_mut(&i).unwrap();
            self.by_path.remove(&key(&n.rel));
            let suffix = n.rel.strip_prefix(&old).unwrap().to_path_buf();
            n.rel = if suffix.as_os_str().is_empty() { new_rel.clone() } else { new_rel.join(suffix) };
            if i == id {
                n.name = new_name.clone();
                n.entry.parent_id = new_parent;
            }
            self.by_path.insert(key(&n.rel), i);
        }
    }

    fn remove_subtree(&mut self, id: Id) {
        let Some(old) = self.nodes.get(&id).map(|n| n.rel.clone()) else { return };
        self.changes += 1;
        let gone: Vec<Id> = self
            .nodes
            .iter()
            .filter(|(i, n)| i.area == id.area && (n.rel == old || n.rel.starts_with(&old)))
            .map(|(i, _)| *i)
            .collect();
        for i in gone {
            if let Some(n) = self.nodes.remove(&i) {
                self.by_path.remove(&key(&n.rel));
            }
        }
    }
}

pub struct VaultCtx {
    pub id: i64,
    pub keys: VaultKeys,
    /// the vault's workspace (filled from vault/list at start)
    pub workspace: Option<i64>,
}

pub struct Engine {
    pub root: PathBuf,
    pub config: parking_lot::RwLock<crate::config::Config>,
    pub bus: Bus,
    pub paused: AtomicBool,
    stopping: AtomicBool,
    /// large files uploading in their own tasks, next to the rounds and refreshes (path keys)
    uploading: Mutex<HashSet<String>>,
    /// a refresh left one of those alone / Drime has to be listed again because of that
    skipped: AtomicBool,
    relist: AtomicBool,
    /// something couldn't be applied here (a file open in a program, for example), and how often in a
    /// row that happened / when to list again because of it: the change feed won't report it again
    unapplied: AtomicBool,
    retry: Mutex<(u32, Option<Instant>)>,
    /// the first listing after the start while it is held (hold_if_vanished): files can still be opened
    held_listing: Mutex<Option<Index>>,
    /// set once the first remote listing has been applied
    pub indexed: AtomicBool,
    /// (bytes stored on this PC, bytes synced in total, last successful refresh ms)
    pub storage: Mutex<(u64, u64, u64)>,
    /// account-wide (used, plan) bytes from Drime
    pub account: Mutex<(u64, u64)>,
    /// change-feed positions of the last applied full listing (None: list everything next time)
    marks: Mutex<Option<ChangeMarks>>,
    /// change-feed positions taken by the listing under way, applied with it
    listing_marks: Mutex<(Option<i64>, Option<String>)>,
    /// the index's change count as of the last save of state.json, and when that was
    saved: Mutex<(u64, Instant)>,
    pub api: Client,
    pub rt: Handle,
    pub index: Mutex<Index>,
    pub vault: Option<VaultCtx>,
    /// base nonces of vault files, cached per entry id
    nonces: Mutex<HashMap<(i64, String), [u8; crypto::NONCE_SIZE]>>,
    /// paths of all items as of the last successful refresh (state.json), used once after a start
    /// to tell renames/deletes made while the app was closed from changes made on Drime
    last_known: Mutex<Option<HashMap<Id, String>>>,
    /// post-upload fingerprints (size, local last-write time) from the last run, so a restart
    /// still tells an edit from a rename or an attribute change
    saved_fp: Mutex<HashMap<Id, (u64, i64)>>,
    /// files that have content here: which content (Entry::content_tag) it is, set when it was
    /// downloaded or uploaded. Drime showing another one at the same size is an edit made there.
    content_tags: Mutex<HashMap<Id, String>>,
    /// Vault files whose content Drime lost, being uploaded again from the copy here
    repairs: Mutex<HashSet<Id>>,
    /// entries that came to their current path in the latest refresh (moved or created on
    /// Drime). A local file at such a path is a name clash, not a new version of that entry.
    arrived: Mutex<HashSet<Id>>,
    /// items this app uploaded/created recently, with when. A refresh whose tree doesn't have one
    /// of them must not delete it here (see reconcile)
    recent_uploads: Mutex<HashMap<Id, Instant>>,
    /// listings that are held because too much is missing from them
    loss_holds: Mutex<HashMap<Area, LossHold>>,
    big_deletes: Mutex<DeleteWatch>,
    /// (size, local mtime after our upload, Drime mtime) of every file in the previous index: tells
    /// a real local edit from Windows merely clearing the in-sync flag (renames, attributes)
    prev_files: Mutex<HashMap<Id, (u64, Option<i64>, i64)>>,
    /// downloads in flight per (entry, content version, 8 MiB window): overlapping hydration
    /// requests share one download instead of fetching the same bytes twice
    windows: Mutex<HashMap<(i64, String, u64), SharedWindow>>,
    /// batch download manifests: drive hash -> (token, member index, minted at)
    manifests: Mutex<HashMap<String, (String, u64, Instant)>>,
    /// prefetched small-file contents: prefetch_key -> (bytes, fetched at); and recent opens per folder
    prefetched: Mutex<HashMap<String, (Bytes, Instant)>>,
    folder_reads: Mutex<HashMap<Option<i64>, (u32, Instant, bool)>>,
    /// one mint at a time per folder, so a burst of sibling opens mints once
    mint_locks: Mutex<HashMap<Option<i64>, Arc<tokio::sync::Mutex<()>>>>,
    /// resolved storage URLs per (entry id, encrypted), with the time they were resolved
    storage_urls: Mutex<HashMap<(i64, bool, String), (Option<String>, Instant)>>,
    /// local paths waiting for upload processing, with the time they were last touched
    pending: Mutex<HashMap<PathBuf, Instant>>,
    /// local changes taken from `pending` and not finished yet (queued in or running in a batch)
    batch_left: std::sync::atomic::AtomicUsize,
    /// paths whose processing failed: (consecutive failures, not before) — no endless retry loops
    failures: Mutex<HashMap<PathBuf, (u32, Instant)>>,
    /// paths the watcher (or we) queued recently: new local items under these are expected
    /// uploads, not a reset folder (the unknown-items brake ignores them)
    queued_recently: Mutex<HashMap<PathBuf, Instant>>,
    /// folders that received uploads in the current round: re-indexed by Windows Search when the
    /// round ends (Explorer otherwise keeps showing "sync pending" on them)
    touched_dirs: Mutex<HashSet<PathBuf>>,
    /// when the unknown-items brake last reported (at most once an hour)
    brake_noted: Mutex<Option<Instant>>,
    /// entries this PC doesn't show where Drime's list has them (placeholder not created, remote
    /// move not applied): never saved as known, so a later start can't take the difference for a
    /// change made here while OpenDrime was closed and push it back to Drime
    no_placeholder: Mutex<HashSet<Id>>,
    /// moves made here while OpenDrime was closed that Drime couldn't take yet (the target folder
    /// was new and not uploaded): retried before the next refresh is applied, never reverted
    pending_moves: Mutex<HashMap<Id, (PathBuf, Instant)>>,
    /// serialises reconcile / local processing
    work: tokio::sync::Mutex<()>,
}

/// Every engine of this process (the personal drive + synced team workspaces), by sync root.
/// cfapi callbacks find theirs by path; a restarted session replaces its old engine.
static ENGINES: parking_lot::RwLock<Vec<Arc<Engine>>> = parking_lot::RwLock::new(Vec::new());

fn register_engine(e: Arc<Engine>) {
    let mut v = ENGINES.write();
    v.retain(|x| !x.root.as_os_str().eq_ignore_ascii_case(e.root.as_os_str()));
    v.push(e);
}

/// The engine whose sync root contains `path`.
pub fn engine_for(path: &Path) -> Option<Arc<Engine>> {
    let p = path.to_string_lossy().to_lowercase();
    ENGINES
        .read()
        .iter()
        .filter(|e| {
            let r = e.root.to_string_lossy().to_lowercase();
            p == r || p.starts_with(&format!("{r}\\"))
        })
        .max_by_key(|e| e.root.as_os_str().len())
        .cloned()
}

fn invalid_name(n: &str) -> bool {
    n.is_empty()
        || n == "."
        || n == ".."
        || n.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32)
        || n.ends_with('.')
        || n.ends_with(' ')
        || n.encode_utf16().count() > 255
        || {
            let stem = n.split('.').next().unwrap_or("").to_ascii_uppercase();
            matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit())
        }
}

pub fn ignored(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l.starts_with("~$") || l.starts_with(".~lock") || l.ends_with(".tmp") || l.ends_with(".partial") || l.ends_with(".crdownload")
        || l == "desktop.ini" || l == "thumbs.db" || l == ".ds_store"
}

impl Engine {
    pub fn new(root: PathBuf, api: Client, vault: Option<VaultCtx>, config: crate::config::Config) -> Arc<Engine> {
        let e = Arc::new(Engine {
            root,
            paused: AtomicBool::new(config.paused),
            stopping: AtomicBool::new(false),
            uploading: Mutex::new(HashSet::new()),
            skipped: AtomicBool::new(false),
            relist: AtomicBool::new(false),
            unapplied: AtomicBool::new(false),
            retry: Mutex::new((0, None)),
            held_listing: Mutex::new(None),
            config: parking_lot::RwLock::new(config),
            bus: Bus::default(),
            indexed: AtomicBool::new(false),
            storage: Mutex::new((0, 0, 0)),
            account: Mutex::new((0, 0)),
            marks: Mutex::new(None),
            listing_marks: Mutex::new((None, None)),
            saved: Mutex::new((0, Instant::now())),
            api,
            rt: Handle::current(),
            index: Mutex::new(Index::default()),
            vault,
            nonces: Mutex::new(HashMap::new()),
            storage_urls: Mutex::new(HashMap::new()),
            manifests: Mutex::new(HashMap::new()),
            windows: Mutex::new(HashMap::new()),
            last_known: Mutex::new(None),
            saved_fp: Mutex::new(HashMap::new()),
            content_tags: Mutex::new(HashMap::new()),
            repairs: Mutex::new(HashSet::new()),
            arrived: Mutex::new(HashSet::new()),
            recent_uploads: Mutex::new(HashMap::new()),
            loss_holds: Mutex::new(HashMap::new()),
            no_placeholder: Mutex::new(HashSet::new()),
            pending_moves: Mutex::new(HashMap::new()),
            big_deletes: Mutex::new(DeleteWatch::default()),
            prev_files: Mutex::new(HashMap::new()),
            prefetched: Mutex::new(HashMap::new()),
            folder_reads: Mutex::new(HashMap::new()),
            mint_locks: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            batch_left: std::sync::atomic::AtomicUsize::new(0),
            failures: Mutex::new(HashMap::new()),
            queued_recently: Mutex::new(HashMap::new()),
            touched_dirs: Mutex::new(HashSet::new()),
            brake_noted: Mutex::new(None),
            work: tokio::sync::Mutex::new(()),
        });
        *e.last_known.lock() = e.load_state();
        register_engine(e.clone());
        e
    }

    fn state_path(&self) -> Option<PathBuf> {
        let name = if self.api.workspace == 0 { "state.json".to_string() } else { format!("state-ws{}.json", self.api.workspace) };
        crate::auth::data_dir().ok().map(|d| d.join(name))
    }

    fn load_state(&self) -> Option<HashMap<Id, String>> {
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(self.state_path()?).ok()?).ok()?;
        if v["root"].as_str()? != self.root.to_string_lossy() {
            return None;
        }
        if let Some(t) = v["tags"].as_object() {
            *self.content_tags.lock() = t.iter().filter_map(|(k, x)| Some((Id::decode(k.as_bytes())?, x.as_str()?.to_string()))).collect();
        }
        if let Some(fp) = v["fp"].as_object() {
            *self.saved_fp.lock() = fp
                .iter()
                .filter_map(|(k, x)| Some((Id::decode(k.as_bytes())?, (x[0].as_u64()?, x[1].as_i64()?))))
                .collect();
        }
        let m = v["paths"].as_object()?;
        Some(m.iter().filter_map(|(k, p)| Some((Id::decode(k.as_bytes())?, p.as_str()?.to_string()))).collect())
    }

    fn save_state(&self) {
        let Some(p) = self.state_path() else { return };
        let idx = self.index.lock();
        let changes = idx.changes;
        let missing = self.no_placeholder.lock().clone();
        let paths: serde_json::Map<String, serde_json::Value> = idx
            .nodes
            .iter()
            .filter(|(id, _)| !missing.contains(id))
            .map(|(id, n)| (String::from_utf8_lossy(&id.encode()).to_string(), serde_json::Value::String(key(&n.rel))))
            .collect();
        let fp: serde_json::Map<String, serde_json::Value> = idx
            .nodes
            .iter()
            .filter_map(|(id, n)| n.synced_mtime.map(|m| (String::from_utf8_lossy(&id.encode()).to_string(), serde_json::json!([n.size, m]))))
            .collect();
        drop(idx);
        let tags: serde_json::Map<String, serde_json::Value> = self
            .content_tags
            .lock()
            .iter()
            .map(|(id, t)| (String::from_utf8_lossy(&id.encode()).to_string(), serde_json::Value::String(t.clone())))
            .collect();
        let doc = serde_json::json!({ "root": self.root.to_string_lossy(), "saved": crate::events::now_ms(), "paths": paths, "fp": fp, "tags": tags });
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec(&doc).unwrap_or_default()).is_ok() && std::fs::rename(&tmp, &p).is_ok() {
            *self.saved.lock() = (changes, Instant::now());
        }
    }

    /// Uploads, renames and deletes made here change the index between full listings: keep
    /// state.json up to date with them (at most every half minute), since after a restart it is what
    /// tells changes made here while OpenDrime was closed from changes made on Drime.
    fn save_state_if_behind(&self) {
        let changes = self.index.lock().changes;
        let (saved, at) = *self.saved.lock();
        if changes != saved && at.elapsed() >= STATE_SAVE_EVERY {
            self.save_state();
        }
    }

    fn rel_str(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().to_string()
    }

    fn is_vault_path(rel: &Path) -> bool {
        Self::area_of(rel) == Some(Area::Vault)
    }

    /// Local changes not uploaded yet: waiting for quiet, queued in the current batch or in flight.
    pub fn pending_count(&self) -> usize {
        self.pending.lock().len() + self.batch_left.load(Ordering::Relaxed) + self.uploading.lock().len()
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Relaxed);
        self.bus.set_status(if p { Status::Paused } else { Status::Syncing });
    }

    /// The session ends: uploads under way stop at their next piece (they start over next time).
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    fn gate(&self) -> crate::upload::Gate {
        use crate::upload::Gate;
        if self.stopping.load(Ordering::Relaxed) {
            Gate::Stop
        } else if self.paused.load(Ordering::Relaxed) {
            Gate::Wait
        } else {
            Gate::Go
        }
    }

    fn go_on(&self) -> Result<()> {
        if self.gate() == crate::upload::Gate::Stop {
            bail!("sync stopped");
        }
        Ok(())
    }

    /// Report how syncing goes. Work that was still running when the user paused ends later: that
    /// must not take "paused" away.
    fn report(&self, s: Status) {
        self.bus.set_status(if self.paused.load(Ordering::Relaxed) { Status::Paused } else { s });
        // paused in between
        if self.paused.load(Ordering::Relaxed) {
            self.bus.set_status(Status::Paused);
        }
    }

    /// Clean-up candidates from the index (no network): files with the same name and size in
    /// different places (likely copies), and large files nobody changed for a year.
    pub fn cleanup_report(&self) -> serde_json::Value {
        use std::collections::HashMap as Map;
        let year_ago = crate::events::now_ms() as i64 - 365 * 86_400_000;
        let idx = self.index.lock();
        let mut groups: Map<(u64, String), Vec<(Id, String, Option<String>)>> = Map::new();
        let mut old: Vec<(u64, Id, String, Option<String>)> = vec![];
        for (id, n) in idx.nodes.iter() {
            if n.entry.is_folder() || n.size < 1024 * 1024 {
                continue;
            }
            let rel = n.rel.to_string_lossy().to_string();
            groups.entry((n.size, n.name.to_lowercase())).or_default().push((*id, rel.clone(), n.entry.updated_at.clone()));
            let changed = crate::cf::filetime(n.entry.updated_at.as_deref());
            // FILETIME -> Unix ms
            let changed_ms = (changed - 116_444_736_000_000_000) / 10_000;
            if n.size >= 50 * 1024 * 1024 && changed > 0 && changed_ms < year_ago {
                old.push((n.size, *id, rel, n.entry.updated_at.clone()));
            }
        }
        let mut dups: Vec<(u64, serde_json::Value)> = groups
            .into_iter()
            .filter(|(_, v)| v.len() > 1)
            .map(|((size, _), v)| {
                let wasted = size * (v.len() as u64 - 1);
                let items: Vec<serde_json::Value> = v.iter().map(|(id, rel, up)| serde_json::json!({ "id": id.id, "vault": id.area == Area::Vault, "rel": rel, "updated": up })).collect();
                (wasted, serde_json::json!({ "size": size, "wasted": wasted, "items": items }))
            })
            .collect();
        dups.sort_by(|a, b| b.0.cmp(&a.0));
        old.sort_by(|a, b| b.0.cmp(&a.0));
        let wasted: u64 = dups.iter().map(|d| d.0).sum();
        serde_json::json!({
            "duplicates": dups.into_iter().take(60).map(|d| d.1).collect::<Vec<_>>(),
            "duplicate_bytes": wasted,
            "old": old.into_iter().take(60).map(|(size, id, rel, up)| serde_json::json!({ "id": id.id, "vault": id.area == Area::Vault, "rel": rel, "size": size, "updated": up })).collect::<Vec<_>>(),
        })
    }

    /// Synced bytes by top-level folder and by file category (from the index; no network).
    pub fn breakdown(&self) -> serde_json::Value {
        use std::collections::BTreeMap;
        let mut folders: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        let mut types: BTreeMap<&'static str, (u64, u64)> = BTreeMap::new();
        let mut largest: Vec<(u64, String)> = vec![];
        for (id, n) in self.index.lock().nodes.iter() {
            if n.entry.is_folder() {
                continue;
            }
            let parts: Vec<String> = n.rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
            let area = if id.area == Area::Vault { "Vault" } else { "Drive" };
            let top = if parts.len() > 2 { format!("{area} › {}", parts[1]) } else { format!("{area} › (top level)") };
            let f = folders.entry(top).or_default();
            f.0 += n.size;
            f.1 += 1;
            let t = types.entry(file_category(&n.name)).or_default();
            t.0 += n.size;
            t.1 += 1;
            largest.push((n.size, n.rel.to_string_lossy().to_string()));
        }
        largest.sort_by(|a, b| b.0.cmp(&a.0));
        largest.truncate(15);
        let mut f: Vec<_> = folders.into_iter().map(|(k, (b, n))| serde_json::json!({ "name": k, "bytes": b, "files": n })).collect();
        f.sort_by(|a, b| b["bytes"].as_u64().cmp(&a["bytes"].as_u64()));
        let mut t: Vec<_> = types.into_iter().map(|(k, (b, n))| serde_json::json!({ "name": k, "bytes": b, "files": n })).collect();
        t.sort_by(|a, b| b["bytes"].as_u64().cmp(&a["bytes"].as_u64()));
        let (account_used, account_total) = *self.account.lock();
        let synced: u64 = f.iter().filter_map(|x| x["bytes"].as_u64()).sum();
        serde_json::json!({
            "folders": f, "types": t,
            "largest": largest.into_iter().map(|(b, p)| serde_json::json!({ "path": p, "bytes": b })).collect::<Vec<_>>(),
            "synced_bytes": synced, "account_used": account_used, "account_total": account_total,
            "not_synced_bytes": account_used.saturating_sub(synced),
        })
    }

    /// All Vault files with their local paths.
    /// Upload a Vault file again from the copy here, because Drime lost its stored content. Only a
    /// copy that is complete here and is the version Drime lists (same content tag, same size,
    /// nothing changed here) is used. Returns its path, or why it can't be used.
    pub fn repair_from_here(&self, id: i64) -> std::result::Result<PathBuf, String> {
        let id = Id { area: Area::Vault, id };
        let n = self.index.lock().nodes.get(&id).cloned().ok_or("not listed any more")?;
        let abs = self.abs(&n.rel);
        let ph = cf::placeholder_info(&abs).ok().flatten().ok_or("no copy here")?;
        if Id::decode(&ph.identity) != Some(id) {
            return Err("no copy here".into());
        }
        if !ph.in_sync {
            return Err("changed here, it is uploaded anyway".into());
        }
        let attrs = cf::attributes(&abs).map_err(|e| format!("{e:#}"))?;
        if attrs & (cf::ATTR_RECALL_ON_DATA_ACCESS | cf::ATTR_OFFLINE) != 0 {
            return Err("only online here".into());
        }
        if std::fs::metadata(&abs).map(|m| m.len()).ok() != Some(n.size) {
            return Err("the copy here has another size".into());
        }
        match (self.content_tags.lock().get(&id), n.entry.content_tag()) {
            (Some(here), Some(there)) if here == there => {}
            _ => return Err("the copy here may be another version".into()),
        }
        if !self.repairs.lock().insert(id) {
            return Err("already being uploaded".into());
        }
        if let Err(e) = cf::folder_state_op(&abs, "notinsync") {
            self.repairs.lock().remove(&id);
            return Err(format!("{e:#}"));
        }
        info!("{}: Drime lost its content; uploading it again from this PC", n.rel.display());
        self.queue_local(abs);
        Ok(n.rel)
    }

    /// Still being uploaded again by repair_from_here.
    pub fn repairing(&self, id: i64) -> bool {
        self.repairs.lock().contains(&Id { area: Area::Vault, id })
    }

    pub fn vault_files(&self) -> Vec<(Entry, String)> {
        let idx = self.index.lock();
        idx.nodes.iter().filter(|(i, n)| i.area == Area::Vault && !n.entry.is_folder())
            .map(|(_, n)| (n.entry.clone(), n.rel.to_string_lossy().to_string())).collect()
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        let idx = self.index.lock();
        let folders = idx.nodes.values().filter(|n| n.entry.is_folder()).count();
        let vault_files = idx.nodes.iter().filter(|(i, n)| i.area == Area::Vault && !n.entry.is_folder()).count();
        (idx.nodes.len() - folders, folders, vault_files)
    }

    fn abs(&self, rel: &Path) -> PathBuf {
        self.root.join(rel)
    }

    fn rel_of(&self, abs: &Path) -> Option<PathBuf> {
        let r = abs.strip_prefix(&self.root).ok()?;
        Some(r.to_path_buf())
    }

    fn area_of(rel: &Path) -> Option<Area> {
        match rel.components().next()?.as_os_str().to_str()? {
            s if s.eq_ignore_ascii_case(DRIVE_DIR) => Some(Area::Drive),
            s if s.eq_ignore_ascii_case(VAULT_DIR) => Some(Area::Vault),
            _ => None,
        }
    }

    // ------------------------------------------------------------------ remote index

    async fn fetch_index(&self) -> Result<Index> {
        let mut idx = Index::default();
        // Drive and Vault are listed at the same time (the Vault list alone took ~2 minutes)
        let sync_drive = self.config.read().sync_drive;
        let drive = async {
            if !sync_drive {
                return Ok(None);
            }
            Ok::<_, anyhow::Error>(Some(self.api.sync_tree(self.api.workspace).await?))
        };
        // Vault changes from here on are asked for later; a few minutes of overlap only means entries
        // that are already known, and those are recognised as such
        let vault_since = crate::backup::iso(crate::events::now_ms() as i64 - 5 * 60 * 1000);
        let vault = async {
            match &self.vault {
                Some(v) => Ok::<_, anyhow::Error>(Some(self.api.vault_index(v.id).await?)),
                None => Ok(None),
            }
        };
        let (drive, vault) = tokio::try_join!(drive, vault)?;
        *self.listing_marks.lock() = (drive.as_ref().map(|(_, sn)| *sn).filter(|sn| *sn > 0), vault.as_ref().map(|_| vault_since));
        if let Some((drive, sn)) = drive {
            debug!("sync/tree: {} entries, sn {sn}", drive.len());
            self.add_area(&mut idx, Area::Drive, drive, |e| Ok((e.name.clone(), e.file_size)));
        }
        if let (Some(v), Some(mut entries)) = (&self.vault, vault) {
            debug!("vault index: {} entries", entries.len());
            // Known items that are missing now would be removed here as "deleted on Drime": look once
            // more, the paged list can skip entries while Drime's side changes.
            let missing: HashSet<i64> = {
                let now: HashSet<i64> = entries.iter().map(|e| e.id).collect();
                self.known_ids().into_iter().filter(|i| i.area == Area::Vault && !now.contains(&i.id)).map(|i| i.id).collect()
            };
            if !missing.is_empty() {
                let mut present: Vec<i64> = entries.iter().map(|e| e.id).collect();
                present.sort_unstable();
                let back = self.api.vault_still_there(v.id, &missing, &present).await?;
                if !back.is_empty() {
                    info!("{} of {} items missing from the Vault list are still on Drime", back.len(), missing.len());
                }
                entries.extend(back);
            }
            self.add_area(&mut idx, Area::Vault, entries, |e| {
                let name = v.keys.decrypt_name(&e.name)?;
                let size = if e.is_folder() { 0 } else { crypto::decrypted_size(e.file_size) };
                Ok((name, size))
            });
        }
        Ok(idx)
    }

    fn add_area(&self, idx: &mut Index, area: Area, entries: Vec<Entry>, plain: impl Fn(&Entry) -> Result<(String, u64)>) {
        let mut children: HashMap<Option<i64>, Vec<(Entry, String, u64)>> = HashMap::new();
        for e in entries {
            match plain(&e) {
                Ok((name, size)) => children.entry(e.parent_id).or_default().push((e, name, size)),
                Err(err) => warn!("{:?} entry {}: {err:#} (skipped)", area, e.id),
            }
        }
        // breadth-first from the area root
        // (parent id, local dir, the same dir with Drime's real names: exclusions and the
        // protection check match real names, never the "name (2)" shown locally for duplicates)
        let mut queue = vec![(None::<i64>, PathBuf::from(area.dir()), String::new())];
        while let Some((parent, dir, real_dir)) = queue.pop() {
            let Some(mut kids) = children.remove(&parent) else { continue };
            // duplicates (two devices, or an upload racing a refresh): the newest entry keeps the
            // name, older ones are shown as "name (2).ext" — never skipped, so no placeholder of
            // ours looks deleted
            kids.sort_by(|a, b| b.0.id.cmp(&a.0.id));
            let mut seen = HashSet::new();
            for (e, mut name, size) in kids {
                let real = if real_dir.is_empty() { name.clone() } else { format!("{real_dir}/{name}") };
                if seen.contains(&name.to_lowercase()) {
                    let (stem, ext) = match name.rsplit_once('.') {
                        Some((s, x)) if !s.is_empty() && !e.is_folder() => (s.to_string(), format!(".{x}")),
                        _ => (name.clone(), String::new()),
                    };
                    let mut i = 2;
                    while seen.contains(&format!("{stem} ({i}){ext}").to_lowercase()) {
                        i += 1;
                    }
                    debug!("duplicate name {name:?} in {} (entry {}) shown as \"{stem} ({i}){ext}\"", dir.display(), e.id);
                    name = format!("{stem} ({i}){ext}");
                }
                if invalid_name(&name) {
                    warn!("skipping {:?} entry {} with a name Windows can't use: {name:?}", area, e.id);
                    continue;
                }
                if !seen.insert(name.to_lowercase()) {
                    warn!("skipping duplicate name {name:?} in {} (entry {})", dir.display(), e.id);
                    continue;
                }
                let rel = dir.join(&name);
                if area == Area::Drive {
                    let drive_path = rel.strip_prefix(DRIVE_DIR).unwrap_or(&rel).to_string_lossy().replace('\\', "/");
                    let cfg = self.config.read();
                    if cfg.is_excluded(&real) || cfg.is_excluded(&drive_path) {
                        debug!("excluded: {real}");
                        continue;
                    }
                }
                if e.is_folder() {
                    queue.push((Some(e.id), rel.clone(), real));
                }
                idx.insert(Id { area, id: e.id }, Node { entry: e, name, rel, size, synced_mtime: None });
            }
        }
        let orphans: usize = children.values().map(Vec::len).sum();
        if orphans > 0 {
            debug!("{orphans} {:?} entries under folders that aren't listed (trash/shared), ignored", area);
        }
    }

    // ------------------------------------------------------------------ reconcile remote -> local

    pub async fn refresh(self: &Arc<Self>) -> Result<()> {
        if self.paused.load(Ordering::Relaxed) {
            self.bus.set_status(Status::Paused);
            return Ok(());
        }
        self.report(Status::Syncing);
        *self.listing_marks.lock() = (None, None);
        let r = self.refresh_inner().await;
        match &r {
            Ok(()) => {
                self.indexed.store(true, Ordering::Relaxed);
                self.held_listing.lock().take();
                {
                    let mut t = self.retry.lock();
                    *t = if self.unapplied.swap(false, Ordering::Relaxed) { (t.0 + 1, Some(Instant::now() + retry_after(t.0))) } else { (0, None) };
                }
                let (drive_sn, vault_since) = std::mem::take(&mut *self.listing_marks.lock());
                *self.marks.lock() = Some(ChangeMarks { drive_sn, vault_since, full_at: Instant::now() });
                let root = self.root.clone();
                let local = tokio::task::spawn_blocking(move || local_bytes(&root)).await.unwrap_or(0);
                let total: u64 = self.index.lock().nodes.values().filter(|n| !n.entry.is_folder()).map(|n| n.size).sum();
                *self.storage.lock() = (local, total, crate::events::now_ms());
                if let Ok(a) = self.api.account_usage().await {
                    *self.account.lock() = a;
                }
                let (account_used, account_total) = *self.account.lock();
                let (files, folders, vault_files) = self.stats();
                let _ = self.bus.tx.send(crate::events::Event::Stats {
                    files, folders, vault_files, local_bytes: local, total_bytes: total, last_sync: crate::events::now_ms(), account_used, account_total,
                });
                self.settle_top_folders();
                // uploads taken into a running round are no longer in `pending`: count them too
                self.report(if self.pending_count() == 0 { Status::UpToDate } else { Status::Syncing });
            }
            Err(e) => {
                // the reason for this listing still stands
                self.relist.store(true, Ordering::Relaxed);
                let msg = format!("{e:#}");
                let offline = msg.contains("error sending request") || msg.contains("dns") || msg.contains("connect");
                self.report(if offline { Status::Offline(msg) } else { Status::Error(msg) });
            }
        }
        r
    }

    /// Refresh only if Drime reports a change since the last full listing (its change feeds are a
    /// request or two; the full listing is ~150 and a pass over every placeholder). Falls back to the
    /// full refresh when the feeds can't answer, every FULL_EVERY, and while a listing is held.
    pub async fn refresh_if_changed(self: &Arc<Self>) -> Result<()> {
        if self.paused.load(Ordering::Relaxed) {
            return self.refresh().await;
        }
        match self.remote_changed().await {
            Ok(false) => {
                self.save_state_if_behind();
                // nothing to apply: only say that it was checked
                let now = crate::events::now_ms();
                let (local, total) = {
                    let mut st = self.storage.lock();
                    st.2 = now;
                    (st.0, st.1)
                };
                let (account_used, account_total) = *self.account.lock();
                let (files, folders, vault_files) = self.stats();
                let _ = self.bus.tx.send(crate::events::Event::Stats {
                    files, folders, vault_files, local_bytes: local, total_bytes: total, last_sync: now, account_used, account_total,
                });
                if matches!(self.bus.status(), Status::Offline(_) | Status::Error(_)) {
                    self.report(if self.pending_count() == 0 { Status::UpToDate } else { Status::Syncing });
                }
                Ok(())
            }
            Ok(true) => self.refresh().await,
            Err(e) => {
                debug!("change check failed, listing everything: {e:#}");
                self.refresh().await
            }
        }
    }

    /// Did anything change on Drime since the last full listing? Moves the feed positions on if not.
    async fn remote_changed(&self) -> Result<bool> {
        let due = self.retry.lock().1.is_some_and(|t| t <= Instant::now());
        if self.relist.swap(false, Ordering::Relaxed) || due {
            return Ok(true);
        }
        let Some(mut m) = self.marks.lock().clone() else { return Ok(true) };
        if m.full_at.elapsed() > FULL_EVERY || !self.loss_holds.lock().is_empty() {
            return Ok(true);
        }
        if self.config.read().sync_drive {
            let Some(sn) = m.drive_sn else { return Ok(true) };
            let (changed, next) = self.api.drive_changed_since(self.api.workspace, sn, CHANGE_PAGES).await?;
            if changed {
                debug!("the Drive changed on Drime since sn {sn}");
                return Ok(true);
            }
            m.drive_sn = Some(next);
        }
        if let Some(v) = &self.vault {
            let Some(since) = m.vault_since.clone() else { return Ok(true) };
            let (entries, gone, cursor) = self.api.vault_changes(v.id, &since).await?;
            let changed = {
                let idx = self.index.lock();
                let known = |id: i64| idx.nodes.get(&Id { area: Area::Vault, id });
                // the window overlaps the last listing: what is already as listed is no change
                gone.iter().any(|i| known(*i).is_some())
                    || entries.iter().any(|e| match known(e.id) {
                        Some(n) => {
                            e.deleted_at.is_some() || n.entry.updated_at != e.updated_at || n.entry.parent_id != e.parent_id
                                || n.entry.name != e.name || n.entry.file_size != e.file_size
                        }
                        None => e.deleted_at.is_none(),
                    })
            };
            if changed {
                debug!("the Vault changed on Drime since {since}");
                return Ok(true);
            }
            // Drime's own clock, a minute back (its advice for the overlap)
            let t = crate::cf::filetime(Some(&cursor));
            m.vault_since = Some(if t > 0 { crate::backup::iso(t / 10_000 - 11_644_473_600_000 - 60_000) } else { since });
        }
        let mut cur = self.marks.lock();
        // a full listing that finished meanwhile has newer positions
        if cur.as_ref().is_some_and(|c| c.full_at == m.full_at) {
            *cur = Some(m);
        }
        Ok(false)
    }

    /// Everything that should be on Drime: the index, and until a first refresh has worked also what
    /// the last run knew (uploads can fill the index before that).
    fn known_ids(&self) -> Vec<Id> {
        let (idx, last) = (self.index.lock(), self.last_known.lock());
        known_ids(&idx, last.as_ref())
    }

    /// A listing that suddenly lacks much of what was known is not applied (nothing is removed here
    /// because of it) until the user confirms it, in the app or with `opendrime-cli accept-missing`.
    fn hold_if_vanished(&self, fresh: &Index, recent: &HashMap<Id, bool>) -> Result<()> {
        let known = self.known_ids();
        let flag = crate::auth::data_dir()?.join("accept-missing");
        let cli = std::fs::metadata(&flag).and_then(|m| m.modified()).ok();
        // a confirmation is for what was reported before it, and not for long
        if cli.is_some_and(|t| t.elapsed().is_ok_and(|e| e > ACCEPT_VALID)) {
            let _ = std::fs::remove_file(&flag);
        }
        let cli = cli.filter(|t| t.elapsed().is_ok_and(|e| e <= ACCEPT_VALID));
        let mut held: Vec<String> = vec![];
        for area in [Area::Drive, Area::Vault] {
            // an area that is switched off or locked is simply not listed
            let listed = match area {
                Area::Drive => self.config.read().sync_drive,
                Area::Vault => self.vault.is_some(),
            };
            // what the settings exclude now is not listed on purpose
            let hidden = |i: &Id| -> bool {
                if area != Area::Drive {
                    return false;
                }
                let rel = self.index.lock().nodes.get(i).map(|n| n.rel.to_string_lossy().to_string())
                    .or_else(|| self.last_known.lock().as_ref().and_then(|l| l.get(i).cloned()));
                rel.is_some_and(|r| {
                    let r = r.replace('\\', "/");
                    self.config.read().is_excluded(r.split_once('/').map_or("", |(_, p)| p))
                })
            };
            let ids: Vec<Id> = known.iter().copied().filter(|i| i.area == area && recent.get(i) != Some(&true) && !hidden(i)).collect();
            let gone: HashSet<Id> = ids.iter().copied().filter(|i| !fresh.nodes.contains_key(i)).collect();
            if !listed || !suspicious_loss(ids.len(), gone.len()) {
                continue;
            }
            // what is no longer on this PC can't be lost here by applying the listing (deleted here,
            // e.g. just before OpenDrime was closed, so the last run's list still has it)
            let gone: HashSet<Id> = gone.into_iter().filter(|i| self.still_here(i)).collect();
            if !suspicious_loss(ids.len(), gone.len()) {
                continue;
            }
            let mut holds = self.loss_holds.lock();
            if let Some(h) = holds.get_mut(&area) {
                if cli.is_some_and(|t| t >= h.since) {
                    h.accepted = Some(Instant::now());
                    let _ = std::fs::remove_file(&flag);
                }
                if h.covers(ids.len(), &gone, Instant::now()) {
                    info!("{} of {} {} items are gone on Drime: accepted by the user", gone.len(), ids.len(), area.dir());
                    continue;
                }
            }
            let msg = format!(
                "{} of {} items in {} suddenly disappeared from Drime's list{}. Nothing was removed on this PC. Check Drime and its trash; if they are really gone, confirm it here or run: opendrime-cli accept-missing",
                gone.len(), ids.len(), area.dir(), self.where_missing(&gone)
            );
            if holds.get(&area).is_none_or(|h| h.outdated(ids.len(), &gone, Instant::now())) {
                // a newer message replaces the older one, and what was confirmed for that one is void
                let h = LossHold { since: SystemTime::now(), noted: Instant::now(), shown: gone.clone(), message: msg.clone(), accepted: None };
                if let Some(o) = holds.insert(area, h) {
                    self.bus.resolve_issue(&o.message);
                }
                self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: String::new(), message: msg.clone() });
            }
            drop(holds);
            warn!("{msg}");
            held.push(msg);
        }
        if let Some(msg) = held.into_iter().next() {
            bail!(msg);
        }
        // nothing is held (any more): the messages are settled, and a new loss is reported at once
        for (_, h) in self.loss_holds.lock().drain() {
            self.bus.resolve_issue(&h.message);
        }
        Ok(())
    }

    /// Moves made while OpenDrime was closed that Drime couldn't take yet: try again (their target
    /// folder has been uploaded since). Given up after an hour or when the item moved on.
    async fn retry_pending_moves(&self) {
        let pending: Vec<(Id, PathBuf, Instant)> = self.pending_moves.lock().iter().map(|(i, (r, t))| (*i, r.clone(), *t)).collect();
        for (id, rel, since) in pending {
            let here = self.abs(&rel).exists() && self.index.lock().nodes.contains_key(&id);
            if !here || since.elapsed() > Duration::from_secs(3600) {
                self.pending_moves.lock().remove(&id);
                continue;
            }
            match self.apply_local_move(id, rel.clone()).await {
                Ok(()) => {
                    info!("moved here while OpenDrime was closed: {} -> Drime (now)", rel.display());
                    self.pending_moves.lock().remove(&id);
                }
                Err(e) => debug!("offline move of {} still waits: {e:#}", rel.display()),
            }
        }
    }

    /// Is this item (as the index or the last run knew it) still on this PC? Unknown: assumed so.
    fn still_here(&self, i: &Id) -> bool {
        let rel = self.index.lock().nodes.get(i).map(|n| n.rel.clone())
            .or_else(|| self.last_known.lock().as_ref().and_then(|l| l.get(i)).map(PathBuf::from));
        rel.is_none_or(|r| std::fs::symlink_metadata(self.abs(&r)).is_ok())
    }

    /// The folders most of the missing items are in, for the message.
    fn where_missing(&self, gone: &HashSet<Id>) -> String {
        let (idx, last) = (self.index.lock(), self.last_known.lock());
        let rels = gone.iter().filter_map(|i| {
            idx.nodes.get(i).map(|n| n.rel.to_string_lossy().to_string()).or_else(|| last.as_ref().and_then(|l| l.get(i).cloned()))
        });
        top_folders(rels)
    }

    /// The user confirms in the app that what this message reports is really gone.
    pub fn accept_missing(&self, message: &str) -> bool {
        let mut holds = self.loss_holds.lock();
        let Some(h) = holds.values_mut().find(|h| h.message == message) else { return false };
        h.accepted = Some(Instant::now());
        info!("missing items confirmed by the user: {message}");
        self.bus.resolve_issue(message);
        true
    }

    async fn refresh_inner(self: &Arc<Self>) -> Result<()> {
        // the fetch runs alongside uploads; only applying it (below, under the lock) excludes them
        let fetch_start = Instant::now();
        let fresh = self.fetch_index().await?;
        let fetched = fetch_start.elapsed();
        let _g = self.work.lock().await;
        let applying = Instant::now();
        // our recent uploads: true = finished after the tree was fetched (simply not in it yet)
        let recent: HashMap<Id, bool> = {
            let mut r = self.recent_uploads.lock();
            // once Drime's tree has shown an upload, it is an ordinary synced item: a later
            // delete on Drime is a real delete. Only uploads never seen in a tree stay protected.
            // (never forget what was changed during this very fetch, however long it took)
            r.retain(|_, t| t.elapsed() < Duration::from_secs(180) || *t >= fetch_start);
            r.iter().map(|(i, t)| (*i, *t >= fetch_start)).collect()
        };
        let mut fresh = fresh;
        if let Err(e) = self.hold_if_vanished(&fresh, &recent) {
            if !self.indexed.load(Ordering::Relaxed) {
                *self.held_listing.lock() = Some(fresh);
            }
            return Err(e);
        }
        self.unapplied.store(false, Ordering::Relaxed);
        // no refresh has worked since the start: compare with the last run (uploads made since then
        // may already be in the index)
        let first = {
            let old = self.index.lock();
            let last = self.last_known.lock();
            // no refresh has worked in this run yet (the index may hold uploads made since the start)
            let never = !self.indexed.load(Ordering::Relaxed);
            let first = last.is_some() || old.nodes.is_empty() || never;
            if carry_recent(&old, &mut fresh, &recent) {
                // which of the two is the newest is for a listing made after both to say
                self.relist.store(true, Ordering::Relaxed);
            }
            // keep the post-upload fingerprints (they tell a rename from an edit) across refreshes
            // the very first listing ever: nothing to compare with, nothing "just arrived"
            *self.arrived.lock() = if never && last.is_none() { HashSet::new() } else { arrived_in(&old, last.as_ref(), &fresh) };
            let saved = self.saved_fp.lock();
            for (id, n) in fresh.nodes.iter_mut() {
                if let Some(o) = old.nodes.get(id) {
                    if o.size == n.size {
                        n.synced_mtime = o.synced_mtime;
                    }
                } else if let Some((size, m)) = saved.get(id) {
                    // first refresh after a start: the fingerprint saved by the last run
                    if *size == n.size {
                        n.synced_mtime = Some(*m);
                    }
                }
            }
            drop(saved);
            // first refresh after a start: what the last run knew
            let mut prev: HashMap<Id, _> = if first {
                self.saved_fp.lock().iter().map(|(i, (size, m))| (*i, (*size, Some(*m), 0))).collect()
            } else {
                HashMap::new()
            };
            prev.extend(
                old.nodes
                    .iter()
                    .filter(|(_, n)| !n.entry.is_folder())
                    .map(|(i, n)| (*i, (n.size, n.synced_mtime, cf::filetime(n.entry.updated_at.as_deref())))),
            );
            *self.prev_files.lock() = prev;
            first
        };
        *self.index.lock() = fresh;
        self.retry_pending_moves().await;
        let (offline_moves, offline_deletes) = self.reconcile(first, &recent)?;
        if fetched + applying.elapsed() > Duration::from_secs(10) {
            info!(
                "refresh: listing {} s, waited {} s for uploads, applied in {} s",
                fetched.as_secs(), (applying - fetch_start).saturating_sub(fetched).as_secs(), applying.elapsed().as_secs()
            );
        }
        for (id, rel) in offline_moves {
            info!("renamed/moved here while OpenDrime was closed: {} -> Drime", rel.display());
            self.bus.note(Kind::Move, &rel.to_string_lossy(), id.area == Area::Vault);
            if let Err(e) = self.apply_local_move(id, rel.clone()).await {
                warn!("could not apply the offline move of {} yet: {e:#}", rel.display());
                self.pending_moves.lock().insert(id, (rel, Instant::now()));
            }
        }
        for (id, rel) in offline_deletes {
            if let Err(e) = self.refuse_hidden(&self.abs(Path::new(&rel)), id) {
                warn!("{e:#}");
                self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: rel.clone(), message: format!("{e:#}") });
                continue;
            }
            let shown = self.index.lock().nodes.get(&id).map(|n| n.rel.to_string_lossy().to_string()).unwrap_or(rel.clone());
            info!("deleted here while OpenDrime was closed: {shown} -> Drime trash");
            self.bus.note(Kind::Delete, &shown, id.area == Area::Vault);
            match self.api.delete(&[id.id], id.area == Area::Vault).await {
                Ok(()) => self.index.lock().remove_subtree(id),
                Err(e) => warn!("could not apply the offline delete of {rel}: {e:#}"),
            }
        }
        self.save_state();
        Ok(())
    }

    // Note: Windows does not send NOTIFY_DELETE/RENAME callbacks for operations made by the
    // provider process itself (verified by `drime-od selftest`), so our own remote-driven
    // deletes and moves are never echoed back to Drime.

    /// Make the local tree match the index. Local edits that are not yet uploaded are never overwritten.
    #[allow(clippy::type_complexity)]
    fn reconcile(self: &Arc<Self>, first: bool, recent: &HashMap<Id, bool>) -> Result<(Vec<(Id, PathBuf)>, Vec<(Id, String)>)> {
        // only the first reconcile after a start can see changes made while the app was closed
        let last = if first { self.last_known.lock().take() } else { None };
        let mut offline_moves: Vec<(Id, PathBuf)> = vec![];
        // folders renamed/moved offline: (old path key, new path key). Their contents are walked
        // too, and judged by where they would be after the folder's move.
        let mut renamed: Vec<(String, String)> = vec![];
        let carried = |renamed: &Vec<(String, String)>, k: String| -> String {
            renamed
                .iter()
                .filter(|(o, _)| k == *o || k.starts_with(&format!("{o}\\")))
                .max_by_key(|(o, _)| o.len())
                .map(|(o, n)| format!("{n}{}", &k[o.len()..]))
                .unwrap_or(k)
        };
        for a in [Area::Drive, Area::Vault] {
            if a == Area::Vault && self.vault.is_none() {
                continue;
            }
            std::fs::create_dir_all(self.abs(Path::new(a.dir())))?;
        }
        // 1. walk local tree: detect remote deletes, moves and content changes on existing placeholders
        let mut present: HashSet<Id> = HashSet::new();
        let mut stack = vec![PathBuf::from(DRIVE_DIR)];
        if self.vault.is_some() {
            stack.push(PathBuf::from(VAULT_DIR));
        }
        let mut moves: Vec<(Id, PathBuf, PathBuf)> = vec![];
        // places the walk couldn't read: nothing below them counts as deleted here
        let mut unreadable: Vec<String> = vec![];
        self.no_placeholder.lock().clear();
        let mut unknown: Vec<PathBuf> = vec![];
        // reading every placeholder one by one takes most of the time with 100,000s of items
        let mut infos = read_placeholders(stack.iter().map(|r| self.abs(r)).collect());
        while let Some(rel_dir) = stack.pop() {
            let dir = self.abs(&rel_dir);
            let Ok(rd) = std::fs::read_dir(&dir) else {
                unreadable.push(key(&rel_dir));
                continue;
            };
            for de in rd.flatten() {
                let name = de.file_name().to_string_lossy().to_string();
                let rel = rel_dir.join(&name);
                let abs = de.path();
                let is_dir = de.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let ph = match infos.remove(&abs).map_or_else(|| cf::placeholder_info(&abs), |p| Ok(Some(p))) {
                    Ok(p) => p,
                    Err(e) => {
                        debug!("{e:#}");
                        unreadable.push(key(&rel));
                        continue;
                    }
                };
                if !is_dir && self.uploading.lock().contains(&key(&abs)) {
                    // its upload is under way and settles what this path is; whatever happened to it
                    // on Drime is looked at in the listing after that
                    present.extend(ph.as_ref().and_then(|p| Id::decode(&p.identity)));
                    present.extend(self.index.lock().by_path.get(&key(&rel)).copied());
                    self.skipped.store(true, Ordering::Relaxed);
                    continue;
                }
                let Some(ph) = ph else {
                    // a local item that is not one of our placeholders
                    let known = self.index.lock().by_path.get(&key(&rel)).copied();
                    if let Some(id) = known.filter(|i| self.arrived.lock().contains(i) && !is_dir && self.is_own_interrupted_upload(*i, &abs)) {
                        // our own upload, cut off by a restart after Drime stored it but before the
                        // local file became its placeholder: adopt it instead of a conflict copy
                        match cf::convert_to_placeholder(&abs, &id.encode()) {
                            Ok(()) => {
                                info!("adopted interrupted upload {}", rel.display());
                                let _ = cf::set_in_sync(&abs);
                                present.insert(id);
                                continue;
                            }
                            Err(e) => warn!("could not adopt {}: {e:#}", rel.display()),
                        }
                    }
                    if known.is_some_and(|i| self.arrived.lock().contains(&i)) {
                        // Drime just moved/created something at this path while this local item
                        // is new: two different items, same name. Keep both: the local one gets a
                        // conflict name (and uploads as its own file), Drime's lands at the path.
                        if !is_dir {
                            let c = conflict_name(&abs);
                            match std::fs::rename(&abs, &c) {
                                Ok(()) => {
                                    warn!("name clash with an item that just arrived on Drime: keeping the local one as {}", c.display());
                                    self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: rel.to_string_lossy().to_string(), message: format!("Another file arrived from Drime with the same name; yours was kept as {}.", c.file_name().unwrap_or_default().to_string_lossy()) });
                                    self.queue_local(c);
                                    continue;
                                }
                                Err(e) => warn!("could not rename {} out of the way: {e}", abs.display()),
                            }
                        }
                    }
                    if let Some(id) = known.filter(|i| !self.arrived.lock().contains(i)) {
                        // same path as an item on Drime: adopt it instead of uploading a copy
                        // (happens after the sync root was re-registered and placeholders were orphaned)
                        let node = self.index.lock().nodes.get(&id).cloned();
                        let size_ok = node.as_ref().map(|n| n.entry.is_folder() == is_dir && (is_dir || de.metadata().map(|m| m.len()).unwrap_or(u64::MAX) == n.size)).unwrap_or(false);
                        // the same size alone doesn't make it the same file: it also needs the time
                        // a copy of it had here (Drime's time on a downloaded one, ours after an
                        // upload). Else it goes up as the next version: never lose its content.
                        let size_ok = size_ok && (is_dir || node.as_ref().is_some_and(|n| self.known_fingerprint(&abs, id, n)));
                        if size_ok {
                            match cf::convert_to_placeholder(&abs, &id.encode()) {
                                Ok(()) => {
                                    info!("adopted existing local item as {}", rel.display());
                                    if !is_dir {
                                        use std::os::windows::fs::MetadataExt;
                                        let m = std::fs::metadata(&abs).ok().map(|m| m.last_write_time() as i64);
                                        if let Some(n) = self.index.lock().nodes.get_mut(&id) {
                                            n.synced_mtime = m;
                                        }
                                    }
                                    present.insert(id);
                                    if is_dir {
                                        stack.push(rel);
                                    }
                                    continue;
                                }
                                Err(e) => warn!("could not adopt {}: {e:#}", rel.display()),
                            }
                        } else if !is_dir && node.as_ref().is_some_and(|n| !n.entry.is_folder()) {
                            // a different file now sits where a synced one was (editor saved via
                            // temp file + rename, or a crash before the upload finished): it is the
                            // next version of that entry, not a conflict
                            match cf::convert_to_placeholder_dirty(&abs, &id.encode()) {
                                Ok(()) => {
                                    info!("local replacement of {} will upload as a new version", rel.display());
                                    present.insert(id);
                                    self.queue_local(abs.clone());
                                    continue;
                                }
                                Err(e) => warn!("could not adopt {}: {e:#}", rel.display()),
                            }
                        }
                    }
                    if !ignored(&name) {
                        unknown.push(abs.clone());
                    }
                    if is_dir {
                        stack.push(rel);
                    }
                    continue;
                };
                if first && !is_dir && ph.in_sync {
                    // "free up space" requested while the app was not running (or lost with it)
                    use std::os::windows::fs::MetadataExt;
                    if de.metadata().is_ok_and(|m| m.len() > 0 && missed_free_up(m.file_attributes())) {
                        self.pending.lock().insert(abs.clone(), Instant::now());
                    }
                }
                let Some(id) = Id::decode(&ph.identity) else {
                    // "local:..." = our own local-only placeholders (the folder icons' desktop.ini)
                    if !ph.identity.starts_with(b"local:") {
                        warn!("{}: placeholder with unknown identity, leaving it alone", abs.display());
                    }
                    continue;
                };
                let node = self.index.lock().nodes.get(&id).cloned();
                match node {
                    None => {
                        if recent.get(&id) == Some(&true) {
                            // uploaded after the tree was fetched: it's just not in it yet
                            debug!("{}: uploaded during the refresh, leaving it", rel.display());
                            continue;
                        }
                        let local_only = if is_dir { self.has_local_only(&abs) } else { None };
                        if let Some(what) = local_only {
                            // deleted on Drime, but it holds things that exist only here: keep the
                            // folder (re-created on Drime); what was only on Drime goes on the
                            // next pass, what is only here is uploaded into it. (Things already
                            // uploaded are not "only here": they are in the Drime trash.)
                            warn!("{} was deleted on Drime but holds new or changed files here ({}); keeping it", rel.display(), what.display());
                            self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: rel.to_string_lossy().to_string(), message: "Folder deleted on Drime still had new or changed files here; it was kept and uploaded again.".into() });
                            self.detach_and_reupload(&abs);
                            continue;
                        }
                        // gone remotely
                        if is_dir || !self.locally_changed(&abs, id, ph.in_sync) {
                            info!("remote delete: {}", rel.display());
                            self.bus.note(Kind::RemoteDelete, &rel.to_string_lossy(), Self::is_vault_path(&rel));
                            let r = if is_dir { std::fs::remove_dir_all(&abs) } else { std::fs::remove_file(&abs) };
                            if let Err(e) = r {
                                warn!("could not remove {}: {e}", abs.display());
                                self.unapplied.store(true, Ordering::Relaxed);
                            }
                        } else {
                            warn!("{} was deleted on Drime but changed here; re-uploading it", rel.display());
                            self.detach_and_reupload(&abs);
                        }
                    }
                    Some(n) => {
                        present.insert(id);
                        if recent.get(&id) == Some(&true) && key(&n.rel) != key(&rel) {
                            // we moved/renamed it on Drime after this tree was fetched: the tree
                            // is stale, the local path is right (its contents move along)
                            debug!("{}: moved here moments ago, the tree is older", rel.display());
                            if is_dir {
                                renamed.push((key(&n.rel), key(&rel)));
                                stack.push(rel);
                            }
                            continue;
                        }
                        let expected = carried(&renamed, key(&n.rel));
                        if expected != key(&rel) {
                            // unchanged on Drime since the last run, but elsewhere here: it was
                            // renamed/moved locally while OpenDrime was closed -> push it to Drime
                            let remote_unchanged = last.as_ref().and_then(|l| l.get(&id)).is_some_and(|p| *p == key(&n.rel));
                            if remote_unchanged && Self::area_of(&rel) == Some(id.area) {
                                offline_moves.push((id, rel.clone()));
                                if is_dir {
                                    // its contents move along on Drime; still look inside for
                                    // items that were moved in or out on their own
                                    renamed.push((key(&n.rel), key(&rel)));
                                    stack.push(rel);
                                }
                                continue;
                            }
                            if self.pending_moves.lock().get(&id).is_some_and(|(r, _)| key(r) == key(&rel)) {
                                continue; // our own move from while OpenDrime was closed, still on its way
                            }
                            moves.push((id, rel.clone(), n.rel.clone()));
                            continue;
                        }
                        if expected != key(&n.rel) && !is_dir {
                            // only carried along by a renamed folder: nothing else to check
                            continue;
                        }
                        if is_dir {
                            stack.push(rel);
                            continue;
                        }
                        let local_size = de.metadata().map(|m| m.len()).unwrap_or(0);
                        let mtime = cf::filetime(n.entry.updated_at.as_deref());
                        let dehydrated = {
                            use std::os::windows::fs::MetadataExt;
                            de.metadata().map(|m| m.file_attributes() & (cf::ATTR_RECALL_ON_DATA_ACCESS | cf::ATTR_OFFLINE) != 0).unwrap_or(true)
                        };
                        // (what we changed during the fetch is newer than the listing)
                        let ours = recent.get(&id) == Some(&true);
                        let changed = !ours && (local_size != n.size || self.content_changed(dehydrated, id, &n));
                        if changed {
                            // Windows also clears in-sync on a rename or attribute change: only a
                            // real local edit (fingerprint differs from the last sync) beats Drime
                            let local_edit = !ph.in_sync && self.locally_changed(&abs, id, ph.in_sync);
                            if !ph.in_sync && !local_edit {
                                let _ = cf::set_in_sync(&abs);
                            }
                            if !local_edit {
                                let dehydrate = !cf::is_dehydrated(&abs);
                                info!("remote change: {}", rel.display());
                                self.manifests.lock().remove(&n.entry.hash());
                                self.bus.note(Kind::RemoteChange, &rel.to_string_lossy(), Self::is_vault_path(&rel));
                                match cf::update_placeholder(&abs, &id.encode(), false, n.size, mtime, dehydrate) {
                                    // its content here is gone; the next download sets the new tag
                                    Ok(()) => {
                                        self.content_tags.lock().remove(&id);
                                    }
                                    Err(e) => {
                                        warn!("{e:#}");
                                        self.unapplied.store(true, Ordering::Relaxed);
                                    }
                                }
                            } else {
                                self.queue_local(abs.clone());
                            }
                        } else if !ph.in_sync && cf::is_dehydrated(&abs) {
                            let _ = cf::set_in_sync(&abs);
                        } else if !ph.in_sync {
                            self.queue_local(abs.clone());
                        }
                    }
                }
            }
        }
        // deleted locally while the app was closed: in the index, unchanged on Drime since the last
        // run, but gone here (and not moved: moved ones are present). Only the top-most of a
        // deleted folder tree is deleted on Drime.
        let mut offline_deletes: Vec<(Id, String)> = vec![];
        if let Some(l) = &last {
            let idx = self.index.lock();
            let moved: HashSet<Id> = offline_moves.iter().map(|(i, _)| *i).collect();
            let mut gone: Vec<(Id, String)> = idx
                .nodes
                .iter()
                .filter(|(i, n)| !present.contains(i) && !moved.contains(i) && l.get(i).is_some_and(|p| *p == key(&n.rel)))
                .filter(|(_, n)| {
                    let k = key(&n.rel);
                    !unreadable.iter().any(|u| k == *u || k.starts_with(&format!("{u}\\")))
                })
                .filter(|(_, n)| {
                    // its parent folder (where it is now, after offline folder renames) still
                    // exists here; else it is part of a deleted folder: handled through that folder
                    n.rel.parent().is_some_and(|p| self.abs(Path::new(&carried(&renamed, key(p)))).is_dir())
                })
                .map(|(i, n)| (*i, key(&n.rel)))
                .collect();
            gone.sort_by(|a, b| a.1.cmp(&b.1));
            let (max_files, max_mb) = {
                let c = self.config.read();
                (c.confirm_delete_files, c.confirm_delete_mb)
            };
            // whole folders count with everything in them
            let (files, bytes) = idx.nodes.values()
                .filter(|n| !n.entry.is_folder() && gone.iter().any(|(_, p)| { let k = key(&n.rel); k == *p || k.starts_with(&format!("{p}\\")) }))
                .fold((0usize, 0u64), |(f, b), n| (f + 1, b + n.size));
            let big = (max_files > 0 && files > max_files) || (max_mb > 0 && bytes > max_mb.saturating_mul(1_000_000));
            if gone.len() > OFFLINE_DELETE_BRAKE || big {
                let msg = format!("{} items were deleted here while OpenDrime was closed. To be safe they were not deleted on Drime; they will download again. Delete them again if that was intended.", gone.len());
                warn!("{msg}");
                self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: String::new(), message: msg });
            } else {
                for (i, p) in gone {
                    // everything below a deleted folder goes with it
                    let sub: Vec<Id> = idx.nodes.iter().filter(|(_, n)| key(&n.rel).starts_with(&format!("{p}\\"))).map(|(j, _)| *j).collect();
                    present.insert(i);
                    present.extend(sub);
                    offline_deletes.push((i, p));
                }
            }
        }
        // safety brake: a sudden pile of unknown local items means the folder state was reset
        // (re-registered sync root, restored backup...). Don't upload it as new data blindly.
        // Items the watcher saw arrive (copying a big folder in while the app runs) are ordinary
        // uploads; only the unexplained rest can trip it.
        // A reset folder shows up as unknown local items where Drime already has entries at the same
        // paths; brand-new files (also ones still waiting after a restart) have no counterpart.
        let (live, unexplained): (Vec<PathBuf>, Vec<PathBuf>) = {
            let on_drime: HashSet<String> = self.index.lock().nodes.values().map(|n| key(&n.rel)).collect();
            let mut q = self.queued_recently.lock();
            q.retain(|_, t| t.elapsed() < Duration::from_secs(30 * 60));
            unknown
                .into_iter()
                .partition(|u| self.arrived_live(u, &q) || self.rel_of(u).map_or(true, |r| !on_drime.contains(&key(&r))))
        };
        for u in live {
            self.queue_local(u);
        }
        if unexplained.len() > UNKNOWN_BRAKE && !first || unexplained.len() > UNKNOWN_BRAKE * 4 {
            let msg = format!("{} local items are not known to OpenDrime but Drime already has files at the same paths; uploads are held so nothing is duplicated. To upload them anyway, move them out of the folder and back in.", unexplained.len());
            warn!("{msg}");
            let mut noted = self.brake_noted.lock();
            if noted.map_or(true, |t| t.elapsed() > Duration::from_secs(3600)) {
                *noted = Some(Instant::now());
                self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: String::new(), message: msg });
            }
        } else {
            for u in unexplained {
                self.queue_local(u);
            }
        }
        // 2. apply remote moves/renames (parents first)
        moves.sort_by_key(|(_, _, to)| to.components().count());
        for (id, from, to) in moves {
            let (fa, ta) = (self.abs(&from), self.abs(&to));
            if !fa.exists() {
                continue;
            }
            if let Some(p) = ta.parent() {
                if !p.exists() {
                    self.no_placeholder.lock().insert(id);
                    self.unapplied.store(true, Ordering::Relaxed);
                    continue; // parent arrives in step 3; next refresh moves it
                }
            }
            // never over something that is here (Windows' rename would replace a file, unsynced
            // edits included): the item stays where it is until that place is free
            if std::fs::symlink_metadata(&ta).is_ok() && key(&from) != key(&to) {
                warn!("remote move {} -> {}: something is already at the target here; waiting", from.display(), to.display());
                self.unapplied.store(true, Ordering::Relaxed);
                self.no_placeholder.lock().insert(id);
                continue;
            }
            info!("remote move: {} -> {}", from.display(), to.display());
            self.bus.note(Kind::RemoteMove, &to.to_string_lossy(), Self::is_vault_path(&to));
            match std::fs::rename(&fa, &ta) {
                // the content didn't change; renaming cleared the in-sync flag, restore it
                Ok(()) => {
                    if let Err(e) = cf::set_in_sync(&ta) {
                        debug!("{e:#}");
                    }
                }
                Err(e) => {
                    warn!("rename {} -> {}: {e}", fa.display(), ta.display());
                    self.unapplied.store(true, Ordering::Relaxed);
                    self.no_placeholder.lock().insert(id);
                }
            }
        }
        // 3. create placeholders for everything missing locally (parents first)
        let mut missing: Vec<(Id, Node)> = {
            let idx = self.index.lock();
            idx.nodes.iter().filter(|(i, _)| !present.contains(i) && recent.get(i) != Some(&true)).map(|(i, n)| (*i, n.clone())).collect()
        };
        missing.sort_by_key(|(_, n)| n.rel.components().count());
        let mut by_dir: Vec<(PathBuf, Vec<(Id, Node)>)> = vec![];
        let mut dir_at: HashMap<PathBuf, usize> = HashMap::new();
        for (i, n) in missing {
            let parent = n.rel.parent().unwrap_or(Path::new("")).to_path_buf();
            match dir_at.get(&parent) {
                Some(&at) => by_dir[at].1.push((i, n)),
                None => {
                    dir_at.insert(parent.clone(), by_dir.len());
                    by_dir.push((parent, vec![(i, n)]));
                }
            }
        }
        for (dir, items) in by_dir {
            let absdir = self.abs(&dir);
            if !absdir.is_dir() {
                continue;
            }
            let mut create = vec![];
            for (i, n) in &items {
                let target = self.abs(&n.rel);
                if target.exists() {
                    // a local item with the same name that isn't our placeholder
                    if let Ok(None) = cf::placeholder_info(&target) {
                        if target.is_dir() && n.entry.is_folder() && cf::convert_to_placeholder(&target, &i.encode()).is_ok() {
                            info!("adopted existing local folder {}", n.rel.display());
                            continue;
                        }
                        // our own file, edited here by a program that rewrites files (which drops
                        // the placeholder) and carried along by a folder move on Drime: Drime
                        // didn't change its content since the last refresh, so the local file is
                        // simply its next version
                        let unchanged_remotely = !n.entry.is_folder()
                            && self.prev_files.lock().get(i).is_some_and(|&(size, _, remote)| size == n.size && remote == cf::filetime(n.entry.updated_at.as_deref()));
                        if unchanged_remotely && cf::convert_to_placeholder_dirty(&target, &i.encode()).is_ok() {
                            info!("local edit of {} (carried along by a move on Drime) will upload as a new version", n.rel.display());
                            self.queue_local(target.clone());
                            continue;
                        }
                        let conflict = conflict_name(&target);
                        warn!("name clash with a local item: keeping it as {}", conflict.display());
                        if std::fs::rename(&target, &conflict).is_err() {
                            self.unapplied.store(true, Ordering::Relaxed);
                            continue;
                        }
                    } else {
                        continue;
                    }
                }
                create.push(cf::NewPlaceholder {
                    name: n.name.clone(),
                    identity: i.encode(),
                    is_dir: n.entry.is_folder(),
                    size: n.size,
                    mtime: cf::filetime(n.entry.updated_at.as_deref()),
                });
            }
            if !first {
                for p in &create {
                    self.bus.note(Kind::RemoteNew, &dir.join(&p.name).to_string_lossy(), Self::is_vault_path(&dir));
                }
            }
            for chunk in create.chunks(200) {
                for (p, r) in chunk.iter().zip(cf::create_placeholders(&absdir, chunk)) {
                    let id = Id::decode(&p.identity);
                    if let Err(e) = r {
                        warn!("placeholder {}\\{}: {e:#}", dir.display(), p.name);
                        self.unapplied.store(true, Ordering::Relaxed);
                        self.no_placeholder.lock().extend(id);
                    } else if let Some(id) = id {
                        self.no_placeholder.lock().remove(&id);
                    }
                }
            }
        }
        // entries whose placeholder now sits at their new path are settled: a program rewriting
        // that file from now on is editing it, not a new file clashing with an arrival
        {
            let idx = self.index.lock();
            self.arrived.lock().retain(|id| {
                let Some(n) = idx.nodes.get(id) else { return false };
                !matches!(cf::placeholder_info(&self.abs(&n.rel)), Ok(Some(ph)) if Id::decode(&ph.identity) == Some(*id))
            });
        }
        Ok((offline_moves, offline_deletes))
    }

    /// The local file's last-write time is one a synced copy of this entry had here.
    fn known_fingerprint(&self, abs: &Path, id: Id, n: &Node) -> bool {
        use std::os::windows::fs::MetadataExt;
        let Ok(m) = std::fs::metadata(abs) else { return false };
        let t = m.last_write_time() as i64;
        t == cf::filetime(n.entry.updated_at.as_deref())
            || n.synced_mtime == Some(t)
            || self.saved_fp.lock().get(&id).is_some_and(|&(s, f)| s == n.size && f == t)
            || self.prev_files.lock().get(&id).is_some_and(|&(s, f, r)| s == n.size && (f == Some(t) || r == t))
    }

    /// A file with content here whose content on Drime is another one of the same size (sizes are
    /// compared separately). Drime's content tag tells it; updated_at and the mtime can't (renames
    /// and moves change those too, Explorer touches mtimes).
    fn content_changed(&self, dehydrated: bool, id: Id, n: &Node) -> bool {
        let mut tags = self.content_tags.lock();
        if dehydrated {
            tags.remove(&id); // nothing here to be outdated; the next download sets it
            return false;
        }
        let Some(now) = n.entry.content_tag() else { return false };
        match tags.get(&id) {
            Some(t) => t != now,
            None => {
                // content from before tags were kept (or downloaded before Drime's list had one)
                tags.insert(id, now.to_string());
                false
            }
        }
    }

    // ------------------------------------------------------------------ hydration

    pub fn on_fetch_data(self: &Arc<Self>, d: cf::CallbackData, offset: u64, len: u64) {
        let me = self.clone();
        self.rt.spawn(async move {
            let rel = me.rel_str(&d.path);
            let act = me.bus.start(Kind::Download, &rel, Self::is_vault_path(Path::new(&rel)), len);
            match me.hydrate(&d, offset, len, act).await {
                Ok(()) => me.bus.finish(act, None),
                Err(e) => {
                    error!("hydrate {}: {e:#}", d.path.display());
                    cf::fail_transfer(&d.keys, offset, len);
                    me.bus.finish(act, Some(format!("download failed: {e:#}")));
                }
            }
        });
    }

    async fn hydrate(&self, d: &cf::CallbackData, offset: u64, len: u64, act: u64) -> Result<()> {
        let id = Id::decode(&d.identity).ok_or_else(|| anyhow!("unknown placeholder identity"))?;
        // a file opened while the first listing is still running (startup, vault unlock): wait for it
        let deadline = Instant::now() + Duration::from_secs(120);
        let node = loop {
            if let Some(n) = self.index.lock().nodes.get(&id).cloned() {
                break n;
            }
            if let Some(n) = self.held_listing.lock().as_ref().and_then(|l| l.nodes.get(&id).cloned()) {
                break n;
            }
            if self.indexed.load(Ordering::Relaxed) || Instant::now() > deadline {
                bail!("entry {id:?} is no longer on Drime");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let hash = node.entry.hash();
        let ver = format!("{}:{}", node.entry.file_size, node.entry.updated_at.as_deref().unwrap_or(""));
        if let Some(t) = node.entry.content_tag() {
            self.content_tags.lock().entry(id).or_insert_with(|| t.to_string());
        }
        self.storage_urls.lock().retain(|k, _| k.0 != id.id);
        let size = d.file_size.max(0) as u64;
        let end = (offset + len).saturating_add(READ_AHEAD).min(size);
        let start = offset / ALIGN * ALIGN;
        debug!("hydrate {} [{start}, {end}) of {size} (entry {}, hash {hash}, ver {ver})", d.path.display(), id.id);
        match id.area {
            Area::Drive if size <= MANIFEST_MAX && size > 0 => {
                self.note_folder_read(&node);
                let cached = self.prefetched.lock().remove(&prefetch_key(&node.entry)).filter(|(b, t)| t.elapsed() < PREFETCH_TTL && b.len() as u64 == size).map(|(b, _)| b);
                let fetched = match cached {
                    Some(b) => Ok(b),
                    None => self.manifest_fetch(&node).await,
                };
                match fetched {
                    Ok(data) if data.len() as u64 == size => {
                        cf::transfer_data(&d.keys, 0, &data, cf::STATUS_SUCCESS)?;
                        self.bus.progress(act, size);
                    }
                    other => {
                        if let Err(e) = other {
                            debug!("manifest download of {} failed ({e:#}); using the direct path", d.path.display());
                        }
                        let data = self.fetch_range(id.id, &ver, &hash, false, 0, size - 1).await?;
                        if data.len() as u64 != size {
                            bail!("short read: got {} of {size} bytes", data.len());
                        }
                        cf::transfer_data(&d.keys, 0, &data, cf::STATUS_SUCCESS)?;
                        self.bus.progress(act, size);
                    }
                }
            }
            Area::Drive => {
                // fixed 8 MiB windows on the file's grid; each window is downloaded once and shared
                // by every request (and read-ahead) that needs it
                use futures_util::future::FutureExt;
                let me = engine_for(&self.root).ok_or_else(|| anyhow!("engine not ready"))?;
                let wsz = HYDRATE_WINDOW;
                let (w0, w1) = (start / wsz, (end.max(1) - 1) / wsz);
                // resolve the storage URL once, before the windows start (else all of them miss the
                // cache at the same moment and each asks Drime's download endpoint)
                let t_req = Instant::now();
                if w1 > w0 {
                    let _ = self.fetch_range(id.id, &ver, &hash, false, 0, 0).await;
                }
                let (req_lo, req_hi) = (offset, (offset + len).min(size));
                let mut jobs = vec![];
                {
                    let mut m = self.windows.lock();
                    for w in w0..=w1 {
                        let (a, b) = (w * wsz, ((w + 1) * wsz).min(size));
                        let f = m
                            .entry((id.id, ver.clone(), w))
                            .or_insert_with(|| {
                                let (me, ver, hash, eid) = (me.clone(), ver.clone(), hash.clone(), id.id);
                                async move { me.fetch_range(eid, &ver, &hash, false, a, b - 1).await.map_err(|e| format!("{e:#}")) }.boxed().shared()
                            })
                            .clone();
                        jobs.push((w, a, b, a < req_hi && b > req_lo, f));
                    }
                }
                let keys: Vec<(i64, String, u64)> = (w0..=w1).map(|w| (id.id, ver.clone(), w)).collect();
                let _counted = DlFile::start();
                let sem = dl_slots();
                // this file's requests in flight; its fair share is checked again before each one,
                // so a file that started first gives way when others join
                let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let handles: Vec<_> = jobs
                    .into_iter()
                    .map(|(w, a, b, needed, f)| {
                        let (sem, inflight) = (sem.clone(), inflight.clone());
                        (w, a, b, needed, tokio::spawn(async move {
                            loop {
                                if inflight.fetch_add(1, Ordering::SeqCst) < file_share() {
                                    break;
                                }
                                inflight.fetch_sub(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(15)).await;
                            }
                            let r = {
                                let _permit = sem.acquire_owned().await;
                                f.await
                            };
                            inflight.fetch_sub(1, Ordering::SeqCst);
                            r
                        }))
                    })
                    .collect();
                let mut done = 0u64;
                let mut result = Ok(());
                let (mut t_wait, mut t_xfer) = (Duration::ZERO, Duration::ZERO);
                for (w, a, b, needed, h) in handles {
                    let tw = Instant::now();
                    let data = h.await.unwrap_or_else(|e| Err(format!("window task: {e}")));
                    t_wait += tw.elapsed();
                    let data = match data {
                        Ok(d) => d,
                        Err(e) => {
                            self.windows.lock().remove(&(id.id, ver.clone(), w));
                            result = Err(anyhow!(e));
                            break;
                        }
                    };
                    if data.len() as u64 != b - a {
                        self.windows.lock().remove(&(id.id, ver.clone(), w));
                        result = Err(anyhow!("short read: got {} of {} bytes", data.len(), b - a));
                        break;
                    }
                    // another request may already have handed this window to Windows
                    let tx = Instant::now();
                    let xr = cf::transfer_data(&d.keys, a, &data, cf::STATUS_SUCCESS);
                    t_xfer += tx.elapsed();
                    if let Err(e) = xr {
                        if needed {
                            debug!("window {w} of {}: {e:#} (already delivered by an overlapping request?)", d.path.display());
                        }
                    }
                    done += b - a;
                    self.bus.progress(act, done);
                }
                if done > 64 * 1024 * 1024 {
                    let secs = t_req.elapsed().as_secs_f64();
                    info!("hydrated {:.0} MiB in {secs:.1}s ({:.0} Mbit/s): waiting for data {:.1}s, handing to Windows {:.1}s",
                        done as f64 / 1048576.0, done as f64 * 8.0 / 1e6 / secs, t_wait.as_secs_f64(), t_xfer.as_secs_f64());
                }
                // keep finished windows a little longer for requests that overlap this one
                self.rt.spawn(async move {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    let mut m = me.windows.lock();
                    for k in keys {
                        m.remove(&k);
                    }
                });
                result?;
            }
            Area::Vault => {
                let v = self.vault.as_ref().ok_or_else(|| anyhow!("vault is locked"))?;
                let fkey = v.keys.file_key(node.entry.wrapped_file_key.as_deref())?;
                let base = self.base_nonce(id.id, &ver, &hash).await?;
                let bs = crypto::BLOCK as u64;
                let first = start / bs;
                let last_block = (end.max(1) - 1) / bs;
                let per = HYDRATE_WINDOW / bs;
                let mut wins = vec![];
                let mut b0 = first;
                while b0 <= last_block {
                    let b1 = (b0 + per - 1).min(last_block);
                    wins.push((b0, b1));
                    b0 = b1 + 1;
                }
                let enc_size = node.entry.file_size;
                use futures_util::stream::{self, StreamExt};
                let mut s = stream::iter(wins.into_iter().map(|(b0, b1)| {
                    let hash = hash.clone();
                    let ver = ver.clone();
                    async move {
                        let (a, b) = crypto::enc_range_for_blocks(b0, b1);
                        let b = b.min(enc_size.saturating_sub(1));
                        let _slot = dl_slots().acquire_owned().await;
                        (b0, b1, self.fetch_range(id.id, &ver, &hash, true, a, b).await)
                    }
                }))
                .buffered(file_share());
                let _counted = DlFile::start();
                let mut done = 0u64;
                while let Some((b0, b1, enc)) = s.next().await {
                    let enc = enc?;
                    let (k, n) = (fkey, base);
                    let plain = tokio::task::spawn_blocking(move || crypto::decrypt_blocks(&k, &n, b0, &enc)).await??;
                    let pos = b0 * bs;
                    // the format has no end marker: a body cut at a block boundary still decrypts,
                    // just shorter. Never hand Windows a file that silently lacks its end.
                    let expected = (bs * (b1 - b0 + 1)).min(size - pos);
                    if (plain.len() as u64) < expected {
                        bail!("Drime sent {} of {expected} bytes at {pos}; the read is retried", plain.len());
                    }
                    let want = expected;
                    cf::transfer_data(&d.keys, pos, &plain[..want as usize], cf::STATUS_SUCCESS)?;
                    done += want;
                    self.bus.progress(act, done);
                }
            }
        }
        Ok(())
    }

    /// A byte range of an entry's stored object, straight from storage when possible.
    /// Several small files opened in one folder in quick succession (a copy, a viewer, a backup
    /// tool): fetch the folder's remaining small, not-yet-downloaded files in parallel, so the
    /// next requests are answered from memory instead of one network round trip each.
    fn note_folder_read(&self, node: &Node) {
        let parent = node.entry.parent_id;
        let start = {
            let mut fr = self.folder_reads.lock();
            let e = fr.entry(parent).or_insert((0, Instant::now(), false));
            if e.1.elapsed() > PREFETCH_WINDOW {
                *e = (0, Instant::now(), e.2 && e.1.elapsed() < PREFETCH_TTL);
            }
            e.0 += 1;
            if e.0 >= PREFETCH_TRIGGER && !e.2 {
                e.2 = true;
                true
            } else {
                false
            }
        };
        if !start {
            return;
        }
        let Some(me) = engine_for(&self.root) else { return };
        let candidates: Vec<Node> = {
            let idx = self.index.lock();
            idx.nodes
                .iter()
                .filter(|(i, n)| i.area == Area::Drive && !n.entry.is_folder() && n.entry.parent_id == parent && n.size > 0 && n.size <= MANIFEST_MAX)
                .map(|(_, n)| n.clone())
                .collect()
        };
        let root = self.root.clone();
        self.rt.spawn(async move {
            use futures_util::stream::{self, StreamExt};
            let todo: Vec<Node> = candidates.into_iter().filter(|n| cf::is_dehydrated(&root.join(&n.rel))).collect();
            debug!("prefetching {} small files of a folder being read", todo.len());
            stream::iter(todo.into_iter().map(|n| {
                let me = me.clone();
                async move {
                    let used: u64 = me.prefetched.lock().values().map(|(b, _)| b.len() as u64).sum();
                    if used + n.size > PREFETCH_CAP {
                        return;
                    }
                    if let Ok(b) = me.manifest_fetch(&n).await {
                        let mut p = me.prefetched.lock();
                        p.retain(|_, (_, t)| t.elapsed() < PREFETCH_TTL);
                        p.insert(prefetch_key(&n.entry), (b, Instant::now()));
                    }
                }
            }))
            .buffer_unordered(PREFETCH_PARALLEL)
            .collect::<Vec<()>>()
            .await;
            if let Some(e) = me.folder_reads.lock().get_mut(&parent) {
                e.2 = false;
            }
        });
    }

    /// Whole-file download through a batch manifest. The first small file opened in a folder
    /// mints one manifest for it and its small siblings; later opens in that folder reuse it.
    async fn manifest_fetch(&self, node: &Node) -> Result<Bytes> {
        let hash = node.entry.hash();
        let lookup = |m: &HashMap<String, (String, u64, Instant)>| m.get(&hash).filter(|(_, _, t)| t.elapsed() < MANIFEST_TTL).map(|(t, i, _)| (t.clone(), *i));
        let mut got = lookup(&self.manifests.lock());
        if got.is_none() {
            let lock = self.mint_locks.lock().entry(node.entry.parent_id).or_default().clone();
            let _g = lock.lock().await;
            got = lookup(&self.manifests.lock());
            if got.is_none() {
                // this file plus its small siblings (same folder, same area), up to 2000
                let mut batch: Vec<(String, String)> = vec![(hash.clone(), node.name.clone())];
                {
                    let idx = self.index.lock();
                    for (i, n) in idx.nodes.iter() {
                        if batch.len() >= 2000 {
                            break;
                        }
                        if i.area == Area::Drive && !n.entry.is_folder() && n.entry.parent_id == node.entry.parent_id
                            && n.size > 0 && n.size <= MANIFEST_MAX && n.entry.id != node.entry.id {
                            batch.push((n.entry.hash(), n.name.clone()));
                        }
                    }
                }
                let hashes: Vec<String> = batch.iter().map(|(h, _)| h.clone()).collect();
                let (token, members) = self.api.manifest_mint(&hashes).await?;
                let by_name: HashMap<&str, &str> = batch.iter().map(|(h, n)| (n.as_str(), h.as_str())).collect();
                let now = Instant::now();
                let mut m = self.manifests.lock();
                let member_name = |mem: &serde_json::Value| mem["path"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("").to_string();
                let mut seen: HashMap<String, usize> = HashMap::new();
                for mem in &members {
                    *seen.entry(member_name(mem)).or_default() += 1;
                }
                for mem in &members {
                    let name = member_name(mem);
                    if seen.get(&name).copied().unwrap_or(0) > 1 {
                        continue; // two files of that name: which is which isn't known, read them directly
                    }
                    if let (Some(h), Some(i)) = (by_name.get(name.as_str()), mem["i"].as_u64()) {
                        m.insert(h.to_string(), (token.clone(), i, now));
                    }
                }
                m.retain(|_, (_, _, t)| t.elapsed() < MANIFEST_TTL);
                got = lookup(&m);
            }
        }
        let (token, i) = got.ok_or_else(|| anyhow!("file not in its download manifest"))?;
        self.api.manifest_file(&token, i, None).await
    }

    /// `ver` identifies the entry's current content (size + modified time): edits replace content
    /// in place under the same id, so a URL cached for the previous version must not be reused.
    async fn fetch_range(&self, id: i64, ver: &str, hash: &str, encrypted: bool, a: u64, b: u64) -> Result<Bytes> {
        // The storage URL is resolved per hydration request and shared by its parallel ranges
        // (cache entries expire after STORAGE_URL_TTL). Keyed by id + content version, and dropped
        // whenever this client uploads a new version.
        let ck = (id, encrypted, ver.to_string());
        for attempt in 0..2 {
            let cached = self.storage_urls.lock().get(&ck).filter(|(_, t)| t.elapsed() < STORAGE_URL_TTL).map(|(u, _)| u.clone());
            let url = match cached {
                Some(u) => u,
                None => {
                    let u = self.api.storage_url(hash, encrypted).await?;
                    self.storage_urls.lock().insert(ck.clone(), (u.clone(), Instant::now()));
                    u
                }
            };
            let r = match &url {
                Some(u) => self.api.get_storage_range(u, a, b).await,
                None => self.api.download(hash, Some((a, b)), encrypted).await,
            };
            match r {
                Err(e) if attempt == 0 && e.to_string().contains("expired") => {
                    self.storage_urls.lock().remove(&ck);
                }
                r => return r,
            }
        }
        unreachable!()
    }

    async fn base_nonce(&self, id: i64, ver: &str, hash: &str) -> Result<[u8; crypto::NONCE_SIZE]> {
        if let Some(n) = self.nonces.lock().get(&(id, ver.to_string())) {
            return Ok(*n);
        }
        let h = self.fetch_range(id, ver, hash, true, 0, crypto::HEADER_SIZE as u64 - 1).await?;
        let n = crypto::parse_header(&h)?;
        self.nonces.lock().insert((id, ver.to_string()), n);
        Ok(n)
    }

    // ------------------------------------------------------------------ local deletes / renames

    pub fn on_delete(self: &Arc<Self>, d: cf::CallbackData) {
        let me = self.clone();
        self.rt.spawn(async move {
            // Windows asks before it looks whether the folder is empty, and refuses the delete itself if
            // it isn't: nothing may happen on Drime then
            if holds_items(&d.path) {
                info!("{} is not empty: Windows won't delete it, Drime keeps it too", d.path.display());
                if let Err(e) = cf::ack_delete(&d.keys, true) {
                    warn!("{e:#}");
                }
                return;
            }
            let rel = me.rel_str(&d.path);
            let act = me.bus.start(Kind::Delete, &rel, Self::is_vault_path(Path::new(&rel)), 0);
            let file = Id::decode(&d.identity).and_then(|id| me.index.lock().nodes.get(&id).filter(|n| !n.entry.is_folder()).map(|n| (id, n.clone())));
            let ok = match me.handle_delete(&d).await {
                Ok(()) => {
                    me.bus.finish(act, None);
                    true
                }
                Err(e) => {
                    error!("delete {}: {e:#}", d.path.display());
                    me.bus.finish(act, Some(format!("delete on Drime failed, kept locally: {e:#}")));
                    false
                }
            };
            if let Err(e) = cf::ack_delete(&d.keys, ok) {
                warn!("{e:#}");
            }
            if let (true, Some((id, n))) = (ok, file) {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                me.delete_refused(&d.path, id, n).await;
            }
        });
    }

    /// Windows can still refuse a delete after we agreed (a read-only file, a running program): the
    /// file is here as before, so it comes back out of Drime's trash.
    async fn delete_refused(&self, abs: &Path, id: Id, n: Node) {
        let here = matches!(cf::placeholder_info(abs), Ok(Some(p)) if Id::decode(&p.identity) == Some(id));
        if !here || self.index.lock().nodes.contains_key(&id) {
            return;
        }
        info!("Windows didn't delete {}: restoring it on Drime", abs.display());
        let r = match id.area {
            Area::Vault => self.api.vault_restore(&[id.id]).await,
            Area::Drive => self.api.trash_restore(&[id.id]).await,
        };
        match r {
            Ok(()) => {
                self.index.lock().insert(id, n);
                self.note_local_change(&[id]);
            }
            Err(e) => {
                warn!("could not restore {}: {e:#}", abs.display());
                let message = format!("Windows didn't delete this file, but it is in Drime's trash and could not be restored: {e:#}");
                self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: self.rel_str(abs), message });
            }
        }
        self.relist.store(true, Ordering::Relaxed);
    }

    async fn handle_delete(&self, d: &cf::CallbackData) -> Result<()> {
        let Some(id) = Id::decode(&d.identity) else { return Ok(()) };
        self.refuse_hidden(&d.path, id)?;
        if !self.index.lock().nodes.contains_key(&id) {
            return Ok(()); // already gone on Drime
        }
        self.check_big_delete(&d.path, id, &d.process)?;
        info!("local delete: {} -> Drime trash (by {})", d.path.display(), d.process);
        self.api.delete(&[id.id], id.area == Area::Vault).await?;
        self.note_local_change_subtree(id);
        self.index.lock().remove_subtree(id);
        Ok(())
    }

    pub fn on_rename(self: &Arc<Self>, d: cf::CallbackData, target: PathBuf, target_in_scope: bool) {
        let me = self.clone();
        self.rt.spawn(async move {
            let rel = me.rel_str(&target);
            let act = me.bus.start(Kind::Rename, &rel, Self::is_vault_path(Path::new(&rel)), 0);
            let ok = match me.handle_rename(&d, &target, target_in_scope).await {
                Ok(()) => {
                    me.bus.finish(act, None);
                    true
                }
                Err(e) if e.is::<CrossArea>() => {
                    info!("refused moving {} between Drive and Vault (it is copied + deleted instead)", d.path.display());
                    me.bus.finish(act, None);
                    false
                }
                Err(e) => {
                    error!("rename {} -> {}: {e:#}", d.path.display(), target.display());
                    me.bus.finish(act, Some(format!("rename on Drime failed: {e:#}")));
                    false
                }
            };
            if let Err(e) = cf::ack_rename(&d.keys, ok) {
                warn!("{e:#}");
            }
        });
    }

    async fn handle_rename(&self, d: &cf::CallbackData, target: &Path, in_scope: bool) -> Result<()> {
        let Some(id) = Id::decode(&d.identity) else { return Ok(()) };
        if !self.index.lock().nodes.contains_key(&id) {
            return Ok(());
        }
        let trel = if in_scope { self.rel_of(target) } else { None };
        self.refuse_protected_path(&d.path, id)?;
        let Some(trel) = trel else {
            // moved out of the sync root: that's a delete on Drime
            self.refuse_hidden(&d.path, id)?;
            self.check_big_delete(&d.path, id, &d.process)?;
            info!("moved out of the sync root: {} -> Drime trash (by {})", d.path.display(), d.process);
            self.api.delete(&[id.id], id.area == Area::Vault).await?;
            self.note_local_change_subtree(id);
            self.index.lock().remove_subtree(id);
            return Ok(());
        };
        info!("local move/rename: {} -> {}", d.path.display(), target.display());
        if Self::area_of(&trel) != Some(id.area) {
            // Drive <-> Vault: refused; Explorer/programs fall back to copy + delete, which works
            bail!(CrossArea);
        }
        // renamed onto an existing file (replace): that file is gone here, so it goes to the Drime
        // trash first (Drime refuses a second entry with the same name)
        let replaced = self.index.lock().by_path.get(&key(&trel)).copied().filter(|o| *o != id);
        if let Some(o) = replaced {
            self.refuse_hidden(&self.abs(&trel), o)?;
            info!("{} replaced an existing file; moving the old one to the Drime trash", trel.display());
            self.api.delete(&[o.id], o.area == Area::Vault).await?;
            self.index.lock().remove_subtree(o);
            if let Err(e) = self.apply_local_move(id, trel.clone()).await {
                // the rename is refused here, so the old file stays at its place: put it back on
                // Drime too, or the next refresh would remove it as deleted
                warn!("{} could not be moved over the old file ({e:#}); restoring the old one", trel.display());
                let back = if o.area == Area::Vault { self.api.vault_restore(&[o.id]).await } else { self.api.trash_restore(&[o.id]).await };
                if let Err(r) = back {
                    warn!("restoring {} failed: {r:#}", trel.display());
                }
                return Err(e);
            }
            return Ok(());
        }
        self.apply_local_move(id, trel).await
    }

    /// Make Drime match a local rename/move of an item to `trel` (path below the sync root).
    /// The drive path ('/'-separated) of a local path or an entry, for protection checks.
    fn drive_paths(&self, abs: &Path, id: Option<Id>) -> Vec<String> {
        let strip = |rel: &Path| -> Option<String> {
            if Self::area_of(rel) != Some(Area::Drive) {
                return None;
            }
            Some(rel.components().skip(1).map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"))
        };
        let known = id.and_then(|i| self.index.lock().nodes.get(&i).map(|n| n.rel.clone()));
        self.rel_of(abs).iter().chain(known.iter()).filter_map(|r| strip(r)).collect()
    }

    /// Hold deletes of many files until the user allows them in OpenDrime. Windows wants an answer
    /// at once, so a held delete is refused; after "Allow" it can be done again.
    fn check_big_delete(&self, abs: &Path, id: Id, process: &str) -> Result<()> {
        let (max_files, max_bytes) = {
            let c = self.config.read();
            (c.confirm_delete_files, c.confirm_delete_mb.saturating_mul(1_000_000))
        };
        if max_files == 0 && max_bytes == 0 {
            return Ok(());
        }
        let (files, bytes) = {
            let idx = self.index.lock();
            match idx.nodes.get(&id) {
                None => (0, 0),
                Some(n) if !n.entry.is_folder() => (1, n.size),
                Some(n) => {
                    let root = n.rel.clone();
                    idx.nodes.iter().filter(|(i, n)| i.area == id.area && !n.entry.is_folder() && n.rel.starts_with(&root)).fold((0, 0), |(f, b), (_, n)| (f + 1, b + n.size))
                }
            }
        };
        let held = self.big_deletes.lock().add(abs, id, files, bytes, max_files, max_bytes, Instant::now());
        let Some(h) = held else { return Ok(()) };
        if !h.first {
            bail!("held: {} is below a folder whose deletion waits for your decision in OpenDrime", abs.display());
        }
        let rel = self.rel_str(&h.path);
        let gone = match h.already {
            0 => "Nothing of it was deleted on Drime.".to_string(),
            n => format!("{n} of them were already moved to Drime's trash; the rest is untouched."),
        };
        let msg = format!("Delete held: {} files, {:.1} GB in {rel}, by {process}. {gone} To go on, allow it and delete again.", h.files, h.bytes as f64 / 1e9);
        warn!("{msg}");
        self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: rel, message: msg.clone() });
        bail!(msg)
    }

    /// Take back what a held delete had already moved to Drime's trash.
    pub async fn undo_delete(&self, rel: &str) -> Result<usize> {
        let ids = self.big_deletes.lock().undo(&self.root.join(rel));
        for area in [Area::Drive, Area::Vault] {
            let of: Vec<i64> = ids.iter().filter(|i| i.area == area).map(|i| i.id).collect();
            for part in of.chunks(100) {
                match area {
                    Area::Vault => self.api.vault_restore(part).await?,
                    Area::Drive => self.api.trash_restore(part).await?,
                }
            }
        }
        info!("delete undone by the user: {rel}, {} items restored", ids.len());
        self.bus.clear_issue(rel);
        Ok(ids.len())
    }

    /// The user allows a held delete: everything in this folder may be deleted for ten minutes.
    pub fn allow_delete(&self, rel: &str) {
        info!("delete allowed by the user: {rel}");
        self.big_deletes.lock().allow(&self.root.join(rel), Instant::now());
        self.bus.clear_issue(rel);
    }

    /// Never delete, move or rename a protected folder, what is in it, or a folder above it.
    fn refuse_protected_path(&self, abs: &Path, id: Id) -> Result<()> {
        if self.drive_paths(abs, Some(id)).iter().any(|p| crate::config::touches_protected(p)) {
            bail!("refused: {} holds a protected folder of other software; change it in Drime's web app", abs.display());
        }
        Ok(())
    }

    /// Never delete a folder that also holds things this PC doesn't show (protected or excluded).
    fn refuse_hidden(&self, abs: &Path, id: Id) -> Result<()> {
        self.refuse_protected_path(abs, id)?;
        let cfg = self.config.read();
        if self.drive_paths(abs, Some(id)).iter().any(|p| cfg.hides_content_at(p)) {
            bail!("refused: {} also holds folders that are excluded from syncing; delete it in Drime's web app", abs.display());
        }
        Ok(())
    }

    async fn apply_local_move(&self, id: Id, trel: PathBuf) -> Result<()> {
        self.refuse_protected_path(&self.abs(&trel), id)?;
        if Self::area_of(&trel) != Some(id.area) || trel.components().count() < 2 {
            bail!("moving between Drive and Vault (or to the root) is not supported");
        }
        let new_name = trel.file_name().and_then(|s| s.to_str()).ok_or_else(|| anyhow!("bad target name"))?.to_string();
        let parent_rel = trel.parent().unwrap().to_path_buf();
        let new_parent = self.folder_id_for(&parent_rel)?;
        let (old_name, old_parent) = {
            let idx = self.index.lock();
            let n = idx.nodes.get(&id).ok_or_else(|| anyhow!("{} is no longer known", trel.display()))?;
            (n.name.clone(), n.entry.parent_id)
        };
        let vault = id.area == Area::Vault;
        if new_parent != old_parent {
            self.api.move_to(&[id.id], new_parent, vault).await?;
        }
        if new_name != old_name {
            info!("local rename: {old_name} -> {new_name}");
            match (&self.vault, vault) {
                (Some(v), true) => {
                    let initial = self.index.lock().nodes.get(&id).map(|n| n.entry.name.clone()).unwrap_or_default();
                    self.api.rename_vault(id.id, &v.keys.encrypt_name(&new_name)?, &initial).await?;
                }
                _ => self.api.rename(id.id, &new_name).await?,
            }
        }
        self.index.lock().move_node(id, trel, new_name, new_parent);
        self.note_local_change(&[id]);
        Ok(())
    }

    /// Drime folder id for a local folder path ("Drive" / "Vault" -> None = area root).
    fn folder_id_for(&self, rel: &Path) -> Result<Option<i64>> {
        if rel.components().count() == 1 {
            return Ok(None);
        }
        let idx = self.index.lock();
        let id = idx.by_path.get(&key(rel)).ok_or_else(|| anyhow!("{} is not synced yet", rel.display()))?;
        Ok(Some(id.id))
    }

    pub fn on_dehydrate(self: &Arc<Self>, d: cf::CallbackData) {
        // always allowed: content lives on Drime
        if let Err(e) = cf::ack_dehydrate(&d.keys, &d.identity, true) {
            warn!("{e:#}");
        }
    }

    // ------------------------------------------------------------------ local creates / edits

    pub fn queue_local(&self, p: PathBuf) {
        {
            let mut q = self.queued_recently.lock();
            if q.len() > 20_000 {
                q.retain(|_, t| t.elapsed() < Duration::from_secs(600));
            }
            q.insert(p.clone(), Instant::now());
        }
        self.pending.lock().insert(p, Instant::now());
    }

    /// Explorer adds up a folder's sync status from the Windows Search index, and the index keeps
    /// what it saw when a file was still a plain local file (before its upload made it a cloud
    /// placeholder): the folders above stay "sync pending". Ask the indexer to look again at the
    /// folders that received uploads (the top-most ones; it covers everything below them).
    async fn reindex_folders(&self, dirs: Vec<PathBuf>) {
        if dirs.is_empty() {
            return;
        }
        let set: HashSet<PathBuf> = dirs.into_iter().collect();
        let mut top: Vec<PathBuf> = set.iter().filter(|d| !d.ancestors().skip(1).any(|a| set.contains(a))).cloned().collect();
        if top.len() > 50 {
            // many places: one request for the whole sync root is cheaper
            top = vec![self.root.clone()];
        }
        let _ = tokio::task::spawn_blocking(move || {
            for d in &top {
                if let Err(e) = cf::reindex_search(d) {
                    debug!("reindex {}: {e:#}", d.display());
                }
            }
        })
        .await;
    }

    /// Explorer draws "sync pending" arrows on anything in the sync root that is not an in-sync
    /// placeholder. The root and the Drive / Vault folders are ours, not Drime entries: mark the
    /// root in sync and make the two folders in-sync placeholders (identity "area:<name>", which
    /// no Drime id decodes to, so the engine never treats them as entries).
    fn settle_top_folders(&self) {
        for name in [DRIVE_DIR, VAULT_DIR] {
            let p = self.root.join(name);
            if !p.is_dir() {
                continue;
            }
            // new items below inherit "contents not indexed" (see cf::set_not_content_indexed)
            let _ = cf::set_not_content_indexed(&p);
            match cf::placeholder_info(&p) {
                Ok(None) => {
                    if let Err(e) = cf::convert_to_placeholder(&p, format!("area:{name}").as_bytes()) {
                        debug!("{name} as placeholder: {e:#}");
                    }
                }
                Ok(Some(ph)) if !ph.in_sync => {
                    let _ = cf::set_in_sync(&p);
                }
                _ => {}
            }
        }
        if !matches!(cf::placeholder_info(&self.root), Ok(Some(ph)) if ph.in_sync) {
            if let Err(e) = cf::set_in_sync(&self.root) {
                debug!("root in sync: {e:#}");
            }
        }
    }

    /// Is the Drime entry `id` (new at this path) our own upload of the local file `abs` that a
    /// restart interrupted? Same name and size, created on Drime after the local file was last
    /// written. A different file that happens to share the name differs in size or is older.
    fn is_own_interrupted_upload(&self, id: Id, abs: &Path) -> bool {
        let Some(node) = self.index.lock().nodes.get(&id).cloned() else { return false };
        let Ok(meta) = std::fs::metadata(abs) else { return false };
        if node.entry.is_folder() || meta.len() != node.size {
            return false;
        }
        let created = node.entry.created_at.as_deref().map(|s| cf::filetime(Some(s))).unwrap_or(0);
        use std::os::windows::fs::MetadataExt;
        created == 0 || created >= meta.last_write_time() as i64
    }

    /// Was `p` (or a folder above it) queued in the last 30 minutes, i.e. seen arriving live?
    fn arrived_live(&self, p: &Path, recent: &HashMap<PathBuf, Instant>) -> bool {
        p.ancestors().any(|a| recent.contains_key(a))
    }

    /// Process local paths that have been quiet for a few seconds.
    pub async fn process_pending(self: &Arc<Self>) {
        if self.paused.load(Ordering::Relaxed) {
            return;
        }
        let ready: Vec<PathBuf> = {
            let mut p = self.pending.lock();
            let now = Instant::now();
            let fails = self.failures.lock();
            let uploading = self.uploading.lock();
            let r: Vec<PathBuf> = p
                .iter()
                // (changed again while it uploads: its turn comes after that)
                .filter(|(k, _)| uploading.is_empty() || !uploading.contains(&key(k)))
                .filter(|(k, t)| now.duration_since(**t) > Duration::from_secs(3) && fails.get(*k).map_or(true, |(_, nb)| *nb <= now))
                .map(|(k, _)| k.clone())
                .collect();
            drop(fails);
            for k in &r {
                p.remove(k);
            }
            r
        };
        if ready.is_empty() {
            return;
        }
        let mut ready = ready;
        self.batch_left.fetch_add(ready.len(), Ordering::Relaxed);
        if self.bus.status() == Status::UpToDate {
            self.report(Status::Syncing);
        }
        ready.sort_by_key(|p| p.components().count());
        let _g = self.work.lock().await;
        // one depth level at a time (parents exist on Drime before their children), each level in parallel
        use futures_util::stream::{self, StreamExt};
        let mut levels: Vec<Vec<PathBuf>> = vec![];
        for p in ready {
            let d = p.components().count();
            match levels.last_mut() {
                Some(l) if l[0].components().count() == d => l.push(p),
                _ => levels.push(vec![p]),
            }
        }
        for mut level in levels {
            // small files first: waiting for big ones would hold up thousands of them
            level.sort_by_cached_key(|p| std::fs::symlink_metadata(p).map_or(0, |m| if m.is_dir() { 0 } else { m.len() }));
            stream::iter(level.into_iter().map(|p| async move {
                // paused or stopping: what hasn't begun waits for the next round
                if self.gate() != crate::upload::Gate::Go {
                    self.queue_local(p);
                    self.batch_left.fetch_sub(1, Ordering::Relaxed);
                    return;
                }
                match self.process_local(&p, None).await {
                    Ok(true) => self.upload_beside(p),
                    r => self.settle(p, r.map(|_| ())),
                }
                self.batch_left.fetch_sub(1, Ordering::Relaxed);
            }))
            .buffer_unordered(LOCAL_PARALLEL)
            .collect::<Vec<()>>()
            .await;
        }
        self.round_over().await;
    }

    /// Nothing else waiting: up to date (not when paused, offline...)
    async fn round_over(&self) {
        if self.pending_count() == 0 {
            let dirs: Vec<PathBuf> = self.touched_dirs.lock().drain().collect();
            self.reindex_folders(dirs).await;
            if self.bus.status() == Status::Syncing {
                self.report(Status::UpToDate);
            }
        }
    }

    /// Upload a large file in its own task: small changes, refreshes, pausing and quitting don't wait
    /// for it. It holds `work` while it looks at the local file and while it settles the result.
    fn upload_beside(self: &Arc<Self>, p: PathBuf) {
        /// also when the task panics or is dropped
        struct Mark(Arc<Engine>, String);
        impl Drop for Mark {
            fn drop(&mut self) {
                self.0.uploading.lock().remove(&self.1);
                if self.0.skipped.swap(false, Ordering::Relaxed) {
                    self.0.relist.store(true, Ordering::Relaxed);
                }
            }
        }
        let k = key(&p);
        if !self.uploading.lock().insert(k.clone()) {
            self.queue_local(p);
            return;
        }
        let me = self.clone();
        let mark = Mark(self.clone(), k);
        let g = self.clone();
        let gate: Arc<dyn Fn() -> crate::upload::Gate + Send + Sync> = Arc::new(move || g.gate());
        self.rt.spawn(crate::upload::GATE.scope(gate, async move {
            let r = async {
                let _turn = crate::upload::large_file().await?;
                crate::upload::gate().await?;
                let work = me.work.lock().await;
                me.process_local(&p, Some(work)).await
            }
            .await;
            if r.is_err() && std::fs::symlink_metadata(&p).is_err() {
                // moved with its folder, for example: the next listing finds it where it is now
                me.relist.store(true, Ordering::Relaxed);
            }
            me.settle(p, r.map(|_| ()));
            drop(mark);
            me.round_over().await;
        }));
    }

    /// After `stop`: wait for the large uploads to end.
    pub async fn uploads_ended(&self) {
        for _ in 0..300 {
            if self.uploading.lock().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        warn!("uploads still running at the stop");
    }

    /// One local path is done: forget its failures, or try it again later.
    fn settle(&self, p: PathBuf, r: Result<()>) {
        let Err(e) = r else {
            self.failures.lock().remove(&p);
            return;
        };
        warn!("{}: {e:#}", p.display());
        // passing states, not problems: retried quietly (no issue, no notification)
        let full = format!("{e:#}");
        let retry = [
            "in use", "sync stopped", "not synced yet", "HTTP 503", "HTTP 429", "Too many files are being saved",
            // dropped connections: the upload simply runs again
            "error sending request", "connection closed", "operation timed out", "connection reset",
        ]
            .iter()
            .any(|m| full.contains(m));
        if retry {
            self.queue_local(p);
        } else {
            // back off 1, 2, 4 ... 60 min per path; report only the first failure
            let n = {
                let mut f = self.failures.lock();
                let n = f.get(&p).map_or(1, |(n, _)| n + 1);
                let wait = Duration::from_secs(60 * (1u64 << (n - 1).min(6)).min(60));
                f.insert(p.clone(), (n, Instant::now() + wait));
                n
            };
            if n == 1 {
                self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: self.rel_str(&p), message: format!("{e:#}") });
            }
            self.queue_local(p);
        }
    }

    /// Handle one changed local path. `Ok(true)`: a large file, to be uploaded by `upload_beside`, which
    /// passes the `work` lock it holds; it is free while the content is sent.
    async fn process_local(self: &Arc<Self>, abs: &Path, work: Option<tokio::sync::MutexGuard<'_, ()>>) -> Result<bool> {
        let Ok(meta) = std::fs::symlink_metadata(abs) else { return Ok(false) };
        let Some(rel) = self.rel_of(abs) else { return Ok(false) };
        let Some(area) = Self::area_of(&rel) else { return Ok(false) };
        if rel.components().count() < 2 {
            return Ok(false);
        }
        if area == Area::Vault && self.vault.is_none() {
            return Ok(false);
        }
        let name = rel.file_name().unwrap().to_string_lossy().to_string();
        if ignored(&name) {
            return Ok(false);
        }
        // something created locally at the place of a protected folder is never uploaded into it
        if self.drive_paths(abs, None).iter().any(|p| crate::config::protection(p) == Some(crate::config::Relation::Inside)) {
            debug!("{}: protected, not uploaded", rel.display());
            return Ok(false);
        }
        // what the settings exclude from syncing stays on this PC only (uploading it would make the
        // next refresh, which leaves it out, remove it here)
        if let Some(p) = self.drive_paths(abs, None).into_iter().find(|p| self.config.read().is_excluded(p)) {
            if self.config.read().excluded.iter().any(|x| x.trim_matches('/').eq_ignore_ascii_case(&p)) {
                self.bus.issue(crate::events::Issue { ts: crate::events::now_ms(), path: rel.to_string_lossy().to_string(), message: "This folder is excluded from syncing in Settings, so it stays on this PC only.".into() });
            }
            debug!("{}: excluded from syncing, not uploaded", rel.display());
            return Ok(false);
        }
        let attrs = cf::attributes(abs).unwrap_or(0);
        let ph = cf::placeholder_info(abs)?;
        let parent_rel = rel.parent().unwrap().to_path_buf();
        if let (Some(ph), true) = (&ph, meta.is_dir()) {
            // Explorer's folder commands: "Always keep on this device" / "Free up space"
            if ph.in_sync && attrs & cf::ATTR_PINNED != 0 {
                info!("keep folder on device: {}", rel.display());
                self.bus.note(Kind::Pin, &rel.to_string_lossy(), area == Area::Vault);
                let p = abs.to_path_buf();
                tokio::task::spawn_blocking(move || hydrate_tree(&p));
            } else if ph.in_sync && attrs & cf::ATTR_UNPINNED != 0 {
                info!("free up folder: {}", rel.display());
                self.bus.note(Kind::Free, &rel.to_string_lossy(), area == Area::Vault);
                let p = abs.to_path_buf();
                tokio::task::spawn_blocking(move || free_up(&p));
            }
        }
        if let Some(ph) = &ph {
            // pin/unpin requests from Explorer or `attrib`
            if !meta.is_dir() && ph.in_sync {
                if attrs & cf::ATTR_UNPINNED != 0 && !cf::is_dehydrated(abs) {
                    info!("free up space: {}", rel.display());
                    self.bus.note(Kind::Free, &rel.to_string_lossy(), area == Area::Vault);
                    // Windows refuses while the file is busy (0x8007017C right after an upload in
                    // a freed-up folder): not a problem for the user, the next pass frees it
                    if let Err(e) = cf::dehydrate(abs) {
                        info!("could not free up {} yet: {e:#}", rel.display());
                    }
                    return Ok(false);
                }
                if attrs & cf::ATTR_PINNED != 0 && cf::is_dehydrated(abs) {
                    info!("keep on device: {}", rel.display());
                    self.bus.note(Kind::Pin, &rel.to_string_lossy(), area == Area::Vault);
                    let p = abs.to_path_buf();
                    tokio::task::spawn_blocking(move || cf::hydrate(&p)).await??;
                    return Ok(false);
                }
            }
            if ph.in_sync || meta.is_dir() {
                return Ok(false);
            }
            // Windows clears the in-sync flag on renames and attribute changes too. Only treat the
            // file as edited if its content can have changed: it has local data and its size or
            // last-write time differ from what was synced.
            if cf::is_dehydrated(abs) {
                cf::set_in_sync(abs)?;
                return Ok(false);
            }
            if let Some(id) = Id::decode(&ph.identity) {
                let node = self.index.lock().nodes.get(&id).cloned();
                if let Some(n) = node {
                    use std::os::windows::fs::MetadataExt;
                    let mtime = meta.last_write_time() as i64;
                    let remote_mtime = cf::filetime(n.entry.updated_at.as_deref());
                    if meta.len() == n.size && (Some(mtime) == n.synced_mtime || mtime == remote_mtime) && !self.repairs.lock().contains(&id) {
                        debug!("{}: metadata-only change, marking in sync", rel.display());
                        cf::set_in_sync(abs)?;
                        return Ok(false);
                    }
                }
            }
        }
        let parent = self.folder_id_for(&parent_rel)?;
        if meta.is_dir() {
            if ph.is_some() {
                return Ok(false);
            }
            info!("new folder: {}", rel.display());
            self.bus.note(Kind::NewFolder, &rel.to_string_lossy(), area == Area::Vault);
            let (remote_name, vault_id) = match (area, &self.vault) {
                (Area::Vault, Some(v)) => (v.keys.encrypt_name(&name)?, Some(v.id)),
                _ => (name.clone(), None),
            };
            let e = self.api.create_folder(&remote_name, parent, vault_id).await?;
            let id = Id { area, id: e.id };
            cf::convert_to_placeholder(abs, &id.encode())?;
            self.touched_dirs.lock().insert(abs.to_path_buf());
            self.index.lock().insert(id, Node { entry: e, name, rel: rel.clone(), size: 0, synced_mtime: None });
            self.recent_uploads.lock().insert(id, Instant::now());
            // children were probably queued before the folder existed on Drime
            for c in std::fs::read_dir(abs)?.flatten() {
                self.queue_local(c.path());
            }
            return Ok(false);
        }
        // file: new, or a placeholder whose content changed locally
        let large = meta.len() > crate::api::SMALL_UPLOAD_MAX;
        if large && work.is_none() {
            return Ok(true);
        }
        let before = file_stamp(abs);
        // (a small Vault file is there twice for a moment: as it is and encrypted)
        let _mem = if !large && meta.len() > BIG_UPLOAD { Some(crate::upload::memory(meta.len() * 2).await?) } else { None };
        let src = crate::upload::FileSource::new(abs)?;
        let data = if large { Data::File(src) } else { Data::Mem(Data::File(src).bytes().await?) };
        // a plain file where Drime already has one at this path: programs that save by truncating or
        // replacing the file turn our placeholder into a normal file. It is the next version of that
        // entry, not a new file (uploading it as new left duplicates on Drime).
        let known = if ph.is_none() {
            let idx = self.index.lock();
            idx.by_path.get(&key(&rel)).copied().filter(|i| i.area == area && idx.nodes.get(i).is_some_and(|n| !n.entry.is_folder()))
        } else {
            None
        };
        if let Some(id) = known.filter(|i| self.arrived.lock().contains(i) && self.is_own_interrupted_upload(*i, abs)) {
            // our own upload that a restart cut off after Drime stored it: adopt, don't copy
            cf::convert_to_placeholder(abs, &id.encode())?;
            let _ = cf::set_in_sync(abs);
            info!("adopted interrupted upload {}", rel.display());
            return Ok(false);
        }
        if known.is_some_and(|i| self.arrived.lock().contains(&i)) {
            // ...unless that entry came to this path from Drime just now (moved/created there) while
            // this file is new here: a name clash, not an edit. Keep both.
            let c = conflict_name(abs);
            std::fs::rename(abs, &c)?;
            warn!("name clash with an item that just arrived on Drime: keeping the local one as {}", c.display());
            self.queue_local(c);
            return Ok(false);
        }
        info!("upload: {} ({} bytes)", rel.display(), data.len());
        let act = self.bus.start(Kind::Upload, &rel.to_string_lossy(), area == Area::Vault, data.len());
        // multipart parts report as they finish, so the popup's bar and speed move during big uploads
        let total = data.len();
        let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let me = self.clone();
        let progress: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |n| {
            let done = sent.fetch_add(n, Ordering::Relaxed) + n;
            me.bus.progress(act, done.min(total));
        });
        let me = self.clone();
        let gate: Arc<dyn Fn() -> crate::upload::Gate + Send + Sync> = Arc::new(move || me.gate());
        let beside = work.is_some();
        drop(work);
        let r = crate::upload::GATE
            .scope(gate, crate::api::UPLOAD_PROGRESS.scope(progress, self.upload_local(abs, rel.clone(), area, name, parent, data, ph, known, before, beside)))
            .await;
        self.bus.finish(act, r.as_ref().err().map(|e| format!("upload failed: {e:#}")));
        r.map(|_| false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_local(self: &Arc<Self>, abs: &Path, rel: PathBuf, area: Area, name: String, parent: Option<i64>, data: Data, ph: Option<cf::PlaceholderInfo>, known: Option<Id>, before: Option<(u64, u64)>, beside: bool) -> Result<()> {
        let old = ph.as_ref().and_then(|p| Id::decode(&p.identity)).or(known);
        let size = data.len();
        let entry = match (area, &self.vault, &data) {
            (Area::Vault, Some(v), Data::File(src)) => {
                let replaced = match old.filter(|o| o.area == Area::Vault) {
                    Some(o) => match self.api.replace_vault_file(o.id, src, &v.keys).await {
                        Ok((mut e, w)) => {
                            e.id = o.id;
                            Some((e, w))
                        }
                        Err(err) => {
                            // a file that changed meanwhile starts over, not as a new file
                            src.unchanged()?;
                            warn!("vault replace in place failed ({err:#}); uploading as a new file");
                            None
                        }
                    },
                    None => None,
                };
                let (mut e, wrapped) = match replaced {
                    Some(x) => x,
                    None => self.api.upload_vault_file(v.id, v.workspace, parent, &v.keys.encrypt_name(&name)?, src, &v.keys).await?,
                };
                if e.wrapped_file_key.is_none() {
                    e.wrapped_file_key = Some(wrapped);
                }
                e
            }
            (Area::Vault, Some(v), Data::Mem(data)) => {
                let fkey = crypto::random_key();
                let wrapped = v.keys.wrap_file_key(&fkey);
                let (mut enc, header) = crypto::Encryptor::new(fkey);
                let mut out = Vec::with_capacity(crypto::encrypted_size(size) as usize);
                out.extend(header);
                for b in data.chunks(crypto::BLOCK) {
                    out.extend(enc.block(b));
                }
                let out = Bytes::from(out);
                let replaced = match old.filter(|o| o.area == Area::Vault) {
                    Some(o) => match self.api.replace_vault(o.id, out.clone(), &wrapped).await {
                        Ok(mut e) => {
                            e.id = o.id;
                            Some(e)
                        }
                        Err(err) => {
                            warn!("vault replace in place failed ({err:#}); uploading as a new file");
                            None
                        }
                    },
                    None => None,
                };
                let mut e = match replaced {
                    Some(e) => e,
                    None => self.api.upload_vault(v.id, v.workspace, parent, &v.keys.encrypt_name(&name)?, &wrapped, out).await?,
                };
                if e.wrapped_file_key.is_none() {
                    e.wrapped_file_key = Some(wrapped);
                }
                e
            }
            _ => match old.filter(|o| o.area == Area::Drive) {
                // an edit of an existing drive file: replace in place, Drime keeps the old version
                Some(o) => match self.api.replace_content(o.id, &name, data.clone()).await {
                    Ok(mut e) => {
                        e.id = o.id;
                        if e.name.is_empty() {
                            e.name = name.clone();
                        }
                        e
                    }
                    Err(err) => {
                        if let Data::File(src) = &data {
                            src.unchanged()?;
                        }
                        self.go_on()?;
                        warn!("replace in place failed ({err:#}); uploading as a new file");
                        self.api.upload(parent, &name, data).await?
                    }
                },
                None => self.api.upload(parent, &name, data).await?,
            },
        };
        // from here on the local side: not while a refresh is applied or a round runs
        let _work = if beside { Some(self.work.lock().await) } else { None };
        let id = Id { area, id: entry.id };
        // meanwhile a refresh may have found the folder deleted or replaced on Drime: what was sent
        // into the old one is not where this file belongs
        let still = self.folder_id_for(rel.parent().unwrap_or(Path::new("")));
        if beside && !still.is_ok_and(|f| f == parent) {
            info!("the folder of {} changed on Drime during the upload; uploading it again", rel.display());
            if old.map(|o| o.id) != Some(entry.id) {
                let _ = self.api.delete(&[entry.id], area == Area::Vault).await;
            }
            self.queue_local(abs.to_path_buf());
            return Ok(());
        }
        // only mark it in sync if the file is still exactly what we uploaded; otherwise the newer
        // change must upload next (marking it in sync would hide it)
        if !abs.exists() && (ph.is_none() || beside) {
            // moved away or deleted while it was uploading: the upload is an orphan
            info!("{} went away during its upload; moving the upload to the Drime trash", rel.display());
            self.relist.store(true, Ordering::Relaxed);
            if old.map(|o| o.id) != Some(entry.id) {
                let _ = self.api.delete(&[entry.id], area == Area::Vault).await;
            }
            return Ok(());
        }
        let unchanged = before.is_some() && file_stamp(abs) == before;
        match (ph.is_none(), unchanged) {
            (true, true) => cf::convert_to_placeholder(abs, &id.encode())?,
            (true, false) => cf::convert_to_placeholder_dirty(abs, &id.encode())?,
            (false, true) => cf::update_placeholder_meta(abs, &id.encode(), size)?,
            (false, false) => cf::set_identity_dirty(abs, &id.encode())?,
        }
        if !unchanged {
            info!("{} changed during its upload; uploading the newer version next", rel.display());
            self.queue_local(abs.to_path_buf());
        }
        if let Some(old) = old.filter(|o| o.id != entry.id) {
            // replaced content: the new upload supersedes the old entry
            if let Err(e) = self.api.delete(&[old.id], area == Area::Vault).await {
                warn!("could not trash the previous version of {}: {e:#}", rel.display());
            }
            self.index.lock().nodes.remove(&old);
            self.note_local_change(&[old]); // a listing under way may still have it
        }
        let mut idx = self.index.lock();
        idx.by_path.remove(&key(&rel));
        // a new version of this entry: forget download URLs / nonces cached for the old one
        self.storage_urls.lock().retain(|k, _| k.0 != id.id);
        self.nonces.lock().retain(|k, _| k.0 != id.id);
        use std::os::windows::fs::MetadataExt;
        let synced_mtime = std::fs::metadata(abs).ok().map(|m| m.last_write_time() as i64);
        // Drive: the response names the stored object like the listing does. Vault: the response
        // may differ from the listing in what it carries, so the next listing sets it (as for a
        // file from before tags were kept).
        match entry.content_tag().filter(|_| area == Area::Drive) {
            Some(t) => self.content_tags.lock().insert(id, t.to_string()),
            None => self.content_tags.lock().remove(&id),
        };
        if let Some(o) = old {
            if self.repairs.lock().remove(&o) {
                info!("{} uploaded again from this PC", rel.display());
            }
        }
        idx.insert(id, Node { entry, name, rel, size, synced_mtime });
        self.recent_uploads.lock().insert(id, Instant::now());
        // a listing may have shown it before this: it is ours, not something that arrived
        self.arrived.lock().remove(&id);
        drop(idx);
        // copied-in files may not have inherited it from the folder
        let _ = cf::set_not_content_indexed(abs);
        if let Some(p) = abs.parent() {
            self.touched_dirs.lock().insert(p.to_path_buf());
        }
        Ok(())
    }

    /// Remember that we just changed these entries on Drime: a refresh whose tree was fetched
    /// before that must not undo it (move a renamed folder back, recreate a deleted file).
    fn note_local_change(&self, ids: &[Id]) {
        let now = Instant::now();
        let mut r = self.recent_uploads.lock();
        for i in ids {
            r.insert(*i, now);
        }
    }

    fn note_local_change_subtree(&self, id: Id) {
        let ids: Vec<Id> = {
            let idx = self.index.lock();
            match idx.nodes.get(&id).map(|n| n.rel.clone()) {
                Some(root) => idx.nodes.iter().filter(|(i, n)| i.area == id.area && (n.rel == root || n.rel.starts_with(&root))).map(|(i, _)| *i).collect(),
                None => vec![id],
            }
        };
        self.note_local_change(&ids);
    }

    /// Keep a local item whose Drime entry vanished right after we uploaded it (or that changed
    /// here while it was deleted on Drime): make it a normal local item again and upload it anew.
    /// Its old entry is gone (or in the Drime trash), so it is uploaded as a new one.
    fn detach_and_reupload(&self, abs: &Path) {
        match cf::revert_placeholder(abs) {
            Ok(()) => self.queue_local(abs.to_path_buf()),
            Err(e) => warn!("could not detach {}: {e:#}", abs.display()),
        }
    }

    /// Was this placeholder file edited here since it was last synced? Windows also clears the
    /// in-sync flag on renames and attribute changes, so size and last-write time decide when
    /// the previous index knows the file.
    fn locally_changed(&self, abs: &Path, id: Id, in_sync: bool) -> bool {
        if cf::is_dehydrated(abs) {
            return false;
        }
        use std::os::windows::fs::MetadataExt;
        let Ok(m) = std::fs::metadata(abs) else { return false };
        match self.prev_files.lock().get(&id) {
            Some(&(size, synced, remote)) => {
                let mtime = m.last_write_time() as i64;
                m.len() != size
                    || match synced {
                        Some(s) => mtime != s && mtime != remote,
                        // not uploaded in this run (e.g. after a restart): Windows' flag decides
                        None => !in_sync && mtime != remote,
                    }
            }
            None => !in_sync,
        }
    }

    /// Does a folder hold anything that is only here (new, edited, or uploaded moments ago)?
    fn has_local_only(&self, dir: &Path) -> Option<PathBuf> {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if !is_dir && ignored(&e.file_name().to_string_lossy()) {
                    continue;
                }
                match cf::placeholder_info(&p) {
                    Ok(None) => return Some(p),
                    Ok(Some(ph)) => {
                        let Some(i) = Id::decode(&ph.identity) else { continue };
                        if !is_dir && self.locally_changed(&p, i, ph.in_sync) {
                            return Some(p);
                        }
                    }
                    Err(_) => {}
                }
                if is_dir {
                    stack.push(p);
                }
            }
        }
        None
    }
}

/// A rename between Drive and the Vault (different encryption): refused on purpose.
#[derive(Debug)]
struct CrossArea;
impl std::fmt::Display for CrossArea {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("moving between Drive and Vault is done as copy + delete")
    }
}
impl std::error::Error for CrossArea {}

type SharedWindow = futures_util::future::Shared<futures_util::future::BoxFuture<'static, Result<Bytes, String>>>;

/// (size, last write time) of a file, to tell whether it changed while we were busy with it.
fn file_stamp(p: &Path) -> Option<(u64, u64)> {
    use std::os::windows::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.len(), m.last_write_time()))
}

pub fn file_category(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "avif" | "bmp" | "svg" | "tif" | "tiff" | "raw" | "cr2" | "nef" | "dng" | "psd" => "Images",
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v" | "wmv" | "mts" => "Videos",
        "mp3" | "wav" | "flac" | "m4a" | "ogg" | "aac" | "wma" => "Audio",
        "pdf" | "doc" | "docx" | "odt" | "rtf" | "txt" | "md" | "pages" | "xls" | "xlsx" | "ods" | "csv" | "ppt" | "pptx" | "odp" | "key" | "epub" | "chm" => "Documents",
        "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "zst" | "bz2" | "iso" | "img" | "dmg" => "Archives & images",
        "exe" | "msi" | "dll" | "sys" | "bat" | "cmd" | "ps1" | "lnk" | "url" | "appx" => "Programs",
        "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "cs" | "java" | "go" | "html" | "css" | "json" | "yaml" | "yml" | "toml" | "xml" | "ino" | "sh" => "Code",
        "f3d" | "stl" | "step" | "stp" | "obj" | "3mf" | "dwg" | "dxf" | "blend" | "fbx" | "gcode" => "3D & CAD",
        _ => "Other",
    }
}

/// Bytes that actually take space on this PC under `root` (hydrated files; online-only ones don't count).
/// The placeholder state of everything below these folders, read by several threads. Items that
/// are not placeholders (or could not be read) are left out.
fn read_placeholders(roots: Vec<PathBuf>) -> HashMap<PathBuf, cf::PlaceholderInfo> {
    const THREADS: usize = 8;
    // (folders to read, threads reading one right now)
    let queue = std::sync::Mutex::new((roots, 0usize));
    let more = std::sync::Condvar::new();
    let all = std::sync::Mutex::new(HashMap::new());
    std::thread::scope(|s| {
        for _ in 0..THREADS {
            s.spawn(|| {
                let mut mine = Vec::new();
                loop {
                    let dir = {
                        let mut q = queue.lock().unwrap();
                        loop {
                            if let Some(d) = q.0.pop() {
                                q.1 += 1;
                                break Some(d);
                            }
                            if q.1 == 0 {
                                break None; // nothing left and nobody can add more
                            }
                            q = more.wait(q).unwrap();
                        }
                    };
                    let Some(dir) = dir else { break };
                    let mut sub = Vec::new();
                    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                        let p = e.path();
                        if e.file_type().is_ok_and(|t| t.is_dir()) {
                            sub.push(p.clone());
                        }
                        if let Ok(Some(ph)) = cf::placeholder_info(&p) {
                            mine.push((p, ph));
                        }
                    }
                    let mut q = queue.lock().unwrap();
                    q.0.extend(sub);
                    q.1 -= 1;
                    drop(q);
                    more.notify_all();
                }
                all.lock().unwrap().extend(mine);
            });
        }
    });
    all.into_inner().unwrap()
}

/// Bring a freshly fetched index up to date with what this app changed on Drime while it was being
/// fetched (`recent`: true = changed after the fetch began): keep our new items and new versions, drop
/// our deletions. True if the listing had another version of a file than we have.
fn carry_recent(old: &Index, fresh: &mut Index, recent: &HashMap<Id, bool>) -> bool {
    let mut differs = false;
    for id in recent.iter().filter(|(_, during)| **during).map(|(i, _)| *i) {
        match (old.nodes.get(&id), fresh.nodes.contains_key(&id)) {
            (Some(n), false) => fresh.insert(id, n.clone()),
            (None, true) => {
                if let Some(n) = fresh.nodes.remove(&id) {
                    if fresh.by_path.get(&key(&n.rel)) == Some(&id) {
                        fresh.by_path.remove(&key(&n.rel));
                    }
                }
            }
            // a file we replaced: the listing may still have the version before (where it is, is
            // settled by `reconcile`)
            (Some(o), true) if !o.entry.is_folder() => {
                if let Some(n) = fresh.nodes.get_mut(&id) {
                    if n.size != o.size || n.entry.content_tag() != o.entry.content_tag() {
                        differs = true;
                        n.size = o.size;
                        n.entry = Entry { name: n.entry.name.clone(), parent_id: n.entry.parent_id, ..o.entry.clone() };
                    }
                }
            }
            _ => {}
        }
    }
    differs
}

/// Deletes of the last minute, what is held, and what the user allowed.
#[derive(Default)]
struct DeleteWatch {
    recent: std::collections::VecDeque<(Instant, PathBuf, Id, usize, u64)>,
    allowed: Vec<(PathBuf, Instant)>,
    held: Vec<HeldFolder>,
}

/// Deletes below `path` are refused until the user decides (or nothing happened for a while).
struct HeldFolder {
    path: PathBuf,
    since: Instant,
    /// what had already gone to the trash before the limit was reached
    deleted: Vec<Id>,
}

struct Held {
    path: PathBuf,
    files: usize,
    bytes: u64,
    already: usize,
    /// newly held
    first: bool,
}

impl DeleteWatch {
    const WINDOW: Duration = Duration::from_secs(60);
    const DECISION: Duration = Duration::from_secs(600);

    #[allow(clippy::too_many_arguments)]
    fn add(&mut self, path: &Path, id: Id, files: usize, bytes: u64, max_files: usize, max_bytes: u64, now: Instant) -> Option<Held> {
        self.allowed.retain(|(_, t)| now.duration_since(*t) < Self::DECISION);
        if self.allowed.iter().any(|(p, _)| path.starts_with(p)) {
            return None;
        }
        self.held.retain(|h| now.duration_since(h.since) < Self::DECISION);
        if let Some(h) = self.held.iter_mut().find(|h| path.starts_with(&h.path)) {
            h.since = now;
            return Some(Held { path: h.path.clone(), files, bytes, already: h.deleted.len(), first: false });
        }
        self.recent.retain(|(t, ..)| now.duration_since(*t) < Self::WINDOW);
        let (f, b) = self.recent.iter().fold((files, bytes), |(f, b), r| (f + r.3, b + r.4));
        if (max_files == 0 || f <= max_files) && (max_bytes == 0 || b <= max_bytes) {
            self.recent.push_back((now, path.to_path_buf(), id, files, bytes));
            return None;
        }
        // too big on its own: this item; else the folder all the recent ones have in common
        let own = (max_files > 0 && files > max_files) || (max_bytes > 0 && bytes > max_bytes);
        let mut common = path.to_path_buf();
        if !own {
            common = path.parent().unwrap_or(path).to_path_buf();
            for (_, p, ..) in &self.recent {
                while !p.starts_with(&common) && common.pop() {}
            }
        }
        let deleted: Vec<Id> = self.recent.iter().filter(|r| r.1.starts_with(&common)).map(|r| r.2).collect();
        let already = deleted.len();
        self.held.push(HeldFolder { path: common.clone(), since: now, deleted });
        Some(Held { path: common, files: if own { files } else { f }, bytes: if own { bytes } else { b }, already, first: true })
    }

    fn allow(&mut self, path: &Path, now: Instant) {
        self.allowed.push((path.to_path_buf(), now));
        self.held.retain(|h| h.path != path);
    }

    /// Take what was already deleted before this folder was held.
    fn undo(&mut self, path: &Path) -> Vec<Id> {
        let ids: Vec<Id> = self.held.iter().filter(|h| h.path == path).flat_map(|h| h.deleted.clone()).collect();
        self.held.retain(|h| h.path != path);
        self.recent.retain(|r| !ids.contains(&r.2));
        ids
    }
}

fn known_ids(idx: &Index, last: Option<&HashMap<Id, String>>) -> Vec<Id> {
    let mut all: HashSet<Id> = idx.nodes.keys().copied().collect();
    all.extend(last.into_iter().flat_map(|l| l.keys().copied()));
    all.into_iter().collect()
}

/// Entries that are new or elsewhere compared with the index, or with the last run where the index
/// doesn't know them yet. Nothing on the very first run.
fn arrived_in(old: &Index, last: Option<&HashMap<Id, String>>, fresh: &Index) -> HashSet<Id> {
    if old.nodes.is_empty() && last.is_none() {
        return HashSet::new();
    }
    let before = |i: &Id| old.nodes.get(i).map(|o| key(&o.rel)).or_else(|| last.and_then(|l| l.get(i).cloned()));
    fresh.nodes.iter().filter(|(i, n)| before(i) != Some(key(&n.rel))).map(|(i, _)| *i).collect()
}

/// Would applying a listing that lacks `gone` of `known` items look like a broken listing or a
/// mass delete rather than everyday changes?
fn suspicious_loss(known: usize, gone: usize) -> bool {
    (known >= 3 && gone == known) || (gone >= 50 && gone * 4 >= known) || gone >= 5000
}

/// How long a confirmed loss may wait for the refresh that applies it.
const ACCEPT_VALID: Duration = Duration::from_secs(30 * 60);

/// A listing that is held, what the user was told is missing, and whether that was confirmed.
struct LossHold {
    since: SystemTime,
    noted: Instant,
    shown: HashSet<Id>,
    message: String,
    accepted: Option<Instant>,
}

impl LossHold {
    /// Is more missing than the user was told (beyond everyday changes)?
    fn grown(&self, known: usize, gone: &HashSet<Id>) -> bool {
        suspicious_loss(known, gone.difference(&self.shown).count())
    }

    fn covers(&self, known: usize, gone: &HashSet<Id>, now: Instant) -> bool {
        self.accepted.is_some_and(|t| now.duration_since(t) <= ACCEPT_VALID) && !self.grown(known, gone)
    }

    /// Does the user have to be told (again)?
    fn outdated(&self, known: usize, gone: &HashSet<Id>, now: Instant) -> bool {
        self.grown(known, gone) || self.accepted.is_some() || now.duration_since(self.noted) > Duration::from_secs(3600)
    }
}

/// " (Drive\a: 120, Drive\b: 3)" for paths like "Drive\a\x.txt".
fn top_folders(rels: impl Iterator<Item = String>) -> String {
    let mut n: HashMap<String, usize> = HashMap::new();
    for r in rels {
        let key: Vec<&str> = r.split('\\').take(2).collect();
        *n.entry(key.join("\\")).or_default() += 1;
    }
    let mut v: Vec<(String, usize)> = n.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if v.is_empty() {
        return String::new();
    }
    let more = if v.len() > 3 { ", …" } else { "" };
    format!(" ({}{more})", v.iter().take(3).map(|(p, c)| format!("{p}: {c}")).collect::<Vec<_>>().join(", "))
}

/// Marked online-only, but its content is still on this PC.
fn missed_free_up(attrs: u32) -> bool {
    attrs & cf::ATTR_UNPINNED != 0 && attrs & (cf::ATTR_RECALL_ON_DATA_ACCESS | cf::ATTR_OFFLINE) == 0
}

pub fn local_bytes(root: &Path) -> u64 {
    use std::os::windows::fs::MetadataExt;
    let mut total = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else if m.file_attributes() & (cf::ATTR_RECALL_ON_DATA_ACCESS | cf::ATTR_OFFLINE) == 0 {
                total += m.len();
            }
        }
    }
    total
}

/// Download every online-only file under `dir`, 8 at a time.
pub fn hydrate_tree(dir: &Path) {
    let mut files = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            // an explicit "free up space" below a kept folder wins: never download those again
            if cf::attributes(&p).unwrap_or(0) & cf::ATTR_UNPINNED != 0 {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if cf::is_dehydrated(&p) {
                files.push(p);
            }
        }
    }
    let files = std::sync::Mutex::new(files);
    std::thread::scope(|s| {
        for _ in 0..32 {
            s.spawn(|| loop {
                let next = files.lock().unwrap().pop();
                let Some(p) = next else { break };
                if let Err(e) = cf::hydrate(&p) {
                    warn!("{e:#}");
                }
            });
        }
    });
}

/// Free up space under `dir`: dehydrate every in-sync file that isn't pinned. Returns (files, bytes).
pub fn free_up(dir: &Path) -> (usize, u64) {
    let (mut n, mut bytes) = (0, 0);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(p);
                continue;
            }
            use std::os::windows::fs::MetadataExt;
            let a = m.file_attributes();
            if a & (cf::ATTR_RECALL_ON_DATA_ACCESS | cf::ATTR_OFFLINE | cf::ATTR_PINNED) != 0 {
                continue;
            }
            if matches!(cf::placeholder_info(&p), Ok(Some(i)) if i.in_sync) && cf::dehydrate(&p).is_ok() {
                n += 1;
                bytes += m.len();
            }
        }
    }
    (n, bytes)
}

/// Cache key of a prefetched small file: the entry and which content it has, so a same-size
/// edit on Drime never gets the old bytes.
fn prefetch_key(e: &Entry) -> String {
    format!("{}#{}", e.hash(), e.content_tag().or(e.updated_at.as_deref()).unwrap_or(""))
}

fn conflict_name(p: &Path) -> PathBuf {
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
    for i in 1.. {
        let c = p.with_file_name(format!("{stem} (local conflict{}){ext}", if i == 1 { String::new() } else { format!(" {i}") }));
        if !c.exists() {
            return c;
        }
    }
    unreachable!()
}

// ------------------------------------------------------------------ cfapi callbacks


unsafe extern "system" fn cb_fetch_data(info: *const CF_CALLBACK_INFO, params: *const CF_CALLBACK_PARAMETERS) {
    let d = cf::read_info(info);
    let fd = (*params).Anonymous.FetchData;
    let (mut off, mut len) = (fd.RequiredFileOffset as u64, fd.RequiredLength as u64);
    // take the optional (read-ahead) range too when it extends the required one
    let (oo, ol) = (fd.OptionalFileOffset as u64, fd.OptionalLength as u64);
    if ol > 0 && oo <= off && oo + ol >= off + len && ol <= 64 * 1024 * 1024 {
        off = oo;
        len = ol;
    }
    match engine_for(&d.path) {
        Some(e) => e.on_fetch_data(d, off, len),
        None => cf::fail_transfer(&d.keys, off, len),
    }
}

unsafe extern "system" fn cb_cancel_fetch(_info: *const CF_CALLBACK_INFO, _params: *const CF_CALLBACK_PARAMETERS) {
    // in-flight downloads finish and their TRANSFER_DATA fails harmlessly
}

unsafe extern "system" fn cb_notify_delete(info: *const CF_CALLBACK_INFO, _params: *const CF_CALLBACK_PARAMETERS) {
    let d = cf::read_info(info);
    match engine_for(&d.path) {
        Some(e) => e.on_delete(d),
        None => {
            let _ = cf::ack_delete(&d.keys, false);
        }
    }
}

unsafe extern "system" fn cb_notify_rename(info: *const CF_CALLBACK_INFO, params: *const CF_CALLBACK_PARAMETERS) {
    let d = cf::read_info(info);
    let r = (*params).Anonymous.Rename;
    let vol: PathBuf = d.path.components().next().map(|c| PathBuf::from(c.as_os_str())).unwrap_or_default();
    let target = cf::full_path(&vol, r.TargetPath);
    let in_scope = r.Flags.0 & CF_CALLBACK_RENAME_FLAG_TARGET_IN_SCOPE.0 != 0;
    match engine_for(&d.path) {
        Some(e) => e.on_rename(d, target, in_scope),
        None => {
            let _ = cf::ack_rename(&d.keys, false);
        }
    }
}

unsafe extern "system" fn cb_notify_dehydrate(info: *const CF_CALLBACK_INFO, _params: *const CF_CALLBACK_PARAMETERS) {
    let d = cf::read_info(info);
    match engine_for(&d.path) {
        Some(e) => e.on_dehydrate(d),
        None => {
            let _ = cf::ack_dehydrate(&d.keys, &d.identity, true);
        }
    }
}

pub fn callbacks() -> Vec<(CF_CALLBACK_TYPE, cf::Callback)> {
    vec![
        (CF_CALLBACK_TYPE_FETCH_DATA, cb_fetch_data),
        (CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, cb_cancel_fetch),
        (CF_CALLBACK_TYPE_NOTIFY_DELETE, cb_notify_delete),
        (CF_CALLBACK_TYPE_NOTIFY_RENAME, cb_notify_rename),
        (CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE, cb_notify_dehydrate),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, rel: &str) -> Node {
        Node { entry: Entry { id, ..Default::default() }, name: rel.into(), rel: PathBuf::from(rel), size: 1, synced_mtime: None }
    }

    #[test]
    fn retries_get_rarer() {
        let m: Vec<u64> = (0..7).map(|n| retry_after(n).as_secs() / 60).collect();
        assert_eq!(m, [1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn big_deletes_are_held_until_allowed() {
        let t = Instant::now();
        let s = |n: u64| t + Duration::from_secs(n);
        let p = |x: &str| PathBuf::from(format!("C:\\D\\Vault\\{x}"));
        let id = |i: i64| Id { area: Area::Vault, id: i };
        // one big folder, by files or by size; it stays held
        let mut w = DeleteWatch::default();
        let h = w.add(&p("big"), id(1), 101, 5, 100, 1000, t).unwrap();
        assert_eq!((h.path, h.files, h.already, h.first), (p("big"), 101, 0, true));
        assert!(!w.add(&p("big\\one"), id(2), 1, 1, 100, 1000, s(500)).unwrap().first);
        assert!(!w.add(&p("big"), id(1), 101, 5, 100, 1000, s(1000)).unwrap().first);
        assert!(w.add(&p("huge"), id(3), 1, 1001, 100, 1000, s(1000)).is_some());
        // held ones don't count; small ones elsewhere go through
        assert!(w.add(&p("a"), id(4), 100, 10, 100, 1000, s(1000)).is_none());
        // allowed: that folder only, for ten minutes
        w.allow(&p("big"), s(1002));
        assert!(w.add(&p("big\\x"), id(5), 5000, 5, 100, 1000, s(1003)).is_none());
        assert!(w.add(&p("bigger"), id(6), 5000, 5, 100, 1000, s(1003)).is_some());
        assert!(w.add(&p("big"), id(1), 5000, 5, 100, 1000, s(1700)).is_some());
        // many single files: the folder they have in common is held, also after the minute
        let mut w = DeleteWatch::default();
        for i in 0..100 {
            assert!(w.add(&p(&format!("f\\{}\\{i}", i % 3)), id(i), 1, 1, 100, 0, s(i as u64 / 10)).is_none());
        }
        let h = w.add(&p("f\\9\\x"), id(500), 1, 1, 100, 0, s(11)).unwrap();
        assert_eq!((h.path, h.files, h.already), (p("f"), 101, 100));
        assert!(w.add(&p("f\\1\\y"), id(501), 1, 1, 100, 0, s(200)).is_some());
        assert!(w.add(&p("g"), id(502), 1, 1, 100, 0, s(200)).is_none(), "other folders are not affected");
        // undo hands back exactly what had gone, once
        let mut back: Vec<i64> = w.undo(&p("f")).iter().map(|i| i.id).collect();
        back.sort();
        assert_eq!(back, (0..100).collect::<Vec<_>>());
        assert!(w.undo(&p("f")).is_empty());
        // without a decision a hold ends after ten quiet minutes
        let mut w = DeleteWatch::default();
        assert!(w.add(&p("q"), id(1), 101, 1, 100, 0, t).is_some());
        assert!(w.add(&p("q\\1"), id(2), 1, 1, 100, 0, s(601)).is_none());
        // slowly deleted files are everyday use; 0 switches a limit off
        let mut w = DeleteWatch::default();
        for i in 0..300 {
            assert!(w.add(&p(&i.to_string()), id(i), 1, 1, 100, 1000, s(i as u64)).is_none());
        }
        assert!(DeleteWatch::default().add(&p("z"), id(1), 9_999_999, u64::MAX / 4, 0, 0, t).is_none());
    }

    #[test]
    fn mass_losses_are_held() {
        for (known, gone) in [(4, 4), (3, 3), (200, 50), (198_000, 5000), (100_000, 60_000)] {
            assert!(suspicious_loss(known, gone), "{gone} of {known}");
        }
        for (known, gone) in [(0, 0), (1, 1), (2, 2), (4, 3), (198_000, 3000), (40, 39), (1000, 100)] {
            assert!(!suspicious_loss(known, gone), "{gone} of {known}");
        }
    }

    #[test]
    fn uploads_before_the_first_refresh_do_not_replace_what_the_last_run_knew() {
        let id = |i| Id { area: Area::Drive, id: i };
        let last: HashMap<Id, String> = (1..=100).map(|i| (id(i), format!("drive\\f{i}"))).collect();
        let mut idx = Index::default();
        assert_eq!(known_ids(&idx, Some(&last)).len(), 100);
        idx.insert(id(500), node(500, "Drive\\new"));
        let known = known_ids(&idx, Some(&last));
        assert_eq!(known.len(), 101);
        assert!(suspicious_loss(known.len(), 100));
        assert_eq!(known_ids(&idx, None).len(), 1);
        // and what the last run knew at its place didn't just arrive
        let mut fresh = Index::default();
        fresh.insert(id(1), node(1, "Drive\\f1"));
        fresh.insert(id(2), node(2, "Drive\\moved"));
        fresh.insert(id(500), node(500, "Drive\\new"));
        assert_eq!(arrived_in(&idx, Some(&last), &fresh), HashSet::from([id(2)]));
        assert!(arrived_in(&Index::default(), None, &fresh).is_empty());
    }

    #[test]
    fn a_confirmed_loss_covers_only_what_was_reported() {
        let set = |r: std::ops::Range<i64>| r.map(|id| Id { area: Area::Drive, id }).collect::<HashSet<_>>();
        let t = Instant::now();
        let mut h = LossHold { since: SystemTime::now(), noted: t, shown: set(0..100), message: "m".into(), accepted: None };
        assert!(!h.covers(200, &set(0..100), t), "not confirmed");
        assert!(!h.outdated(200, &set(0..100), t), "reported once");
        h.accepted = Some(t);
        assert!(h.covers(200, &set(0..100), t));
        assert!(h.covers(200, &set(0..60), t), "some came back");
        assert!(h.covers(200, &set(0..103), t), "everyday deletes on top");
        assert!(!h.covers(200, &set(0..160), t), "much more is missing than was reported");
        assert!(h.outdated(200, &set(0..160), t));
        let late = t + Duration::from_secs(31 * 60);
        assert!(!h.covers(200, &set(0..100), late), "the confirmation has expired");
        assert!(h.outdated(200, &set(0..100), late), "so it is asked again");
    }

    #[test]
    fn missing_items_are_summed_up_by_folder() {
        let v = [r"Drive\a\1", r"Drive\a\2", r"Drive\a", r"Drive\b\x\y"].map(String::from);
        assert_eq!(top_folders(v.into_iter()), r" (Drive\a: 3, Drive\b: 1)");
        assert_eq!(top_folders([r"V\a", r"V\b", r"V\c", r"V\d"].map(String::from).into_iter()), r" (V\a: 1, V\b: 1, V\c: 1, …)");
        assert_eq!(top_folders(std::iter::empty()), "");
    }

    #[test]
    fn only_marked_files_with_content_count_as_missed() {
        assert!(missed_free_up(cf::ATTR_UNPINNED | 0x20));
        assert!(!missed_free_up(cf::ATTR_UNPINNED | cf::ATTR_RECALL_ON_DATA_ACCESS));
        assert!(!missed_free_up(cf::ATTR_PINNED));
        assert!(!missed_free_up(0x20));
    }

    #[test]
    fn changes_made_during_a_fetch_survive_it() {
        let id = |i| Id { area: Area::Vault, id: i };
        let (mut old, mut fresh) = (Index::default(), Index::default());
        // 1 known all along, 2 uploaded during the fetch, 3 deleted here during it, 4 deleted on Drime,
        // 5 uploaded before it (so really gone now)
        for (i, p) in [(1, "Vault\\a"), (2, "Vault\\new"), (4, "Vault\\gone"), (5, "Vault\\older")] {
            old.insert(id(i), node(i, p));
        }
        for (i, p) in [(1, "Vault\\a"), (3, "Vault\\deleted")] {
            fresh.insert(id(i), node(i, p));
        }
        carry_recent(&old, &mut fresh, &HashMap::from([(id(2), true), (id(3), true), (id(5), false)]));
        let mut ids: Vec<i64> = fresh.nodes.keys().map(|i| i.id).collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2]);
        assert!(fresh.by_path.contains_key(&key(Path::new("Vault\\new"))));
        assert!(!fresh.by_path.contains_key(&key(Path::new("Vault\\deleted"))));
    }

    #[test]
    fn a_new_version_uploaded_during_a_fetch_survives_it() {
        let id = |i| Id { area: Area::Drive, id: i };
        let file = |i, p: &str, size, tag: &str| {
            let mut n = node(i, p);
            n.size = size;
            n.entry.file_name = Some(tag.into());
            n
        };
        let (mut old, mut fresh) = (Index::default(), Index::default());
        // 1 replaced during the fetch, 2 replaced by the same size, 3 changed on Drime
        for (i, size, tag) in [(1, 5, "new"), (2, 7, "new"), (3, 7, "old")] {
            old.insert(id(i), file(i, &format!("Drive\\{i}"), size, tag));
        }
        for (i, size, tag) in [(1, 9, "old"), (2, 7, "old"), (3, 8, "new")] {
            fresh.insert(id(i), file(i, &format!("Drive\\{i}"), size, tag));
        }
        assert!(carry_recent(&old, &mut fresh, &HashMap::from([(id(1), true), (id(2), true), (id(3), false)])));
        let got = |i| (fresh.nodes[&id(i)].size, fresh.nodes[&id(i)].entry.content_tag().unwrap());
        assert_eq!([got(1), got(2), got(3)], [(5, "new"), (7, "new"), (8, "new")]);
        assert!(!carry_recent(&old, &mut fresh, &HashMap::from([(id(1), true)])));
    }

    #[test]
    fn identity_roundtrip() {
        let i = Id { area: Area::Vault, id: 123456789 };
        assert_eq!(Id::decode(&i.encode()), Some(i));
        assert_eq!(Id::decode(b"x:1"), None);
    }

    #[test]
    fn names_longer_than_windows_allows() {
        assert!(invalid_name(&"x".repeat(256)));
        assert!(!invalid_name(&"x".repeat(255)));
    }

    #[test]
    fn windows_names() {
        assert!(invalid_name("a:b"));
        assert!(invalid_name("CON"));
        assert!(invalid_name("com1.txt"));
        assert!(invalid_name("trailing."));
        assert!(!invalid_name("console.log"));
        assert!(!invalid_name("Ünïcødé ✓.pdf"));
    }

    #[test]
    fn index_paths() {
        let mk = |id, parent, name: &str, kind: &str| Entry { id, parent_id: parent, name: name.into(), kind: kind.into(), ..Default::default() };
        let mut idx = Index::default();
        let entries = vec![mk(1, None, "A", "folder"), mk(2, Some(1), "b.txt", "text"), mk(3, Some(1), "B.TXT", "text"), mk(4, Some(99), "orphan", "text")];
        // reuse add_area without an Engine: replicate its behaviour through a tiny shim
        let mut children: HashMap<Option<i64>, Vec<Entry>> = HashMap::new();
        for e in entries {
            children.entry(e.parent_id).or_default().push(e);
        }
        let mut q = vec![(None, PathBuf::from("Drive"))];
        while let Some((p, dir)) = q.pop() {
            let mut seen = HashSet::new();
            for e in children.remove(&p).unwrap_or_default() {
                if !seen.insert(e.name.to_lowercase()) {
                    continue;
                }
                let rel = dir.join(&e.name);
                if e.is_folder() {
                    q.push((Some(e.id), rel.clone()));
                }
                idx.insert(Id { area: Area::Drive, id: e.id }, Node { name: e.name.clone(), entry: e, rel, size: 0, synced_mtime: None });
            }
        }
        assert_eq!(idx.nodes.len(), 2);
        assert_eq!(idx.by_path.get("drive\\a\\b.txt"), Some(&Id { area: Area::Drive, id: 2 }));
        idx.move_node(Id { area: Area::Drive, id: 1 }, PathBuf::from("Drive\\Z"), "Z".into(), None);
        assert_eq!(idx.nodes[&Id { area: Area::Drive, id: 2 }].rel, PathBuf::from("Drive\\Z\\b.txt"));
    }
}
