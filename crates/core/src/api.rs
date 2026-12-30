//! Drime REST client: auth refresh, rate limiting, retries, and the endpoints drime-od needs.

use std::collections::HashSet;
use crate::auth::{self, Tokens};
use anyhow::{anyhow, bail, Context, Result};
use crate::upload::{Data, FileSource, Pieces};
use bytes::Bytes;
use reqwest::{header, Method, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::warn;

#[cfg(not(test))]
pub const API: &str = "https://app.drime.cloud/api/v1";
/// unit tests can never reach Drime (nothing listens there)
#[cfg(test)]
pub const API: &str = "http://127.0.0.1:9/api/v1";
pub const SMALL_UPLOAD_MAX: u64 = 5 * 1024 * 1024;
pub const PART_SIZE: u64 = 5 * 1024 * 1024;
/// S3 takes at most this many parts per file
const MAX_PARTS: u64 = 10_000;

/// Transfer tuning, adjustable at runtime (config / `drime-od bench`).
pub struct Tuning {
    pub part_size: std::sync::atomic::AtomicU64,
    pub upload_parallel: std::sync::atomic::AtomicUsize,
}
/// concurrent part uploads per file
pub const UPLOAD_PARALLEL: usize = 12;
const RETRIES: u32 = 6;
const VAULT_PAGE: usize = 2000;
/// Vault index pages read at the same time (one page takes ~1.5 s; ~100 pages one by one took
/// most of every refresh)
const VAULT_PAGES_AT_ONCE: usize = 6;
/// 2026-11-24: 40-47 small vault files/s from 32 to 96 registrations in flight (about 36 at most without
/// batches, with up to 10% 429s); from 64 Drime refuses single files with 503
const ENTRIES_IN_FLIGHT: usize = 32;
/// Drime API requests at the same time, whatever they are
const API_IN_FLIGHT: usize = 48;

#[derive(Debug, Clone, Deserialize, Default)]
#[allow(dead_code)]
pub struct Entry {
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub parent_id: Option<i64>,
    #[serde(default, deserialize_with = "de_u64")]
    pub file_size: u64,
    #[serde(default)]
    pub hash: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub deleted_at: Option<String>,
    #[serde(default)]
    pub wrapped_file_key: Option<String>,
    /// Drive: the stored object's key. A new one for every new content (also a same-size edit),
    /// unchanged by renames and moves (updated_at changes on those too)
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<i64>,
    /// device-backup entries (Drime "Backups"), not part of the drive tree
    #[serde(default, deserialize_with = "de_u64")]
    pub backup: u64,
    /// Drime's system "Backups" folder and the device folders in it (backup = 0, but read-only):
    /// managed by Drime, never part of the synced drive
    #[serde(default, deserialize_with = "de_u64")]
    pub backup_read_only: u64,
}

impl Entry {
    pub fn is_folder(&self) -> bool {
        self.kind == "folder"
    }

    /// Which content this entry has: changes with every new content, not with renames or moves
    /// (Drive: the stored object's key; Vault: the wrapped file key, new for every upload). A Vault
    /// entry from an upload response also has a stored object's key, which the Vault listing
    /// doesn't: the wrapped key decides for Vault entries.
    pub fn content_tag(&self) -> Option<&str> {
        match self.wrapped_file_key.as_deref().filter(|t| !t.is_empty()) {
            Some(k) => Some(k),
            None => self.file_name.as_deref().filter(|t| !t.is_empty()),
        }
    }

    /// Download hash; `sync/tree` omits it, but it is base64("<id>|") without padding.
    pub fn hash(&self) -> String {
        match &self.hash {
            Some(h) if !h.is_empty() => h.clone(),
            _ => base64::Engine::encode(&base64::engine::general_purpose::STANDARD_NO_PAD, format!("{}|", self.id)),
        }
    }
}

fn de_u64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(match v {
        Value::Number(n) => n.as_u64().unwrap_or(0),
        Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    })
}

#[derive(Debug, Clone, Deserialize)]
pub struct Vault {
    pub id: i64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub salt: Option<String>,
    #[serde(default)]
    pub check: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<i64>,
}

/// Simple sliding-window limiter: at most `per_min` requests in any 60 s window.
struct Limiter {
    /// requests per minute now: the configured rate, lowered after 429s and recovering when quiet
    per_min: usize,
    /// the configured rate
    base: usize,
    /// when per_min was last lowered or raised
    adjusted_at: Option<Instant>,
    sent: std::collections::VecDeque<Instant>,
    pause_until: Option<Instant>,
    /// spread requests evenly (one per 60 s / per_min) instead of letting them go in bursts
    paced: bool,
    next_slot: Option<Instant>,
}

impl Limiter {
    fn new(per_min: usize) -> Self {
        let per_min = per_min.max(1);
        Limiter { per_min, base: per_min, adjusted_at: None, sent: Default::default(), pause_until: None, paced: false, next_slot: None }
    }

    /// Drime refused a request for too many: a quarter slower, down to a quarter of the configured
    /// rate (the account's limit is shared with every other client, such as backups).
    fn slow_down(&mut self) {
        let floor = (self.base / 4).max(10).min(self.base);
        let lower = (self.per_min * 3 / 4).max(floor);
        if lower < self.per_min {
            self.per_min = lower;
            tracing::info!("API rate lowered to {lower} requests/min after Drime refused one for too many");
        }
        self.adjusted_at = Some(Instant::now());
    }

    /// A tenth of the configured rate back for every quiet minute.
    fn recover(&mut self, now: Instant) {
        if self.per_min < self.base && self.adjusted_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(60)) {
            self.per_min = (self.per_min + (self.base / 10).max(1)).min(self.base);
            self.adjusted_at = Some(now);
            if self.per_min == self.base {
                tracing::info!("API rate back to {} requests/min", self.base);
            }
        }
    }

    async fn acquire(this: &Mutex<Limiter>) {
        loop {
            let mut slot = None;
            let wait = {
                let mut l = this.lock().await;
                let now = Instant::now();
                if let Some(p) = l.pause_until {
                    if p > now {
                        Some(p - now)
                    } else {
                        l.pause_until = None;
                        None
                    }
                } else {
                    None
                }
                .or_else(|| {
                    l.recover(now);
                    while l.sent.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60)) {
                        l.sent.pop_front();
                    }
                    if l.sent.len() < l.per_min {
                        l.sent.push_back(now);
                        if l.paced {
                            let at = l.next_slot.map_or(now, |t| t.max(now));
                            l.next_slot = Some(at + Duration::from_secs(60) / l.per_min.max(1) as u32);
                            slot = Some(at);
                        }
                        None
                    } else {
                        Some(Duration::from_secs(60) - now.duration_since(*l.sent.front().unwrap()))
                    }
                })
            };
            match wait {
                None => {
                    if let Some(at) = slot {
                        tokio::time::sleep_until(at.into()).await;
                    }
                    return;
                }
                Some(d) => tokio::time::sleep(d.max(Duration::from_millis(20))).await,
            }
        }
    }
}

/// Drive entries that must never be deleted, moved, renamed or overwritten by this program (see
/// Config::protected). Shared by all clients of the process; filled by every sync/tree listing and
/// only grows until the settings change.
#[derive(Default)]
struct Guard {
    /// settings these ids belong to
    generation: u64,
    /// protected folders, everything in them and every folder above them
    related: HashSet<i64>,
    /// protected folders and everything in them
    inside: HashSet<i64>,
}

static GUARD: parking_lot::RwLock<Option<Guard>> = parking_lot::RwLock::new(None);

fn protected_ids(entries: &[Entry]) -> Guard {
    use crate::config::{protection, Relation};
    let by_id: std::collections::HashMap<i64, &Entry> = entries.iter().map(|e| (e.id, e)).collect();
    let mut g = Guard::default();
    for e in entries {
        let mut parts = vec![e.name.as_str()];
        let mut cur = e.parent_id;
        while let Some(p) = cur.and_then(|i| by_id.get(&i)) {
            parts.push(&p.name);
            cur = p.parent_id;
            if parts.len() > 128 {
                break;
            }
        }
        parts.reverse();
        match protection(&parts.join("/")) {
            Some(Relation::Inside) => {
                g.inside.insert(e.id);
                g.related.insert(e.id);
            }
            Some(Relation::Above) => {
                g.related.insert(e.id);
            }
            None => {}
        }
    }
    g
}

fn note_protected(entries: &[Entry]) {
    let generation = crate::config::protection_generation();
    let g = protected_ids(entries);
    let mut all = GUARD.write();
    if all.as_ref().is_none_or(|a| a.generation != generation) {
        *all = Some(Guard { generation, ..Guard::default() });
    }
    if let Some(all) = all.as_mut() {
        all.related.extend(g.related);
        all.inside.extend(g.inside);
    }
}

/// Ids were collected for the current settings.
fn guard_current() -> bool {
    GUARD.read().as_ref().is_some_and(|g| g.generation == crate::config::protection_generation())
}

/// The id is a protected folder or inside one (as of the last full listing, current settings).
fn is_inside_protected(id: i64) -> bool {
    GUARD.read().as_ref().is_some_and(|g| g.generation == crate::config::protection_generation() && g.inside.contains(&id))
}

/// A change event from Drime's feed that only concerns protected folders (a backup datastore
/// writing its chunks): its folder is inside one, and so is the folder it moved to, if it moved.
fn only_protected(parent: Option<i64>, new_parent: Option<i64>) -> bool {
    parent.is_some_and(is_inside_protected) && new_parent.is_none_or(is_inside_protected)
}

fn refuse_protected(what: &str, ids: &[i64], g: Option<&Guard>) -> Result<()> {
    match g {
        Some(g) if ids.iter().any(|i| g.related.contains(i)) => {
            bail!("{what} refused: it would affect the protected folder {}", crate::config::protected_paths().unwrap_or_default().join(", "))
        }
        _ => Ok(()),
    }
}

/// Requests that take many small files at once (batch sizes and windows of Drime's web app).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum BatchKind {
    Presign,
    Entries,
}

impl BatchKind {
    fn max(self) -> usize {
        match self { BatchKind::Presign => 32, BatchKind::Entries => 25 }
    }
    fn window(self) -> Duration {
        match self { BatchKind::Presign => Duration::from_millis(12), BatchKind::Entries => Duration::from_millis(40) }
    }
}

struct BatchItem {
    body: Value,
    tx: tokio::sync::oneshot::Sender<std::result::Result<Value, String>>,
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    /// same pool settings, but does not follow redirects (to capture storage URLs)
    noredir: reqwest::Client,
    /// Drime locks its download endpoint for minutes after too many downloads; until when
    download_block: Arc<parking_lot::Mutex<Option<Instant>>>,
    tokens: Arc<Mutex<Tokens>>,
    limiter: Arc<Mutex<Limiter>>,
    pub tuning: Arc<Tuning>,
    /// small uploads waiting to share one presign / registration request
    batches: Arc<parking_lot::Mutex<std::collections::HashMap<(BatchKind, String), Vec<BatchItem>>>>,
    /// registration batches in flight: files finishing meanwhile fill up the next batch
    pub entries_slots: Arc<tokio::sync::Semaphore>,
    api_slots: Arc<tokio::sync::Semaphore>,
    /// Drime workspace this client works in (0 = the personal drive)
    pub workspace: i64,
}

impl Client {
    /// The same account, working in a team workspace.
    pub fn in_workspace(mut self, workspace: i64) -> Self {
        self.workspace = workspace;
        self
    }

    pub fn new(tokens: Tokens, per_min: usize) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("drime-od/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .pool_max_idle_per_host(256)
            .build()?;
        let noredir = reqwest::Client::builder()
            .user_agent(concat!("drime-od/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Client {
            http,
            noredir,
            download_block: Arc::new(parking_lot::Mutex::new(None)),
            tokens: Arc::new(Mutex::new(tokens)),
            limiter: Arc::new(Mutex::new(Limiter::new(per_min))),
            tuning: Arc::new(Tuning {
                part_size: std::sync::atomic::AtomicU64::new(PART_SIZE),
                upload_parallel: std::sync::atomic::AtomicUsize::new(UPLOAD_PARALLEL),
            }),
            batches: Default::default(),
            entries_slots: Arc::new(tokio::sync::Semaphore::new(ENTRIES_IN_FLIGHT)),
            api_slots: Arc::new(tokio::sync::Semaphore::new(API_IN_FLIGHT)),
            workspace: 0,
        })
    }

    /// Spread this client's requests evenly over time instead of sending them in bursts.
    pub async fn set_paced(&self, paced: bool) {
        self.limiter.lock().await.paced = paced;
    }

    /// The access token; `rejected`: Drime just refused this one, refresh it unless another
    /// request already did.
    async fn bearer(&self, rejected: Option<&str>) -> Result<String> {
        let mut t = self.tokens.lock().await;
        if rejected.is_some_and(|r| r == t.access_token) || t.expires_soon() {
            *t = auth::refreshed(&self.http, &t).await?;
        }
        Ok(t.access_token.clone())
    }

    /// Send an API request with auth, rate limiting and retries.
    /// `build` is called for each attempt (bodies are not reusable).
    pub async fn send<F>(&self, what: &str, idempotent: bool, build: F) -> Result<Response>
    where
        F: Fn(&reqwest::Client) -> RequestBuilder,
    {
        let mut attempt = 0;
        let mut refreshed = false;
        loop {
            attempt += 1;
            let t_queue = Instant::now();
            Limiter::acquire(&self.limiter).await;
            let token = self.bearer(None).await?;
            let slot = self.api_slots.acquire().await?;
            let t_send = Instant::now();
            let res = build(&self.http)
                .bearer_auth(&token)
                .header(header::ACCEPT, "application/json")
                .header("X-Drime-Sync-Client", "1")
                .send()
                .await;
            if trace_http() {
                let h = |r: &Response, n: &str| r.headers().get(n).and_then(|v| v.to_str().ok()).unwrap_or("-").to_string();
                match &res {
                    Ok(r) => tracing::info!(target: "http", "{what} {} wait={}ms req={}ms limit={} remaining={} reset={} retry-after={}",
                        r.status().as_u16(), (t_send - t_queue).as_millis(), t_send.elapsed().as_millis(),
                        h(r, "x-ratelimit-limit"), h(r, "x-ratelimit-remaining"), h(r, "x-ratelimit-reset"), h(r, "retry-after")),
                    Err(e) => tracing::info!(target: "http", "{what} ERR wait={}ms req={}ms {e}", (t_send - t_queue).as_millis(), t_send.elapsed().as_millis()),
                }
            }
            drop(slot);
            let res = match res {
                Ok(r) => r,
                Err(e) => {
                    if idempotent && attempt <= RETRIES {
                        warn!("{what}: {e}, retrying");
                        backoff(attempt, None).await;
                        continue;
                    }
                    return Err(e).context(what.to_string());
                }
            };
            let st = res.status();
            let remaining = res.headers().get("x-ratelimit-remaining").and_then(|v| v.to_str().ok()?.parse::<u32>().ok());
            if remaining.is_some_and(|rem| rem < 200) {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            if st == StatusCode::UNAUTHORIZED && !refreshed {
                refreshed = true;
                self.bearer(Some(&token)).await?;
                continue;
            }
            // 503 = Drime refused it ("Too many files are being saved ... at once. Try again in a
            // moment."): nothing was done, so a retry is safe even for requests that create things
            let busy = st == StatusCode::SERVICE_UNAVAILABLE;
            if st == StatusCode::TOO_MANY_REQUESTS || busy || (st.is_server_error() && idempotent) {
                if attempt <= RETRIES {
                    let ra = res.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
                    // Everyone slows down, not only this request — but only when Drime means the whole
                    // account: a Retry-After, the quota nearly used up, or a 503. Drime's sporadic 429s
                    // (~0.4% under load, 2026-11-22) carry neither Retry-After nor x-ratelimit headers
                    // and only delay this request: with a 10 s pause of all workers on each of them,
                    // half of all seconds passed (nearly) without requests.
                    let quota_low = remaining.is_some_and(|r| r < 500);
                    if busy || (st == StatusCode::TOO_MANY_REQUESTS && (ra.is_some() || quota_low)) {
                        let pause = Duration::from_secs(ra.unwrap_or(if busy { 5 } else { 10 }));
                        self.limiter.lock().await.pause_until = Some(Instant::now() + pause);
                    }
                    // and every 429 makes this client a little slower for a while (2026-12-05: a
                    // backup job and a full listing together drew dozens of them in a few minutes)
                    if st == StatusCode::TOO_MANY_REQUESTS {
                        self.limiter.lock().await.slow_down();
                    }
                    warn!("{what}: HTTP {st}, retrying");
                    backoff(attempt, ra).await;
                    continue;
                }
            }
            if !st.is_success() {
                let body = res.text().await.unwrap_or_default();
                bail!("{what}: HTTP {st}: {}", body.chars().take(300).collect::<String>());
            }
            return Ok(res);
        }
    }

    async fn json(&self, what: &str, idempotent: bool, m: Method, path: &str, query: &[(&str, String)], body: Option<Value>) -> Result<Value> {
        let url = format!("{API}/{path}");
        let res = self
            .send(what, idempotent, |h| {
                let mut rb = h.request(m.clone(), &url).query(query).timeout(Duration::from_secs(150));
                if let Some(b) = &body {
                    rb = rb.json(b);
                }
                rb
            })
            .await?;
        let txt = res.text().await?;
        if txt.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&txt).with_context(|| format!("{what}: invalid JSON"))
    }

    /// Raw POST for debugging (`drime-od probe-post`).
    pub async fn post_raw(&self, path: &str, body: Value) -> Result<Value> {
        self.json("probe post", false, Method::POST, path, &[], Some(body)).await
    }

    /// Raw GET for debugging (`drime-od probe`).
    pub async fn get_raw(&self, path: &str, query: &[(String, String)]) -> Result<Value> {
        let q: Vec<(&str, String)> = query.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        self.json("probe", true, Method::GET, path, &q, None).await
    }

    // ------------------------------------------------------------------ account

    pub async fn me(&self) -> Result<Value> {
        self.json("users/me", true, Method::GET, "users/me", &[], None).await
    }

    // ------------------------------------------------------------------ device backups
    // Drime's "Backups" (web: Backups > <device> > <folder>): a registered device owns backup
    // roots; files are uploaded into a root with backup fields, read-only on the web.

    pub async fn devices(&self) -> Result<Vec<Value>> {
        let v = self.json("devices", true, Method::GET, "devices", &[], None).await?;
        Ok(v["devices"].as_array().cloned().unwrap_or_default())
    }

    /// Register this PC as a backup device; returns the device id.
    pub async fn register_device(&self, uuid: &str, name: &str, version: &str) -> Result<i64> {
        let body = json!({
            "deviceUuid": uuid, "name": name, "platform": "win32", "appVersion": version,
            "capabilities": { "realTimeBackup": true, "remoteCommands": false, "exclusions": true,
                              "localOpen": { "supported": false, "associations": [] } },
        });
        let v = self.json("register device", false, Method::POST, "devices/register", &[], Some(body)).await?;
        let d = v.get("device").unwrap_or(&v);
        d["id"].as_i64().ok_or_else(|| anyhow!("device registration returned no id: {v}"))
    }

    /// Create a backup of a local folder on a device; returns (backup id, root folder id).
    pub async fn create_device_backup(&self, device: i64, path_hash: &str, label: &str, name: &str, exclusions: &[String]) -> Result<(i64, i64)> {
        let body = json!({ "localPathHash": path_hash, "localPathLabel": label, "name": name, "exclusions": exclusions });
        let v = self.json("create backup", false, Method::POST, &format!("devices/{device}/backups"), &[], Some(body)).await?;
        let b = v.get("backup").unwrap_or(&v);
        let id = b["id"].as_i64().ok_or_else(|| anyhow!("backup creation returned no id: {v}"))?;
        let root = b["remote_root_id"].as_i64().or_else(|| b["remoteRoot"]["id"].as_i64()).or_else(|| b["remote_root"]["id"].as_i64())
            .ok_or_else(|| anyhow!("backup created but no root folder id: {v}"))?;
        Ok((id, root))
    }

    /// Report a backup's state/statistics (shown on the web).
    pub async fn update_device_backup(&self, backup: i64, patch: Value) -> Result<()> {
        self.json("update backup", false, Method::PATCH, &format!("device-backups/{backup}"), &[], Some(patch)).await?;
        Ok(())
    }

    /// Team workspaces of the account: (id, name).
    pub async fn workspaces(&self) -> Result<Vec<(i64, String)>> {
        let v = self.json("workspaces", true, Method::GET, "me/workspaces", &[], None).await?;
        Ok(v["workspaces"].as_array().cloned().unwrap_or_default().iter()
            .filter_map(|w| Some((w["id"].as_i64()?, w["name"].as_str().unwrap_or("Workspace").to_string())))
            .filter(|(id, _)| *id != 0)
            .collect())
    }

    /// Drime's search over the whole Drive (names), newest first.
    pub async fn search(&self, query: &str, limit: u32) -> Result<Vec<Entry>> {
        let v = self.json("search", true, Method::GET, "drive/file-entries",
            &[("workspaceId", self.workspace.to_string()), ("backup", "0".into()), ("query", query.to_string()), ("perPage", limit.to_string()), ("page", "1".into())], None).await?;
        let items: Vec<Entry> = serde_json::from_value(v.get("data").cloned().unwrap_or(json!([]))).context("search results")?;
        Ok(items.into_iter().filter(|e| e.deleted_at.is_none()).collect())
    }

    /// The share link of a Drive entry ("https://dri.me/<hash>"); created if it has none.
    pub async fn shareable_link(&self, id: i64) -> Result<String> {
        let path = format!("file-entries/{id}/shareable-link");
        let link = match self.json("share link", true, Method::GET, &path, &[], None).await {
            Ok(v) if v["link"].is_object() => v["link"].clone(),
            _ => self.json("create share link", false, Method::POST, &path, &[], Some(json!({}))).await?["link"].clone(),
        };
        let hash = link["hash"].as_str().ok_or_else(|| anyhow!("Drime returned no link"))?;
        Ok(format!("https://dri.me/{hash}"))
    }

    pub async fn delete_shareable_link(&self, id: i64) -> Result<()> {
        self.json("delete share link", false, Method::DELETE, &format!("file-entries/{id}/shareable-link"), &[], None).await?;
        Ok(())
    }

    /// One page of a device backup's files (cursor paging).
    pub async fn device_backup_inventory(&self, backup: i64, cursor: i64) -> Result<Value> {
        self.json("backup inventory", true, Method::GET, &format!("device-backups/{backup}/inventory"), &[("cursor", cursor.to_string()), ("limit", "5000".into())], None).await
    }

    pub async fn device_heartbeat(&self, device: i64, version: &str) -> Result<()> {
        self.json("heartbeat", false, Method::POST, &format!("devices/{device}/heartbeat"), &[], Some(json!({ "appVersion": version, "status": "online" }))).await?;
        Ok(())
    }

    /// Create a folder inside a backup (Drime doesn't build folders from backupRelativePath).
    pub async fn create_backup_folder(&self, name: &str, parent: i64, device: i64, backup: i64, rel: &str) -> Result<i64> {
        let url = format!("{API}/folders");
        let body = json!({ "name": name, "parentId": parent, "workspaceId": 0, "deviceBackupId": backup, "sourceDeviceId": device,
                           "backupRelativePath": rel, "backup": 1, "backupReadOnly": 1 });
        let res = self
            .send("backup folder", false, |h| {
                h.post(&url).query(&[("workspaceId", "0")]).header("X-Drime-Sync-Client", "1").header("X-Drime-Backup-Agent", "1").json(&body).timeout(Duration::from_secs(60))
            })
            .await?;
        let v: Value = res.json().await?;
        let f = v.get("folder").unwrap_or(&v);
        f["id"].as_i64().ok_or_else(|| anyhow!("backup folder: no id in {v}"))
    }

    /// Upload one file into a backup root; `rel` is its path inside the backed-up folder
    /// ('/'-separated, including the file name): Drime creates the folders.
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_backup(&self, root: i64, device: i64, backup: i64, rel: &str, data: impl Into<Data>, mtime_ms: i64) -> Result<Entry> {
        let data = data.into();
        // `root` is the folder the file goes into (the backup root or a folder inside it)
        let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        if data.len() <= SMALL_UPLOAD_MAX {
            let data = data.bytes().await?;
            let url = format!("{API}/uploads");
            crate::netpolicy::up(data.len()).await;
            let res = self
                .send("backup upload", false, |h| {
                    let part = reqwest::multipart::Part::stream(data.clone()).file_name(name.clone()).mime_str("application/octet-stream").unwrap();
                    let form = reqwest::multipart::Form::new()
                        .text("disk", "uploads")
                        .text("workspaceId", "0")
                        .text("parentId", root.to_string())
                        .text("deviceBackupId", backup.to_string())
                        .text("sourceDeviceId", device.to_string())
                        .text("backupRelativePath", rel.to_string())
                        .text("backup", "1")
                        .text("backupReadOnly", "1")
                        .text("lastModified", mtime_ms.to_string())
                        .part("file", part);
                    h.post(&url).header("X-Drime-Sync-Client", "1").header("X-Drime-Backup-Agent", "1").multipart(form).timeout(Duration::from_secs(600))
                })
                .await?;
            let v: Value = res.json().await?;
            return serde_json::from_value(v.get("fileEntry").cloned().unwrap_or(v)).context("backup upload response");
        }
        let ext = std::path::Path::new(&name).extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
        let meta = json!({ "workspaceId": 0, "parentId": root, "relativePath": "", "deviceBackupId": backup, "sourceDeviceId": device,
                           "backupRelativePath": rel, "backup": 1, "backupReadOnly": 1, "lastModified": mtime_ms });
        self.multipart(meta, &name, &ext, "application/octet-stream", data.pieces()?, None).await
    }

    /// Account storage (bytes used, bytes in the plan) from users/me — covers everything on the
    /// account, including folders this client doesn't sync (backups).
    pub async fn account_usage(&self) -> Result<(u64, u64)> {
        let v = self.json("users/me", true, Method::GET, "users/me", &[("with", "subscriptions.product".into())], None).await?;
        let u = v.get("user").unwrap_or(&v);
        let num = |x: &Value| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok()));
        let used = num(&u["space_used"]).unwrap_or(0);
        let plan = u["subscriptions"].as_array().into_iter().flatten().filter_map(|s| num(&s["product"]["available_space"])).max();
        let total = num(&u["available_space"]).or_else(|| num(&u["space_available"])).or(plan).unwrap_or(0)
            + num(&u["referral_bonus_bytes"]).unwrap_or(0);
        Ok((used, total))
    }

    // ------------------------------------------------------------------ drive tree

    /// Full drive tree via the paged sync endpoint. Returns (entries, sn).
    pub async fn sync_tree(&self, workspace: i64) -> Result<(Vec<Entry>, i64)> {
        let mut out = Vec::new();
        let mut cursor: i64 = 0;
        let mut sn = 0;
        loop {
            let v = self
                .json("sync/tree", true, Method::GET, "sync/tree",
                    &[("workspaceId", workspace.to_string()), ("limit", "5000".into()), ("cursor", cursor.to_string())], None)
                .await?;
            let entries: Vec<Entry> = serde_json::from_value(v.get("entries").cloned().unwrap_or(json!([])))
                .context("sync/tree entries")?;
            if sn == 0 {
                sn = v.get("sn").and_then(Value::as_i64).unwrap_or(0);
            }
            let more = v.get("has_more").and_then(Value::as_bool).unwrap_or(false);
            let next = v.get("next_cursor").and_then(Value::as_i64).unwrap_or(cursor);
            out.extend(entries);
            if !more {
                break;
            }
            // a page can be empty although more follow (2026-11-24: everything in its range was
            // filtered out by Drime); only a cursor that doesn't move on is an error
            if next <= cursor {
                bail!("sync/tree paging stalled at cursor {cursor}");
            }
            cursor = next;
        }
        if workspace == 0 {
            note_protected(&out);
        }
        Ok((out.into_iter().filter(|e| e.deleted_at.is_none() && e.backup == 0 && e.backup_read_only == 0).collect(), sn))
    }

    /// Did anything change on the Drive after `sn` (a sync/tree listing's sn)? Reads Drime's change
    /// feed, oldest first, 500 events a page. Events that only concern protected folders don't count.
    /// Returns whether something changed and the sn to ask from next time. Reading more than
    /// `max_pages` pages counts as a change (the caller then lists everything anyway).
    pub async fn drive_changed_since(&self, workspace: i64, mut sn: i64, max_pages: usize) -> Result<(bool, i64)> {
        for _ in 0..max_pages {
            let v = self
                .json("sync/changes", true, Method::GET, "sync/changes", &[("workspaceId", workspace.to_string()), ("sn", sn.to_string())], None)
                .await?;
            let id = |e: &Value, k: &str| e.get(k).and_then(Value::as_i64);
            let relevant = v
                .get("events")
                .and_then(Value::as_array)
                .is_some_and(|ev| ev.iter().any(|e| !(workspace == 0 && only_protected(id(e, "parent_id"), id(e, "new_parent_id")))));
            let next = v.get("sn").and_then(Value::as_i64).unwrap_or(sn).max(sn);
            if relevant {
                return Ok((true, next));
            }
            if !v.get("has_more").and_then(Value::as_bool).unwrap_or(false) || next == sn {
                return Ok((false, next));
            }
            sn = next;
        }
        Ok((true, sn))
    }

    /// Vault changes since `since` (an ISO-8601 UTC time): the entries changed since then (as in the
    /// index), the ids deleted or moved to the trash (Drime keeps those 30 days), and Drime's own
    /// time to ask from next time. Fails if Drime can't answer incrementally.
    pub async fn vault_changes(&self, vault_id: i64, since: &str) -> Result<(Vec<Entry>, Vec<i64>, String)> {
        let (mut entries, mut gone, mut cursor) = (vec![], vec![], String::new());
        for page in 1..=50 {
            let v = self
                .json("vault changes", true, Method::GET, "vault/file-entries",
                    &[("vaultId", vault_id.to_string()), ("all", "1".into()), ("fields", "index".into()), ("since", since.to_string()),
                      ("page", page.to_string()), ("perPage", VAULT_PAGE.to_string())], None)
                .await?;
            let sync = v.get("sync").cloned().unwrap_or(Value::Null);
            if sync.get("mode").and_then(Value::as_str) != Some("incremental") {
                bail!("vault changes: Drime answered with a full listing");
            }
            if page == 1 {
                cursor = sync.get("cursor").and_then(Value::as_str).unwrap_or(since).to_string();
                for k in ["deleted_ids", "trashed_ids"] {
                    gone.extend(v.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64));
                }
            }
            let p = v.get("pagination").unwrap_or(&v);
            let data: Vec<Entry> = serde_json::from_value(p.get("data").cloned().unwrap_or(json!([]))).context("vault changes")?;
            let last = p.get("last_page").and_then(Value::as_i64).unwrap_or(page);
            let n = data.len();
            entries.extend(data);
            if page >= last || n == 0 {
                return Ok((entries, gone, cursor));
            }
        }
        bail!("vault changes: more than 50 pages")
    }

    /// All direct children (files and folders) of a drive folder (None = root), paged.
    pub async fn list_children(&self, parent: Option<i64>) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let mut q = vec![("workspaceId", self.workspace.to_string()), ("perPage", "500".into()), ("page", page.to_string())];
            if let Some(p) = parent {
                q.push(("folderId", p.to_string()));
            }
            let v = self.json("list children", true, Method::GET, "drive/file-entries", &q, None).await?;
            let items: Vec<Entry> = serde_json::from_value(v.get("data").cloned().unwrap_or(json!([]))).context("children")?;
            out.extend(items.into_iter().filter(|e| e.parent_id == parent && e.deleted_at.is_none()));
            let cur = v.get("current_page").and_then(Value::as_i64).unwrap_or(page);
            let last = v.get("last_page").and_then(Value::as_i64).unwrap_or(cur);
            if cur >= last {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    /// Resolve a '/'-separated drive path to an entry (None for the root).
    pub async fn resolve(&self, path: &str) -> Result<Option<Entry>> {
        let mut cur: Option<Entry> = None;
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            let kids = self.list_children(cur.as_ref().map(|e| e.id)).await?;
            cur = Some(kids.into_iter().find(|e| e.name == seg).ok_or_else(|| anyhow!("{path}: '{seg}' not found on Drime"))?);
        }
        Ok(cur)
    }

    /// Direct child folders of a drive folder (None = drive root), for the folder picker.
    pub async fn list_folders(&self, parent: Option<i64>) -> Result<Vec<Entry>> {
        let mut out = vec![];
        for page in 1..=200 {
            let mut q = vec![("workspaceId", self.workspace.to_string()), ("type", "folder".into()), ("perPage", "500".into()), ("page", page.to_string())];
            if let Some(p) = parent {
                q.push(("folderId", p.to_string()));
            }
            let v = self.json("list folders", true, Method::GET, "drive/file-entries", &q, None).await?;
            let items: Vec<Entry> = serde_json::from_value(v.get("data").cloned().unwrap_or(json!([]))).context("folder list")?;
            let last = v.get("last_page").and_then(Value::as_i64).unwrap_or(page as i64);
            let n = items.len();
            out.extend(items.into_iter().filter(|e| e.is_folder() && e.parent_id == parent && e.deleted_at.is_none()));
            if n < 500 || page as i64 >= last {
                break;
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ vault

    pub async fn vaults(&self) -> Result<Vec<Vault>> {
        let v = self.json("vault/list", true, Method::GET, "vault/list", &[], None).await?;
        serde_json::from_value(v.get("vaults").cloned().unwrap_or(json!([]))).context("vault list")
    }

    /// Paged vault index (the single `all=1` call the official app makes times out).
    pub async fn vault_index(&self, vault_id: i64) -> Result<Vec<Entry>> {
        let all = read_shifting_pages(|page| self.vault_page(vault_id, page)).await?;
        Ok(all.into_iter().filter(|e| e.deleted_at.is_none()).collect())
    }

    /// One page of the vault index (ordered by id, paged by position) and the number of pages.
    async fn vault_page(&self, vault_id: i64, page: i64) -> Result<(Vec<Entry>, i64)> {
        let v = self
            .json("vault index page", true, Method::GET, "vault/file-entries",
                &[("vaultId", vault_id.to_string()), ("all", "1".into()), ("fields", "index".into()),
                  ("page", page.to_string()), ("perPage", VAULT_PAGE.to_string())], None)
            .await?;
        let p = v.get("pagination").unwrap_or(&v);
        let entries: Vec<Entry> = serde_json::from_value(p.get("data").cloned().unwrap_or(json!([]))).context("vault index entries")?;
        // without a page count, a full page means there may be another one
        let last = p.get("last_page").and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("vault index page: no last_page"))?;
        Ok((entries, last))
    }

    /// Which of these ids, missing from a vault index just read, does Drime still list? Reads the
    /// pages around their positions again. `present`: the ids of that index, sorted.
    pub async fn vault_still_there(&self, vault_id: i64, missing: &HashSet<i64>, present: &[i64]) -> Result<Vec<Entry>> {
        let mut found = std::collections::BTreeMap::new();
        for page in pages_around(missing, present).into_iter().rev() {
            let (entries, _) = self.vault_page(vault_id, page).await?;
            for e in entries {
                if missing.contains(&e.id) && e.deleted_at.is_none() {
                    found.insert(e.id, e);
                }
            }
        }
        Ok(found.into_values().collect())
    }

    // ------------------------------------------------------------------ content

    /// Download a byte range (inclusive) or the whole object. Follows Drime's storage redirect.
    pub async fn download(&self, hash: &str, range: Option<(u64, u64)>, encrypted: bool) -> Result<Bytes> {
        let url = format!("{API}/file-entries/download/{hash}");
        let res = self
            .send("download", true, |h| {
                let mut rb = h.get(&url).timeout(Duration::from_secs(300));
                if encrypted {
                    rb = rb.query(&[("encrypted", "true")]);
                }
                if let Some((a, b)) = range {
                    rb = rb.header(header::RANGE, format!("bytes={a}-{b}"));
                }
                rb
            })
            .await?;
        let partial = res.status() == StatusCode::PARTIAL_CONTENT;
        let body = res.bytes().await.context("download body")?;
        crate::netpolicy::down(body.len()).await;
        match (range, partial) {
            (Some((a, b)), false) => {
                // storage ignored Range: cut it ourselves
                let end = (b as usize + 1).min(body.len());
                Ok(body.slice((a as usize).min(end)..end))
            }
            _ => Ok(body),
        }
    }

    /// Resolve Drime's download endpoint to the storage URL it redirects to (one API call per file,
    /// instead of one slow redirect per range). `None`: Drime served the bytes itself, use `download`.
    pub async fn storage_url(&self, hash: &str, encrypted: bool) -> Result<Option<String>> {
        if let Some(until) = *self.download_block.lock() {
            if until > Instant::now() {
                bail!("Drime is limiting downloads right now; try again in {} min", (until - Instant::now()).as_secs() / 60 + 1);
            }
        }
        let url = format!("{API}/file-entries/download/{hash}");
        let mut rejected: Option<String> = None;
        for attempt in 1..=RETRIES * 2 {
            Limiter::acquire(&self.limiter).await;
            let token = self.bearer(rejected.take().as_deref()).await?;
            let mut rb = self.noredir.get(&url).bearer_auth(&token).header(header::RANGE, "bytes=0-0").timeout(Duration::from_secs(60));
            if encrypted {
                rb = rb.query(&[("encrypted", "true")]);
            }
            match rb.send().await {
                Ok(r) if r.status().is_redirection() => {
                    let loc = r.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("redirect without Location"))?;
                    let loc = if loc.starts_with("http") { loc.to_string() } else { format!("https://app.drime.cloud{loc}") };
                    tracing::debug!("storage url for {hash}: {}", loc.split('?').next().unwrap_or(""));
                    return Ok(Some(loc));
                }
                Ok(r) if r.status().is_success() => return Ok(None),
                Ok(r) if r.status() == StatusCode::UNAUTHORIZED => {
                    rejected = Some(token.clone());
                    continue;
                }
                Ok(r) if r.status() == StatusCode::TOO_MANY_REQUESTS || r.status().is_server_error() => {
                    let h = r.headers();
                    let hv = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("-").to_string();
                    let ra = h.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
                    warn!("storage url: HTTP {} (limit {}, remaining {}, retry-after {}), retrying", r.status(), hv("x-ratelimit-limit"), hv("x-ratelimit-remaining"), hv("retry-after"));
                    if r.status() == StatusCode::TOO_MANY_REQUESTS && ra.unwrap_or(0) > 30 {
                        // a lockout, not a burst limit: stop asking until it is over
                        *self.download_block.lock() = Some(Instant::now() + Duration::from_secs(ra.unwrap_or(60)));
                        bail!("Drime is limiting downloads right now; try again in {} min", ra.unwrap_or(60) / 60 + 1);
                    }
                    if r.status() == StatusCode::TOO_MANY_REQUESTS {
                        let pause = Duration::from_secs(ra.unwrap_or(5).min(60));
                        self.limiter.lock().await.pause_until = Some(Instant::now() + pause);
                        tokio::time::sleep(pause).await;
                        continue;
                    }
                }
                Ok(r) => bail!("storage url: HTTP {}", r.status()),
                Err(e) => warn!("storage url: {e}, retrying"),
            }
            backoff(attempt, None).await;
        }
        bail!("storage url: giving up")
    }

    /// Is the file's object really in Drime's storage, and how big is it? One download-link request
    /// (no retries on 429: the caller decides about waiting) and one byte from storage.
    pub async fn stored_object(&self, hash: &str, encrypted: bool) -> Result<StoredObject> {
        let url = format!("{API}/file-entries/download/{hash}");
        let mut tries = 0;
        let link = loop {
            tries += 1;
            Limiter::acquire(&self.limiter).await;
            let token = self.bearer(None).await?;
            let mut rb = self.noredir.get(&url).bearer_auth(&token).header(header::RANGE, "bytes=0-0").timeout(Duration::from_secs(60));
            if encrypted {
                rb = rb.query(&[("encrypted", "true")]);
            }
            match rb.send().await {
                Ok(r) if r.status().is_redirection() => {
                    let loc = r.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("redirect without Location"))?;
                    break if loc.starts_with("http") { loc.to_string() } else { format!("https://app.drime.cloud{loc}") };
                }
                Ok(r) if r.status().is_success() => return stored_size(&r), // served directly
                Ok(r) if r.status() == StatusCode::NOT_FOUND => return Ok(StoredObject::Missing("download link: HTTP 404".into())),
                Ok(r) if r.status() == StatusCode::TOO_MANY_REQUESTS => {
                    let ra = r.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
                    // without Retry-After it is the short burst limiter in front of Drime
                    return Err(anyhow::Error::new(DownloadLimit(Duration::from_secs(ra.unwrap_or(10)))));
                }
                Ok(r) if r.status() == StatusCode::UNAUTHORIZED && tries < 3 => {
                    self.bearer(Some(&token)).await?;
                }
                Ok(r) if r.status().is_server_error() && tries < 4 => backoff(tries, None).await,
                Ok(r) => bail!("download link: HTTP {}", r.status()),
                Err(_) if tries < 4 => backoff(tries, None).await,
                Err(e) => return Err(e).context("download link"),
            }
        };
        let mut tries = 0;
        loop {
            tries += 1;
            match self.http.get(&link).header(header::RANGE, "bytes=0-0").timeout(Duration::from_secs(60)).send().await {
                Ok(r) if r.status() == StatusCode::NOT_FOUND => return Ok(StoredObject::Missing("storage: HTTP 404".into())),
                Ok(r) if r.status().is_success() || r.status() == StatusCode::RANGE_NOT_SATISFIABLE => return stored_size(&r),
                Ok(_) | Err(_) if tries < 4 => backoff(tries, None).await,
                Ok(r) => bail!("storage: HTTP {}", r.status()),
                Err(e) => return Err(e).context("storage"),
            }
        }
    }

    /// Range GET straight from storage (no Drime API call, no rate limit). Err contains "403"/"expired"
    /// when the signed URL ran out, so the caller can resolve a new one.
    pub async fn get_storage_range(&self, url: &str, a: u64, b: u64) -> Result<Bytes> {
        let mut tries = 0;
        loop {
            tries += 1;
            let r = self.http.get(url).header(header::RANGE, format!("bytes={a}-{b}")).timeout(Duration::from_secs(300)).send().await;
            match r {
                Ok(r) if r.status() == StatusCode::PARTIAL_CONTENT => {
                    let b = r.bytes().await?;
                    crate::netpolicy::down(b.len()).await;
                    return Ok(b);
                }
                Ok(r) if r.status() == StatusCode::OK => {
                    let body = r.bytes().await?;
                    crate::netpolicy::down(body.len()).await;
                    let end = (b as usize + 1).min(body.len());
                    return Ok(body.slice((a as usize).min(end)..end));
                }
                Ok(r) if r.status() == StatusCode::FORBIDDEN || r.status() == StatusCode::UNAUTHORIZED => bail!("storage url expired (HTTP {})", r.status()),
                Ok(r) if tries < 4 => warn!("storage range: HTTP {}, retrying", r.status()),
                Err(e) if tries < 4 => warn!("storage range: {e}, retrying"),
                Ok(r) => bail!("storage range: HTTP {}", r.status()),
                Err(e) => return Err(e.into()),
            }
            backoff(tries, None).await;
        }
    }

    /// Batch download (Drime's sync daemon flow): one call mints a manifest token for up to
    /// 10,000 files; each file is then fetched as download-manifest/{token}/file/{i} — no per-file
    /// call to the rate-limited download endpoint.
    pub async fn manifest_mint(&self, hashes: &[String]) -> Result<(String, Vec<Value>)> {
        let v = self.json("download manifest", false, Method::POST, "file-entries/download-manifest", &[], Some(json!({ "hashes": hashes }))).await?;
        let token = v["token"].as_str().ok_or_else(|| anyhow!("download manifest: no token"))?.to_string();
        let mut entries = vec![];
        let mut offset = 0u64;
        loop {
            let p = self.json("manifest page", true, Method::GET, &format!("file-entries/download-manifest/{token}"), &[("offset", offset.to_string()), ("pageSize", "10000".into())], None).await?;
            let got = p["entries"].as_array().cloned().unwrap_or_default();
            let n = got.len() as u64;
            entries.extend(got);
            let total = p["total"].as_u64().unwrap_or(0);
            offset += n;
            if n == 0 || offset >= total {
                break;
            }
        }
        Ok((token, entries))
    }

    pub async fn manifest_file(&self, token: &str, i: u64, range: Option<(u64, u64)>) -> Result<Bytes> {
        let url = format!("{API}/file-entries/download-manifest/{token}/file/{i}");
        let res = self
            .send("manifest file", true, |h| {
                let mut rb = h.get(&url).timeout(Duration::from_secs(300));
                if let Some((a, b)) = range {
                    rb = rb.header(header::RANGE, format!("bytes={a}-{b}"));
                }
                rb
            })
            .await?;
        let b = res.bytes().await?;
        crate::netpolicy::down(b.len()).await;
        Ok(b)
    }

    // ------------------------------------------------------------------ mutations

    pub async fn create_folder(&self, name: &str, parent: Option<i64>, vault: Option<i64>) -> Result<Entry> {
        self.check_target("create folder", parent, vault.is_some()).await?;
        let mut b = json!({ "name": name, "parentId": parent });
        if self.workspace != 0 {
            b["workspaceId"] = json!(self.workspace);
        }
        if let Some(v) = vault {
            b["vaultId"] = json!(v);
            b["is_encrypted"] = json!(1);
        }
        let v = self.json("create folder", false, Method::POST, "folders", &[], Some(b)).await?;
        let f = v.get("folder").cloned().unwrap_or(v);
        serde_json::from_value(f).context("folder response")
    }

    /// Refuse to change protected drive entries. Without a listing yet, one is fetched first; if
    /// that fails, the change is refused too.
    async fn check_unprotected(&self, what: &str, ids: &[i64], vault: bool) -> Result<()> {
        if !vault && self.workspace == 0 {
            self.load_guard(what).await?;
        }
        refuse_protected(what, ids, GUARD.read().as_ref())
    }

    async fn load_guard(&self, what: &str) -> Result<()> {
        if crate::config::protected_paths().is_none() {
            bail!("{what} refused: the settings can't be read, so protected folders are unknown");
        }
        if !guard_current() {
            // one listing for all the changes waiting on it, not one each
            static LOADING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            let _one = LOADING.lock().await;
            if !guard_current() {
                self.sync_tree(0).await.with_context(|| format!("{what} refused: could not check for protected folders"))?;
            }
        }
        Ok(())
    }

    /// Nothing is ever put into a protected folder.
    async fn check_target(&self, what: &str, parent: Option<i64>, vault: bool) -> Result<()> {
        if parent.is_some() && !vault && self.workspace == 0 {
            self.load_guard(what).await?;
        }
        match (parent, GUARD.read().as_ref()) {
            (Some(p), Some(g)) if g.inside.contains(&p) => bail!("{what} refused: the target is a protected folder"),
            _ => Ok(()),
        }
    }

    pub async fn rename(&self, id: i64, name: &str) -> Result<()> {
        self.check_unprotected("rename", &[id], false).await?;
        let url = format!("{API}/file-entries/{id}");
        let name = name.to_string();
        self.send("rename", false, |h| {
            h.post(&url).header("X-HTTP-Method-Override", "PUT").json(&json!({ "name": name }))
        })
        .await?;
        Ok(())
    }

    pub async fn move_to(&self, ids: &[i64], dest: Option<i64>, vault: bool) -> Result<()> {
        self.check_unprotected("move", ids, vault).await?;
        self.check_target("move", dest, vault).await?;
        let path = if vault { "vault/file-entries/move" } else { "file-entries/move" };
        self.json("move", false, Method::POST, path, &[], Some(json!({ "entryIds": ids, "destinationId": dest }))).await?;
        Ok(())
    }

    pub async fn delete(&self, ids: &[i64], vault: bool) -> Result<()> {
        self.check_unprotected("delete", ids, vault).await?;
        let path = if vault { "vault/delete-entries" } else { "file-entries/delete" };
        self.json("delete", false, Method::POST, path, &[], Some(json!({ "entryIds": ids, "deleteForever": false }))).await?;
        Ok(())
    }

    /// Upload plain bytes into the drive (small: POST uploads, large: S3 multipart).
    pub async fn upload(&self, parent: Option<i64>, name: &str, data: impl Into<Data>) -> Result<Entry> {
        let data = data.into();
        self.check_target("upload", parent, false).await?;
        if data.len() <= SMALL_UPLOAD_MAX {
            let data = data.bytes().await?;
            let url = format!("{API}/uploads");
            crate::netpolicy::up(data.len()).await;
            let name = name.to_string();
            let res = self
                .send("upload", false, |h| {
                    let part = reqwest::multipart::Part::stream(data.clone())
                        .file_name(name.clone())
                        .mime_str("application/octet-stream")
                        .unwrap();
                    let form = reqwest::multipart::Form::new()
                        .text("parentId", parent.map(|p| p.to_string()).unwrap_or_default())
                        .text("relativePath", name.clone())
                        .text("workspaceId", self.workspace.to_string())
                        .part("file", part);
                    h.post(&url).multipart(form).timeout(Duration::from_secs(600))
                })
                .await?;
            let v: Value = res.json().await?;
            return serde_json::from_value(v.get("fileEntry").cloned().unwrap_or(v)).context("upload response");
        }
        let ext = std::path::Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
        let meta = json!({ "relativePath": name, "parentId": parent, "workspaceId": self.workspace });
        self.multipart(meta, name, &ext, "application/octet-stream", data.pieces()?, None).await
    }

    /// Replace a drive file's content in place (Drime keeps the old content as a version, the entry
    /// id and share links stay). Multipart for every size, like Drime's own desktop client.
    pub async fn replace_content(&self, id: i64, name: &str, data: impl Into<Data>) -> Result<Entry> {
        let data = data.into();
        self.check_unprotected("replace", &[id], false).await?;
        let ext = std::path::Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
        let size = data.len();
        // Drime requires the replacement to have the original's MIME type; guess it from the
        // extension, and if Drime names a different original type, retry with that one
        let mut mime = mime_for(name).to_string();
        let mut tries = 0;
        let c = loop {
            tries += 1;
            let r = self.json("replace create", false, Method::POST, &format!("file-entries/{id}/s3-multipart-replace/create"), &[],
                Some(json!({ "size": size, "disk": "uploads", "extension": ext, "filename": name, "mime": mime,
                             "parentId": "", "relativePath": "", "workspaceId": self.workspace }))).await;
            match r {
                Ok(c) => break c,
                Err(e) if tries == 1 && e.to_string().contains("does not match the original") => {
                    let msg = e.to_string();
                    match msg.rsplit_once("original (").and_then(|(_, t)| t.split_once(')')).map(|(m, _)| m.to_string()) {
                        Some(m) if m != mime => mime = m,
                        _ => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        };
        let key = c["key"].as_str().ok_or_else(|| anyhow!("replace create: no key"))?.to_string();
        let upload_id = c["uploadId"].as_str().ok_or_else(|| anyhow!("replace create: no uploadId"))?.to_string();
        let sent = match data.pieces() {
            Ok(p) => self.multipart_parts(&key, &upload_id, p).await,
            Err(e) => Err(e),
        };
        let parts = match sent {
            Ok(p) => p,
            Err(e) => {
                let _ = self.json("multipart abort", false, Method::POST, "s3/multipart/abort", &[], Some(json!({ "key": key, "uploadId": upload_id }))).await;
                return Err(e);
            }
        };
        self.json("multipart complete", false, Method::POST, "s3/multipart/complete", &[],
            Some(json!({ "key": key, "uploadId": upload_id, "parts": parts }))).await?;
        let v = self.json("replace finalize", false, Method::POST, &format!("file-entries/{id}/s3-multipart-replace/finalize"), &[],
            Some(json!({ "uploadId": upload_id, "key": key, "size": size, "clientMime": mime,
                         "clientExtension": if ext.is_empty() { "bin".to_string() } else { ext } }))).await?;
        let e = v.get("fileEntry").cloned().unwrap_or(v);
        Ok(serde_json::from_value(e).unwrap_or(Entry { id, name: name.to_string(), file_size: size, kind: "file".into(), ..Default::default() }))
    }

    // ------------------------------------------------------------------ versions

    pub async fn versions(&self, entry: i64) -> Result<Value> {
        self.json("versions", true, Method::GET, &format!("file-versions/{entry}"), &[], None).await
    }

    /// Download an old version into `f`, as it arrives (it can be larger than the memory).
    pub async fn version_download(&self, version: i64, f: &mut std::fs::File) -> Result<()> {
        use std::io::Write;
        let url = format!("{API}/file-versions/{version}/download");
        let mut res = self.send("version download", true, |h| h.get(&url).timeout(Duration::from_secs(4 * 3600))).await?;
        let (expected, mut got) = (res.content_length(), 0u64);
        while let Some(b) = res.chunk().await.context("version download")? {
            f.write_all(&b)?;
            got += b.len() as u64;
            crate::netpolicy::down(b.len()).await;
        }
        if expected.is_some_and(|e| e != got) {
            bail!("version download: got {got} bytes, expected {}", expected.unwrap_or(0));
        }
        Ok(())
    }

    pub async fn version_revert(&self, version: i64) -> Result<Value> {
        self.json("version revert", false, Method::POST, &format!("file-versions/{version}/revert"), &[], None).await
    }

    pub async fn version_delete(&self, version: i64) -> Result<()> {
        self.json("version delete", false, Method::DELETE, &format!("file-versions/{version}"), &[], None).await?;
        Ok(())
    }

    // ------------------------------------------------------------------ trash

    /// One page of the drive trash (newest first).
    pub async fn trash(&self, page: u32) -> Result<Value> {
        self.json("trash", true, Method::GET, "drive/file-entries",
            &[("workspaceId", "0".into()), ("deletedOnly", "true".into()), ("perPage", "100".into()), ("page", page.to_string()),
              ("orderBy", "deleted_at".into()), ("orderDir", "desc".into())], None).await
    }

    pub async fn trash_restore(&self, ids: &[i64]) -> Result<()> {
        self.json("restore", false, Method::POST, "file-entries/restore", &[], Some(json!({ "entryIds": ids }))).await?;
        Ok(())
    }

    /// One page of the Vault's trash (names are encrypted).
    pub async fn vault_trash(&self, vault_id: i64, page: u32) -> Result<(Vec<Entry>, u32, u64)> {
        let v = self
            .json("vault trash", true, Method::GET, "vault/file-entries",
                &[("vaultId", vault_id.to_string()), ("deletedOnly", "true".into()), ("page", page.to_string()), ("perPage", "100".into()),
                  ("orderBy", "deleted_at".into()), ("orderDir", "desc".into())], None)
            .await?;
        let p = v.get("pagination").unwrap_or(&v);
        let list: Vec<Entry> = serde_json::from_value(p.get("data").cloned().unwrap_or(json!([]))).context("vault trash")?;
        Ok((list, p.get("last_page").and_then(Value::as_u64).unwrap_or(1) as u32, p.get("total").and_then(Value::as_u64).unwrap_or(0)))
    }

    /// Restore vault entries from the Vault's trash (the call of Drime's web app).
    pub async fn vault_restore(&self, ids: &[i64]) -> Result<()> {
        self.json("vault restore", false, Method::POST, "vault/file-entries/restore", &[], Some(json!({ "entryIds": ids }))).await?;
        Ok(())
    }

    pub async fn delete_forever(&self, ids: &[i64]) -> Result<()> {
        self.check_unprotected("delete forever", ids, false).await?;
        // what is in the trash is not in the listing: a trashed protected folder is recognized by
        // its name there, and items that can't be found there are refused
        let Some(names) = crate::config::protected_names() else {
            bail!("delete forever refused: the settings can't be read, so protected folders are unknown");
        };
        let mut left: HashSet<i64> = ids.iter().copied().collect();
        for page in 1..=30 {
            let v = self.trash(page).await?;
            let list = v["data"].as_array().or_else(|| v["pagination"]["data"].as_array()).cloned().unwrap_or_default();
            for x in &list {
                let Some(id) = x["id"].as_i64().filter(|i| left.contains(i)) else { continue };
                let name = x["name"].as_str().unwrap_or("").to_lowercase();
                if x["type"].as_str() == Some("folder") && names.contains(&name) {
                    bail!("delete forever refused: \"{name}\" may be a protected folder; check it in Drime's web app");
                }
                left.remove(&id);
            }
            if left.is_empty() || list.is_empty() {
                break;
            }
        }
        if !left.is_empty() {
            bail!("delete forever refused: not found in the trash, please use Drime's web app");
        }
        self.json("delete forever", false, Method::POST, "file-entries/delete", &[], Some(json!({ "entryIds": ids, "deleteForever": true }))).await?;
        Ok(())
    }

    /// Rename a vault entry (Drime's web app: PUT vault/{id} with the old encrypted name).
    pub async fn rename_vault(&self, id: i64, enc_name: &str, initial_enc_name: &str) -> Result<()> {
        self.json("vault rename", false, Method::PUT, &format!("vault/{id}"), &[],
            Some(json!({ "name": enc_name, "initialName": initial_enc_name }))).await?;
        Ok(())
    }

    /// Replace a vault file's encrypted content in place (keeps the entry; new wrapped key).
    pub async fn replace_vault(&self, id: i64, enc: Bytes, wrapped_key: &str) -> Result<Entry> {
        let url = format!("{API}/vault/entries/{id}/replace-content");
        crate::netpolicy::up(enc.len()).await;
        let wrapped = wrapped_key.to_string();
        let res = self
            .send("vault replace", false, |h| {
                let part = reqwest::multipart::Part::stream(enc.clone()).file_name("blob").mime_str("application/octet-stream").unwrap();
                let form = reqwest::multipart::Form::new().part("file", part).text("wrappedFileKey", wrapped.clone());
                h.post(&url).multipart(form).timeout(Duration::from_secs(900))
            })
            .await?;
        let v: Value = res.json().await?;
        serde_json::from_value(v.get("fileEntry").cloned().unwrap_or(v)).context("vault replace response")
    }

    /// Like `replace_vault` for a file of any size, encrypted while it is sent. Returns the entry and
    /// its new wrapped key.
    pub async fn replace_vault_file(&self, id: i64, src: &FileSource, keys: &crate::crypto::VaultKeys) -> Result<(Entry, String)> {
        let url = format!("{API}/vault/entries/{id}/replace-content");
        let report = UPLOAD_PROGRESS.try_with(|p| p.clone()).ok();
        let wrapped = parking_lot::Mutex::new(String::new());
        let timeout = Duration::from_secs(900 + src.len() / 1_000_000);
        let res = self
            .send("vault replace", false, |h| {
                // each attempt has its own key: the same nonces never encrypt two contents
                let key = crate::crypto::random_key();
                let w = keys.wrap_file_key(&key);
                *wrapped.lock() = w.clone();
                let report = report.clone();
                let len = crate::crypto::encrypted_size(src.len());
                let body = futures_util::stream::try_unfold((Some(src.pieces(Some(key))), report), |(p, report)| async move {
                    let Some(p) = p else { return Ok(None) };
                    let p = p?;
                    if p.is_empty() {
                        return Ok::<_, anyhow::Error>(None);
                    }
                    let (piece, p) = p.take(1024 * 1024).await?;
                    crate::netpolicy::up(piece.len()).await;
                    if let Some(f) = &report {
                        f(piece.len() as u64);
                    }
                    Ok(Some((piece, (Some(Ok(p)), report))))
                });
                let part = reqwest::multipart::Part::stream_with_length(reqwest::Body::wrap_stream(body), len).file_name("blob").mime_str("application/octet-stream").unwrap();
                h.post(&url).multipart(reqwest::multipart::Form::new().part("file", part).text("wrappedFileKey", w)).timeout(timeout)
            })
            .await?;
        let v: Value = res.json().await?;
        let e = serde_json::from_value(v.get("fileEntry").cloned().unwrap_or(v)).context("vault replace response")?;
        Ok((e, wrapped.into_inner()))
    }

    /// Upload a new vault file of any size, encrypted piece by piece while it is sent. Returns the
    /// entry and its wrapped key.
    pub async fn upload_vault_file(&self, vault: i64, workspace: Option<i64>, parent: Option<i64>, enc_name: &str, src: &FileSource, keys: &crate::crypto::VaultKeys) -> Result<(Entry, String)> {
        let key = crate::crypto::random_key();
        let wrapped = keys.wrap_file_key(&key);
        let e = self.vault_multipart(vault, workspace, parent, enc_name, &wrapped, src.pieces(Some(key))?).await?;
        Ok((e, wrapped))
    }

    /// Upload already-encrypted bytes into a vault. Small files share batch requests (see
    /// ENTRIES_IN_FLIGHT); if Drime refuses those, multipart still works.
    pub async fn upload_vault(&self, vault: i64, workspace: Option<i64>, parent: Option<i64>, enc_name: &str, wrapped_key: &str, data: Bytes) -> Result<Entry> {
        if data.len() as u64 <= SMALL_UPLOAD_MAX {
            match self.upload_vault_batch(vault, workspace, parent, enc_name, wrapped_key, data.clone()).await {
                Ok(e) => return Ok(e),
                // only when the presign itself was refused: nothing exists on Drime yet
                Err(e) if presign_refused(&format!("{e:#}")) => {
                    warn!("{e:#}; using multipart");
                }
                Err(e) => return Err(e),
            }
        }
        self.upload_vault_multipart(vault, workspace, parent, enc_name, wrapped_key, data).await
    }

    /// The multipart flow for every size (large files; also for comparisons).
    pub async fn upload_vault_multipart(&self, vault: i64, workspace: Option<i64>, parent: Option<i64>, enc_name: &str, wrapped_key: &str, data: Bytes) -> Result<Entry> {
        self.vault_multipart(vault, workspace, parent, enc_name, wrapped_key, Pieces::Mem(data)).await
    }

    async fn vault_multipart(&self, vault: i64, workspace: Option<i64>, parent: Option<i64>, enc_name: &str, wrapped_key: &str, data: Pieces) -> Result<Entry> {
        // same metadata Drime's web vault uploader sends (camelCase isEncrypted, the vault's workspace)
        let meta = json!({ "vaultId": vault, "isEncrypted": 1, "workspaceId": workspace, "parentId": parent, "relativePath": null });
        let (t0, n) = (Instant::now(), data.len());
        let r = self.multipart(meta, enc_name, "bin", "application/octet-stream", data, Some(wrapped_key)).await;
        if trace_http() {
            tracing::info!(target: "http", "vault upload total bytes={n} ok={} {}ms", r.is_ok(), t0.elapsed().as_millis());
        }
        r
    }

    /// Queue one item for the next batch request of this kind (same `common` fields) and wait for
    /// its own answer.
    async fn batched(&self, kind: BatchKind, common: &Value, body: Value) -> Result<Value> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let key = (kind, common.to_string());
        let len = {
            let mut q = self.batches.lock();
            let v = q.entry(key.clone()).or_default();
            v.push(BatchItem { body, tx });
            v.len()
        };
        // one sender for the first waiting item and one more per further full batch; a sender that
        // finds nothing left simply ends
        if len % kind.max() == 1 {
            let (me, common) = (self.clone(), common.clone());
            tokio::spawn(async move {
                tokio::time::sleep(kind.window()).await;
                let _slot = match kind {
                    BatchKind::Entries => me.entries_slots.clone().acquire_owned().await.ok(),
                    BatchKind::Presign => None,
                };
                loop {
                    let items = {
                        let mut q = me.batches.lock();
                        let Some(v) = q.get_mut(&key) else { break };
                        let n = v.len().min(kind.max());
                        let items: Vec<BatchItem> = v.drain(..n).collect();
                        if v.is_empty() {
                            q.remove(&key);
                        }
                        items
                    };
                    if items.is_empty() {
                        break;
                    }
                    me.clone().send_batch(kind, common.clone(), items).await;
                }
            });
        }
        rx.await.map_err(|_| anyhow!("batch request dropped"))?.map_err(|e| anyhow!(e))
    }

    async fn send_batch(self, kind: BatchKind, common: Value, items: Vec<BatchItem>) {
        let (bodies, txs): (Vec<Value>, Vec<_>) = items.into_iter().map(|i| (i.body, i.tx)).unzip();
        let n = bodies.len();
        let (what, path, field) = match kind {
            BatchKind::Presign => ("presign batch", "s3/simple/presign-batch", "files"),
            BatchKind::Entries => ("entries batch", "s3/entries/batch", "results"),
        };
        if trace_http() {
            tracing::info!(target: "http", "{what} of {n} files");
        }
        let mut req = common;
        req["files"] = json!(bodies);
        // safe to repeat: a presign stores nothing, and registering the same object again returns the
        // same entry ("replayed": true, checked with `remote vreplay`)
        let res = self.json(what, true, Method::POST, path, &[], Some(req)).await;
        let answers: std::result::Result<Vec<Value>, String> = match res {
            Err(e) => Err(format!("{e:#}")),
            Ok(v) => match v.get(field).and_then(Value::as_array) {
                // answers come in the order of the files: anything else must not be matched up
                Some(a) if a.len() == n => Ok(a.clone()),
                Some(a) => Err(format!("{what}: {} answers for {n} files", a.len())),
                None => Err(format!("{what}: no {field} in the answer")),
            },
        };
        match answers {
            Ok(a) => txs.into_iter().zip(a).for_each(|(tx, v)| { let _ = tx.send(Ok(v)); }),
            Err(e) => txs.into_iter().for_each(|tx| { let _ = tx.send(Err(e.clone())); }),
        }
    }

    /// Like `upload_vault_single`, but sharing the presign and the registration request with the
    /// other small uploads going on at the same time.
    pub async fn upload_vault_batch(&self, vault: i64, workspace: Option<i64>, parent: Option<i64>, enc_name: &str, wrapped_key: &str, data: Bytes) -> Result<Entry> {
        const MIME: &str = "application/octet-stream";
        let size = data.len() as u64;
        // the folder is part of each file's registration, so files of different folders share a presign
        let common = json!({ "vaultId": vault, "isEncrypted": 1, "workspaceId": workspace });
        let p = self.batched(BatchKind::Presign, &common,
            json!({ "filename": enc_name, "mime": MIME, "size": size, "extension": "bin", "relativePath": null })).await?;
        let (Some(key), Some(url)) = (p["key"].as_str(), p["url"].as_str()) else {
            bail!("presign batch: refused: {}", p.to_string().chars().take(300).collect::<String>());
        };
        self.put_simple(url, MIME, &data).await?;
        let entry = json!({
            "vaultId": vault, "isEncrypted": 1, "workspaceId": workspace, "parentId": parent, "relativePath": null,
            "clientMime": MIME, "clientName": enc_name, "key": key, "filename": key.rsplit('/').next().unwrap_or(key),
            "size": size, "clientExtension": "bin", "wrappedFileKey": wrapped_key,
        });
        let r = self.batched(BatchKind::Entries, &json!({}), entry.clone()).await?;
        let status = r.get("status").and_then(Value::as_u64).unwrap_or(200);
        let fe = match r.get("fileEntry").filter(|f| f.is_object()) {
            Some(f) if status < 400 => f.clone(),
            _ if status == 429 || status >= 500 => {
                // not saved ("Too many files are being saved..."): register this one on its own
                warn!("entries batch: item HTTP {status}, registering it on its own");
                let v = self.json("s3 entries", false, Method::POST, "s3/entries", &[], Some(entry)).await?;
                v.get("fileEntry").cloned().unwrap_or(v)
            }
            _ => bail!("entries batch: HTTP {status}: {}", r.to_string().chars().take(300).collect::<String>()),
        };
        let e: Entry = serde_json::from_value(fe).context("entries batch response")?;
        // the answer must be about this very file
        if e.id == 0 || e.name != enc_name || e.parent_id != parent || e.file_size != size {
            bail!("entries batch: the answer is about another file (entry {})", e.id);
        }
        Ok(e)
    }

    /// Diagnostics: is registering the same stored object twice safe? Returns both answers.
    pub async fn vault_register_twice(&self, vault: i64, workspace: Option<i64>, parent: Option<i64>, enc_name: &str, wrapped_key: &str, data: Bytes) -> Result<[Value; 2]> {
        const MIME: &str = "application/octet-stream";
        let size = data.len() as u64;
        let common = json!({ "vaultId": vault, "isEncrypted": 1, "workspaceId": workspace });
        let p = self.batched(BatchKind::Presign, &common,
            json!({ "filename": enc_name, "mime": MIME, "size": size, "extension": "bin", "relativePath": null })).await?;
        let (key, url) = (p["key"].as_str().unwrap_or("").to_string(), p["url"].as_str().unwrap_or("").to_string());
        self.put_simple(&url, MIME, &data).await?;
        let entry = json!({
            "vaultId": vault, "isEncrypted": 1, "workspaceId": workspace, "parentId": parent, "relativePath": null,
            "clientMime": MIME, "clientName": enc_name, "key": key, "filename": key.rsplit('/').next().unwrap_or(&key),
            "size": size, "clientExtension": "bin", "wrappedFileKey": wrapped_key,
        });
        let a = self.batched(BatchKind::Entries, &json!({}), entry.clone()).await?;
        let b = self.batched(BatchKind::Entries, &json!({}), entry).await?;
        Ok([a, b])
    }

    /// PUT a whole small file to its presigned storage URL.
    async fn put_simple(&self, url: &str, mime: &str, data: &Bytes) -> Result<()> {
        crate::netpolicy::up(data.len()).await;
        let mut tries = 0;
        loop {
            tries += 1;
            let t0 = Instant::now();
            let r = self.http.put(url).header(header::CONTENT_TYPE, mime).body(data.clone()).timeout(Duration::from_secs(600)).send().await;
            if trace_http() {
                tracing::info!(target: "http", "s3 put {} bytes={} req={}ms", r.as_ref().map(|r| r.status().as_u16()).unwrap_or(0), data.len(), t0.elapsed().as_millis());
            }
            match r {
                Ok(r) if r.status().is_success() => break,
                Ok(r) if tries < 4 => warn!("simple put: HTTP {}, retrying", r.status()),
                Err(e) if tries < 4 => warn!("simple put: {e}, retrying"),
                Ok(r) => bail!("simple put: HTTP {}: {}", r.status(), r.text().await.unwrap_or_default().chars().take(300).collect::<String>()),
                Err(e) => return Err(e.into()),
            }
            backoff(tries, None).await;
        }
        report_upload_progress(data.len() as u64);
        Ok(())
    }

    /// Upload already-encrypted bytes into a vault with S3 "simple" upload: presign, one PUT,
    /// s3/entries (2 API calls instead of multipart's 4). Returns Drime's raw s3/entries answer.
    pub async fn upload_vault_single(&self, vault: i64, workspace: Option<i64>, parent: Option<i64>, enc_name: &str, wrapped_key: &str, data: Bytes) -> Result<Value> {
        let meta = json!({ "vaultId": vault, "isEncrypted": 1, "workspaceId": workspace, "parentId": parent, "relativePath": null });
        self.simple(meta, enc_name, "bin", "application/octet-stream", data, Some(wrapped_key)).await
    }

    async fn simple(&self, meta: Value, name: &str, ext: &str, mime: &str, data: Bytes, wrapped_key: Option<&str>) -> Result<Value> {
        let size = data.len() as u64;
        let mut pre = meta.clone();
        pre["filename"] = json!(name);
        pre["mime"] = json!(mime);
        pre["size"] = json!(size);
        pre["extension"] = json!(ext);
        let p = self.json("simple presign", false, Method::POST, "s3/simple/presign", &[], Some(pre)).await?;
        let key = p["key"].as_str().ok_or_else(|| anyhow!("simple presign: no key"))?.to_string();
        let url = p["url"].as_str().ok_or_else(|| anyhow!("simple presign: no url"))?.to_string();
        self.put_simple(&url, mime, &data).await?;
        let mut entry = meta;
        entry["clientMime"] = json!(mime);
        entry["clientName"] = json!(name);
        entry["filename"] = json!(key.rsplit('/').next().unwrap_or(&key));
        entry["size"] = json!(size);
        entry["clientExtension"] = json!(if ext.is_empty() { "bin" } else { ext });
        if let Some(w) = wrapped_key {
            entry["wrappedFileKey"] = json!(w);
        }
        self.json("s3 entries", false, Method::POST, "s3/entries", &[], Some(entry)).await
    }

    async fn multipart(&self, meta: Value, name: &str, ext: &str, mime: &str, data: Pieces, wrapped_key: Option<&str>) -> Result<Entry> {
        let size = data.len();
        let mut create = meta.clone();
        create["filename"] = json!(name);
        create["mime"] = json!(mime);
        create["size"] = json!(size);
        create["extension"] = json!(ext);
        let c = self.json("multipart create", false, Method::POST, "s3/multipart/create", &[], Some(create)).await?;
        let key = c["key"].as_str().ok_or_else(|| anyhow!("multipart create: no key"))?.to_string();
        let upload_id = c["uploadId"].as_str().ok_or_else(|| anyhow!("multipart create: no uploadId"))?.to_string();
        let res = self.multipart_parts(&key, &upload_id, data).await;
        let parts = match res {
            Ok(p) => p,
            Err(e) => {
                let _ = self.json("multipart abort", false, Method::POST, "s3/multipart/abort", &[],
                    Some(json!({ "key": key, "uploadId": upload_id }))).await;
                return Err(e);
            }
        };
        self.json("multipart complete", false, Method::POST, "s3/multipart/complete", &[],
            Some(json!({ "key": key, "uploadId": upload_id, "parts": parts }))).await?;
        let mut entry = meta;
        entry["clientMime"] = json!(mime);
        entry["clientName"] = json!(name);
        entry["filename"] = json!(key.rsplit('/').next().unwrap_or(&key));
        entry["size"] = json!(size);
        entry["clientExtension"] = json!(if ext.is_empty() { "bin" } else { ext });
        if let Some(w) = wrapped_key {
            entry["wrappedFileKey"] = json!(w);
        }
        let v = self.json("s3 entries", false, Method::POST, "s3/entries", &[], Some(entry)).await?;
        serde_json::from_value(v.get("fileEntry").cloned().unwrap_or(v)).context("s3/entries response")
    }

    /// Send the content as parts, several at a time. A part is read (and encrypted) only when its turn
    /// comes, so a file needs memory for the parts under way, whatever its size.
    async fn multipart_parts(&self, key: &str, upload_id: &str, data: Pieces) -> Result<Vec<Value>> {
        const MIB: u64 = 1024 * 1024;
        let total = data.len();
        let part = self.tuning.part_size.load(std::sync::atomic::Ordering::Relaxed).max(PART_SIZE).max(total.div_ceil(MAX_PARTS).div_ceil(MIB) * MIB);
        let par = self.tuning.upload_parallel.load(std::sync::atomic::Ordering::Relaxed).max(1);
        let count = total.div_ceil(part).max(1);
        let mut parts: Vec<Value> = vec![];
        let mut done = |r: std::result::Result<Result<(Value, u64)>, tokio::task::JoinError>| -> Result<()> {
            let (p, n) = r??;
            report_upload_progress(n);
            parts.push(p);
            Ok(())
        };
        let mut urls = std::collections::HashMap::<u64, String>::new();
        let mut data = data;
        // the parts run on their own, so they go on while the next one is read; dropped (on an error)
        // they end
        let mut running = tokio::task::JoinSet::new();
        for pn in 1..=count {
            while running.len() >= par {
                running.join_next().await.map(&mut done).transpose()?;
            }
            while let Some(r) = running.try_join_next() {
                done(r)?;
            }
            crate::upload::gate().await?;
            let mem = crate::upload::memory(part.min(total)).await?;
            // signed as they are needed: links for a whole large file would expire before their turn
            if !urls.contains_key(&pn) {
                urls = self.sign_parts(key, upload_id, (pn..=count).take(100).collect()).await?;
            }
            let url = urls.remove(&pn).ok_or_else(|| anyhow!("part {pn} not signed"))?;
            let (body, rest) = data.take(part as usize).await?;
            data = rest;
            let (c, key, upload_id) = (self.clone(), key.to_string(), upload_id.to_string());
            running.spawn(async move {
                let n = body.len() as u64;
                let r = c.put_part(&key, &upload_id, pn, url, body).await;
                drop(mem);
                r.map(|p| (p, n))
            });
        }
        while let Some(r) = running.join_next().await {
            done(r)?;
        }
        parts.sort_by_key(|p| p["PartNumber"].as_u64().unwrap_or(0));
        Ok(parts)
    }

    async fn sign_parts(&self, key: &str, upload_id: &str, numbers: Vec<u64>) -> Result<std::collections::HashMap<u64, String>> {
        let v = self.json("sign parts", true, Method::POST, "s3/multipart/batch-sign-part-urls", &[],
            Some(json!({ "key": key, "uploadId": upload_id, "partNumbers": numbers }))).await?;
        Ok(v["urls"].as_array().into_iter().flatten()
            .filter_map(|u| Some((u["partNumber"].as_u64()?, u["url"].as_str()?.to_string())))
            .collect())
    }

    async fn put_part(&self, key: &str, upload_id: &str, pn: u64, mut url: String, body: Bytes) -> Result<Value> {
        crate::netpolicy::up(body.len()).await;
        {
            let mut tries = 0;
            let etag = loop {
                tries += 1;
                let t0 = Instant::now();
                let r = self.http.put(&url).header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(body.clone()).timeout(Duration::from_secs(600)).send().await;
                if trace_http() {
                    tracing::info!(target: "http", "s3 put {} bytes={} req={}ms", r.as_ref().map(|r| r.status().as_u16()).unwrap_or(0), body.len(), t0.elapsed().as_millis());
                }
                match r {
                    Ok(r) if r.status().is_success() => {
                        let e = r.headers().get(header::ETAG).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                        if e.is_empty() {
                            bail!("part {pn}: no ETag");
                        }
                        break if e.starts_with('"') { e } else { format!("\"{e}\"") };
                    }
                    // the link expired (a long pause, a slow connection): get a new one
                    Ok(r) if tries < 4 && r.status() == StatusCode::FORBIDDEN => {
                        warn!("part {pn}: HTTP 403, signing it again");
                        if let Some(u) = self.sign_parts(key, upload_id, vec![pn]).await?.remove(&pn) {
                            url = u;
                        }
                    }
                    Ok(r) if tries < 4 => warn!("part {pn}: HTTP {}, retrying", r.status()),
                    Err(e) if tries < 4 => warn!("part {pn}: {e}, retrying"),
                    Ok(r) => bail!("part {pn}: HTTP {}", r.status()),
                    Err(e) => return Err(e.into()),
                }
                backoff(tries, None).await;
            };
            Ok(json!({ "PartNumber": pn, "ETag": etag }))
        }
    }
}

tokio::task_local! {
    /// Set by the engine around one file's upload: called with the bytes of every finished part.
    pub static UPLOAD_PROGRESS: std::sync::Arc<dyn Fn(u64) + Send + Sync>;
}

/// `OD_TRACE_HTTP=1`: log every Drime request (status, queue wait, duration, rate-limit headers).
fn trace_http() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("OD_TRACE_HTTP").is_some())
}

fn report_upload_progress(bytes: u64) {
    let _ = UPLOAD_PROGRESS.try_with(|f| f(bytes));
}

/// The presign was refused for good (not busy, not a network error): nothing was stored or registered.
fn presign_refused(e: &str) -> bool {
    e.starts_with("presign batch: refused") || ["400", "404", "405", "422"].iter().any(|c| e.starts_with(&format!("presign batch: HTTP {c}")))
}

#[derive(Clone, Debug, PartialEq)]
pub enum StoredObject {
    /// size of the stored object
    Found(u64),
    Missing(String),
}

/// Drime wants downloads to pause for this long.
#[derive(Debug)]
pub struct DownloadLimit(pub Duration);

impl std::fmt::Display for DownloadLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Drime is limiting downloads for {} s", self.0.as_secs())
    }
}

impl std::error::Error for DownloadLimit {}

/// The whole size, from "Content-Range: bytes 0-0/<size>" (also "*/<size>") or the length.
fn stored_size(r: &Response) -> Result<StoredObject> {
    let range = r.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok());
    range
        .and_then(|v| v.rsplit_once('/')?.1.parse().ok())
        .or_else(|| if r.status() == StatusCode::OK { r.content_length() } else { None })
        .map(StoredObject::Found)
        .ok_or_else(|| anyhow!("storage: HTTP {} without a size", r.status()))
}

/// Read a list that is paged by position, ordered by id, and changes meanwhile. Pages are read from
/// the last to the first: entries deleted during the read move the later ones to lower pages, which
/// are still to come. (First to last, entries that slipped onto a page already read were never seen,
/// and OpenDrime took them for deleted on Drime: 3 of 2000 test files, 2026-11-24.)
async fn read_shifting_pages<F, Fut>(page: F) -> Result<Vec<Entry>>
where
    F: Fn(i64) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<Entry>, i64)>>,
{
    use futures_util::stream::{self, StreamExt};
    let mut all = std::collections::BTreeMap::new();
    let (entries, last) = page(1).await?;
    all.extend(entries.into_iter().map(|e| (e.id, e)));
    if last > 1 {
        // still requested last page first (a delete moves entries to earlier pages, which are read
        // later), a few at a time; what a delete hides from a page already in flight is looked up
        // again by the caller (vault_still_there), something new shows up at the next refresh
        let mut pages = stream::iter((1..=last).rev()).map(&page).buffered(VAULT_PAGES_AT_ONCE);
        while let Some(r) = pages.next().await {
            all.extend(r?.0.into_iter().map(|e| (e.id, e)));
        }
    }
    Ok(all.into_values().collect())
}

/// The pages (ascending) where these ids would be listed, with a page of margin on both sides.
fn pages_around(missing: &HashSet<i64>, present: &[i64]) -> std::collections::BTreeSet<i64> {
    let last = (present.len() + missing.len()).div_ceil(VAULT_PAGE).max(1) as i64;
    // deletes during the read move entries to earlier pages; many missing ids mean many deletes,
    // so look further around (a page each way, plus one for every page's worth of them)
    let margin = 1 + (missing.len() / VAULT_PAGE) as i64;
    missing
        .iter()
        .flat_map(|id| {
            let p = (present.partition_point(|x| x < id) / VAULT_PAGE) as i64 + 1;
            (p - margin..=p + margin).filter(|p| (1..=last).contains(p)).collect::<Vec<_>>()
        })
        .collect()
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn content_tag_of_drive_and_vault_entries() {
        let drive = Entry { file_name: Some("obj-1".into()), ..Default::default() };
        assert_eq!(drive.content_tag(), Some("obj-1"));
        // a Vault upload response carries a stored object's key too; the listing only the wrapped key
        let uploaded = Entry { file_name: Some("obj-2".into()), wrapped_file_key: Some("wk".into()), ..Default::default() };
        let listed = Entry { wrapped_file_key: Some("wk".into()), ..Default::default() };
        assert_eq!(uploaded.content_tag(), listed.content_tag());
        assert_eq!(Entry::default().content_tag(), None);
        assert_eq!(Entry { file_name: Some(String::new()), ..Default::default() }.content_tag(), None);
    }

    fn e(id: i64, name: &str, parent: Option<i64>) -> Entry {
        Entry { id, name: name.into(), parent_id: parent, ..Default::default() }
    }

    #[test]
    fn protected_entries_are_found_and_refused() {
        // any order, any case; 20 is a folder of the same name somewhere else
        let list = vec![
            e(4, "abc", Some(3)), e(3, ".chunks", Some(2)), e(2, "Datastore", Some(1)), e(1, "backups", None),
            e(5, "other", Some(1)), e(6, "photos", None), e(20, "backups", Some(6)), e(21, "datastore", Some(20)),
        ];
        let g = protected_ids(&list);
        assert_eq!(g.related, HashSet::from([1, 2, 3, 4]));
        assert_eq!(g.inside, HashSet::from([2, 3, 4]));
        for i in [1, 2, 3, 4] {
            assert!(refuse_protected("delete", &[6, i], Some(&g)).is_err(), "{i}");
        }
        assert!(refuse_protected("delete", &[5, 6, 20, 21], Some(&g)).is_ok());
    }

    /// 429s lower the rate step by step down to a floor; quiet minutes bring it back.
    #[test]
    fn the_rate_adapts_to_429s() {
        let mut l = Limiter::new(6000);
        for _ in 0..20 {
            l.slow_down();
        }
        assert_eq!(l.per_min, 1500, "never below a quarter");
        let mut t = Instant::now();
        l.recover(t);
        assert_eq!(l.per_min, 1500, "not within the same minute");
        for _ in 0..10 {
            t += Duration::from_secs(61);
            l.recover(t);
        }
        assert_eq!(l.per_min, 6000, "back to the configured rate, not above");
        let mut small = Limiter::new(20);
        small.slow_down();
        assert_eq!(small.per_min, 15);
        small.slow_down();
        assert_eq!(small.per_min, 11);
        small.slow_down();
        assert_eq!(small.per_min, 10, "at least 10 a minute");
    }

    /// Change events of a backup datastore writing inside a protected folder don't count as changes;
    /// anything that leaves it or happens outside does.
    #[test]
    fn change_events_inside_protected_folders_are_ignored() {
        note_protected(&[e(-11, "backups", None), e(-12, "datastore", Some(-11)), e(-13, ".chunks", Some(-12)), e(-14, "photos", None)]);
        assert!(only_protected(Some(-13), None), "a new chunk in a protected folder");
        assert!(only_protected(Some(-12), Some(-13)), "moved within the protected folder");
        assert!(!only_protected(Some(-13), Some(-14)), "moved out of it");
        assert!(!only_protected(Some(-11), None), "next to the protected folder, not inside");
        assert!(!only_protected(Some(-14), None), "elsewhere");
        assert!(!only_protected(None, None), "no folder given");
    }

    /// Every changing call refuses before it sends anything (the client has no valid account here,
    /// so a call that got through would fail with a network or sign-in error instead).
    #[tokio::test]
    async fn every_call_refuses() {
        note_protected(&[e(-1, "backups", None), e(-2, "datastore", Some(-1)), e(-3, "x", Some(-2))]);
        let t = Tokens { access_token: "none".into(), refresh_token: "none".into(), expires_at: u64::MAX };
        let c = Client::new(t, 10).unwrap();
        for id in [-1, -2, -3] {
            let mut errs = vec![
                c.delete(&[id], false).await.unwrap_err(),
                c.delete(&[id], true).await.unwrap_err(),
                c.delete_forever(&[id]).await.unwrap_err(),
                c.rename(id, "y").await.unwrap_err(),
                c.move_to(&[id], None, false).await.unwrap_err(),
                c.replace_content(id, "y", Bytes::new()).await.unwrap_err(),
            ];
            if id != -1 {
                errs.push(c.upload(Some(id), "y", Bytes::new()).await.unwrap_err());
                errs.push(c.create_folder("y", Some(id), None).await.unwrap_err());
                errs.push(c.move_to(&[-99], Some(id), false).await.unwrap_err());
            }
            for e in errs {
                let m = format!("{e:#}");
                assert!(m.contains("refused") && m.contains("protected folder"), "{id}: {m}");
            }
        }
    }
}

#[cfg(test)]
mod paging_tests {
    use super::*;
    use std::cell::RefCell;

    fn slice(ids: &[i64], page: i64) -> Vec<Entry> {
        ids.chunks(10).nth(page as usize - 1).unwrap_or(&[]).iter().map(|i| Entry { id: *i, ..Default::default() }).collect()
    }

    /// `change` runs after every page read.
    async fn read(ids: Vec<i64>, change: impl Fn(&mut Vec<i64>)) -> (Vec<i64>, Vec<i64>) {
        let list = RefCell::new(ids);
        let got = read_shifting_pages(|p| {
            let mut l = list.borrow_mut();
            let r = (slice(&l, p), l.len().div_ceil(10).max(1) as i64);
            change(&mut l);
            async move { Ok(r) }
        })
        .await
        .unwrap();
        (got.into_iter().map(|e| e.id).collect(), list.into_inner())
    }

    #[tokio::test]
    async fn deletes_while_reading_hide_nothing() {
        for n in 1..=4 {
            let (got, left) = read((1..=205).collect(), |l| { l.drain(..n); }).await;
            assert!(left.iter().all(|i| got.contains(i)), "{n} deletes per page hid entries");
        }
        // deleted at the end, where the newest entries are
        let (got, left) = read((1..=205).collect(), |l| { l.pop(); l.remove(l.len() - 12); }).await;
        assert!(left.iter().all(|i| got.contains(i)));
    }

    #[tokio::test]
    async fn plain_reads_are_complete_and_unique() {
        for n in [0, 1, 10, 11, 40] {
            let (got, left) = read((1..=n).collect(), |_| {}).await;
            assert_eq!(got, left);
        }
    }

    #[test]
    fn missing_ids_are_looked_up_where_they_belong() {
        let present: Vec<i64> = (1..=10_000).map(|i| i * 2).collect(); // 5 pages
        let p = |id: i64| pages_around(&HashSet::from([id]), &present).into_iter().collect::<Vec<_>>();
        assert_eq!(p(1), vec![1, 2]);
        assert_eq!(p(8_001), vec![2, 3, 4]);
        assert_eq!(p(20_001), vec![5, 6]);
        assert_eq!(pages_around(&HashSet::from([5]), &[]).into_iter().collect::<Vec<_>>(), vec![1]);
    }
}

/// MIME type by file extension (what browsers and Drime's web uploader would send).
pub fn mime_for(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "rtf" => "application/rtf",
        "epub" => "application/epub+zip",
        _ => "application/octet-stream",
    }
}

async fn backoff(attempt: u32, retry_after: Option<u64>) {
    let base = retry_after.map(|s| s * 1000).unwrap_or_else(|| (500u64 << attempt.min(6)).min(30_000));
    let jitter = rand::random::<u64>() % 400;
    tokio::time::sleep(Duration::from_millis(base + jitter)).await;
}
