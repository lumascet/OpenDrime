//! Starts and stops a sync session (used by both the CLI and the desktop app).

use crate::{api, auth, cf, config::Config, crypto, engine};
use anyhow::{Context, Result};
use notify::{EventKind, RecursiveMode, Watcher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, Notify};
use tracing::{error, info, warn};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct StoredVault {
    pub id: i64,
    pub keys: Vec<u8>,
}

pub fn load_vault() -> Option<engine::VaultCtx> {
    let raw = auth::read_protected("vault.bin").ok()?;
    let s: StoredVault = serde_json::from_slice(&raw).ok()?;
    Some(engine::VaultCtx { id: s.id, keys: crypto::VaultKeys::from_bytes(&s.keys).ok()?, workspace: None })
}

pub fn store_vault(id: i64, keys: &crypto::VaultKeys) -> Result<()> {
    auth::write_protected("vault.bin", &serde_json::to_vec(&StoredVault { id, keys: keys.to_bytes() })?)
}

pub fn client(rate: usize) -> Result<api::Client> {
    api::Client::new(auth::load_tokens()?, rate)
}

pub fn normalize_root(root: &std::path::Path) -> Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    let c = std::fs::canonicalize(root)?;
    // canonicalize gives \\?\C:\...; cfapi and our path math want the plain form
    Ok(PathBuf::from(c.to_string_lossy().trim_start_matches(r"\\?\")))
}

/// A running sync session. Dropping it without `stop()` leaves the loop running.
pub struct Session {
    pub engine: Arc<engine::Engine>,
    pub refresh_now: Arc<Notify>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// synced team workspaces (each its own sync root and engine)
    pub workspaces: Vec<Session>,
}

impl Session {
    pub async fn stop(mut self) {
        let mut all = std::mem::take(&mut self.workspaces);
        all.push(self);
        all.iter().for_each(|s| s.engine.stop());
        for mut s in all {
            if let Some(tx) = s.stop.take() {
                let _ = tx.send(());
            }
            if let Some(t) = s.task.take() {
                let _ = t.await;
            }
        }
    }

    /// Every engine of this session (personal drive first).
    pub fn engines(&self) -> Vec<Arc<engine::Engine>> {
        std::iter::once(self.engine.clone()).chain(self.workspaces.iter().map(|w| w.engine.clone())).collect()
    }
}

/// Register + connect the sync root, do the initial listing in the background, and run the loop.
pub async fn start(cfg: Config) -> Result<Session> {
    if cfg.damaged {
        anyhow::bail!("The settings file config.json can't be read, so protected folders are unknown. Repair it (a copy of the last settings is config.bak.json next to it).");
    }
    let root = normalize_root(&cfg.root)?;
    let interval = cfg.interval.max(15);
    let api = client(cfg.rate)?;
    let mut vault = if cfg.sync_vault { load_vault() } else { None };
    if let Some(v) = vault.as_mut() {
        if let Ok(list) = api.vaults().await {
            v.workspace = list.iter().find(|x| x.id == v.id).and_then(|x| x.workspace_id);
        }
    }
    if vault.is_none() {
        info!("vault keys not stored: only the drive is synced");
    }
    let account = match api.me().await {
        Ok(me) => me.get("user").unwrap_or(&me)["id"].to_string(),
        Err(_) => "account".into(),
    };
    match cf::register_shell(&root, &account) {
        Ok(()) => info!("sync root registered with Explorer"),
        Err(e) => {
            warn!("Explorer integration unavailable ({e:#}); using plain cloud-files registration");
            cf::register(&root)?;
        }
    }
    // folder backups run beside the sync, on their own client (own request budget)
    if let Ok(b) = client(1500) {
        tokio::spawn(crate::backup::run_loop(Arc::new(b)));
    }
    // team workspaces the user chose to sync: own folder, own Explorer entry, own engine
    let mut workspaces = vec![];
    for w in cfg.workspaces.iter().filter(|w| w.enabled && w.id != 0) {
        let wroot = match normalize_root(&cfg.workspace_root(&w.name)) {
            Ok(r) => r,
            Err(e) => {
                warn!("workspace {}: {e:#}", w.name);
                continue;
            }
        };
        let wapi = match client(cfg.rate / 2) {
            Ok(c) => c.in_workspace(w.id),
            Err(e) => {
                warn!("workspace {}: {e:#}", w.name);
                continue;
            }
        };
        if let Err(e) = cf::register_shell_named(&wroot, &format!("{account}-ws{}", w.id), &format!("{} - {}", cf::DISPLAY_NAME, w.name)) {
            warn!("workspace {}: Explorer integration unavailable ({e:#})", w.name);
            if let Err(e) = cf::register(&wroot) {
                warn!("workspace {}: {e:#}", w.name);
                continue;
            }
        }
        let mut wcfg = cfg.clone();
        wcfg.root = wroot.clone();
        wcfg.sync_vault = false;
        wcfg.excluded = vec![];
        match start_root(wroot.clone(), wapi, None, wcfg, interval) {
            Ok(s) => {
                info!("workspace {} syncs into {}", w.name, wroot.display());
                workspaces.push(s);
            }
            Err(e) => warn!("workspace {}: {e:#}", w.name),
        }
    }
    let mut main = start_root(root, api, vault, cfg, interval)?;
    if main.engine.vault.is_some() {
        tokio::spawn(crate::verify::background(Arc::downgrade(&main.engine)));
    }
    main.workspaces = workspaces;
    Ok(main)
}

/// Seconds between asking Drime what changed (the full listing runs only when something did).
const CHECK_SECS: u64 = 15;

/// Engine + cloud-files connection + watcher + refresh loop for one sync root.
fn start_root(root: PathBuf, api: api::Client, vault: Option<engine::VaultCtx>, cfg: Config, interval: u64) -> Result<Session> {
    let eng = engine::Engine::new(root.clone(), api, vault, cfg);
    let conn = cf::connect(&root, &engine::callbacks(), true)?;
    info!("sync root {} connected", root.display());

    let refresh_now = Arc::new(Notify::new());
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let e = eng.clone();
    let rn = refresh_now.clone();
    let task = tokio::spawn(async move {
        let _conn = conn; // disconnects on drop
        if let Err(err) = e.refresh().await.context("initial listing") {
            error!("{err:#}");
        } else {
            info!("initial sync done: {} entries", e.index.lock().nodes.len());
        }
        let e2 = e.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
            Ok(ev) => {
                if matches!(ev.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                    for p in ev.paths {
                        e2.queue_local(p);
                    }
                }
            }
            Err(err) => warn!("watcher: {err}"),
        });
        let _watcher = match watcher {
            Ok(mut w) => {
                if let Err(err) = w.watch(&root, RecursiveMode::Recursive) {
                    error!("watcher: {err}");
                }
                Some(w)
            }
            Err(err) => {
                error!("watcher: {err}");
                None
            }
        };
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        // Drime is asked what changed this often (a request or two); the full listing runs only when
        // something did, when asked for (`refresh_now`), or every half hour
        let interval = interval.min(CHECK_SECS);
        let mut next_refresh = tokio::time::Instant::now() + Duration::from_secs(interval);
        let mut full = false;
        let mut next_policy = tokio::time::Instant::now();
        let mut auto_paused = false;
        // a refresh of a big Drime takes a minute or more: it runs next to the uploads
        let mut refreshing: Option<tokio::task::JoinHandle<()>> = None;
        let mut again = false;
        loop {
            if refreshing.as_ref().is_some_and(|h| h.is_finished()) {
                refreshing = None;
                next_refresh = tokio::time::Instant::now() + Duration::from_secs(if again { 0 } else { interval });
                again = false;
            }
            tokio::select! {
                _ = tick.tick() => {
                    if tokio::time::Instant::now() >= next_policy {
                        next_policy = tokio::time::Instant::now() + Duration::from_secs(30);
                        let cfg = Config::load();
                        let reason = crate::netpolicy::apply(&cfg);
                        if reason.is_some() != auto_paused {
                            auto_paused = reason.is_some();
                            match reason {
                                Some(r) => info!("pausing: {r}"),
                                None => info!("resuming: the connection/power condition is gone"),
                            }
                            e.set_paused(cfg.paused || auto_paused);
                        }
                    }
                    e.process_pending().await;
                    if refreshing.is_none() && tokio::time::Instant::now() >= next_refresh {
                        let e = e.clone();
                        let full = std::mem::take(&mut full);
                        refreshing = Some(tokio::spawn(async move {
                            let _ = if full { e.refresh().await } else { e.refresh_if_changed().await };
                        }));
                    }
                }
                _ = rn.notified() => {
                    full = true;
                    if refreshing.is_some() {
                        again = true; // what changed may have missed the listing under way
                    } else {
                        next_refresh = tokio::time::Instant::now();
                    }
                }
                _ = &mut stop_rx => {
                    if let Some(h) = refreshing.take() {
                        h.abort();
                        let _ = h.await;
                    }
                    e.uploads_ended().await;
                    info!("sync stopped");
                    break;
                }
            }
        }
    });
    Ok(Session { engine: eng, refresh_now, stop: Some(stop_tx), task: Some(task), workspaces: vec![] })
}
