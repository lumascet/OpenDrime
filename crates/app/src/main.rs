#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! OpenDrime desktop app: tray icon + popup, sign-in, settings; runs the drime-od engine in-process.

use drime_od::config::{self, Config};
use drime_od::events::{Event, Status};
use drime_od::{auth, cf, crypto, runner};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, RunEvent, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tracing::{error, info, warn};

const POPUP_W: f64 = 400.0;
const POPUP_H: f64 = 660.0;

#[derive(Default)]
struct AppState {
    session: tokio::sync::Mutex<Option<runner::Session>>,
    account: Mutex<Option<Value>>,
    vault_id: Mutex<Option<i64>>,
    last_sync: AtomicU64,
    login_cancel: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    popup_hidden_at: Mutex<Option<Instant>>,
}

type Res<T> = Result<T, String>;
fn e2s(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn ae(e: anyhow::Error) -> String {
    format!("{e:#}")
}

// ------------------------------------------------------------------ session lifecycle

async fn start_session(app: &AppHandle) -> anyhow::Result<()> {
    let st = app.state::<AppState>();
    let mut guard = st.session.lock().await;
    if let Some(s) = guard.take() {
        s.stop().await;
    }
    let cfg = Config::load();
    // account + vault metadata (best effort)
    if let Ok(c) = runner::client(60) {
        match c.me().await {
            Ok(me) => {
                let u = me.get("user").cloned().unwrap_or(me);
                *st.account.lock() = Some(u);
            }
            Err(e) => warn!("users/me: {e:#}"),
        }
        if let Ok(v) = c.vaults().await {
            *st.vault_id.lock() = v.first().map(|v| v.id);
        }
    }
    let session = runner::start(cfg).await?;
    // team workspace engines: their problems and transfers go to the same feed
    for we in session.engines().into_iter().skip(1) {
        let mut wrx = we.bus.subscribe();
        let app3 = app.clone();
        tauri::async_runtime::spawn(async move {
            let mut notes = Notifier::default();
            loop {
                match wrx.recv().await {
                    Ok(ev) => {
                        if matches!(ev, Event::Status { .. } | Event::Stats { .. }) {
                            continue; // the tray shows the personal drive's state
                        }
                        notes.on_event(&app3, &ev);
                        let _ = app3.emit("engine", &ev);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
    }
    let mut rx = session.engine.bus.subscribe();
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut notes = Notifier::default();
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    notes.on_event(&app2, &ev);
                    if let Event::Status { status } = &ev {
                        if *status == Status::UpToDate {
                            app2.state::<AppState>().last_sync.store(drime_od::events::now_ms(), Ordering::Relaxed);
                        }
                        set_tray(&app2, status);
                    }
                    let _ = app2.emit("engine", &ev);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
    *guard = Some(session);
    // Drive and Vault get their own folder icons in Explorer (they exist once the root is connected)
    if let (Ok(root), Ok(dd)) = (runner::normalize_root(&Config::load().root), auth::data_dir()) {
        if let Err(e) = foldericons::apply(&root, &dd) {
            warn!("folder icons: {e:#}");
        }
    }
    drop(guard);
    let _ = app.emit("state-changed", ());
    Ok(())
}

async fn stop_session(app: &AppHandle) {
    let st = app.state::<AppState>();
    let taken = st.session.lock().await.take();
    if let Some(s) = taken {
        s.stop().await;
    }
}

fn set_tray(app: &AppHandle, s: &Status) {
    let (file, tip): (&[u8], String) = match s {
        Status::UpToDate => (include_bytes!("../icons/tray-ok.png"), format!("OpenDrime — {}", tr("up to date"))),
        Status::Syncing | Status::Starting => (include_bytes!("../icons/tray-sync.png"), format!("OpenDrime — {}", tr("syncing…"))),
        Status::Paused => (include_bytes!("../icons/tray-pause.png"), format!("OpenDrime — {}", tr("paused"))),
        Status::Offline(_) => (include_bytes!("../icons/tray-offline.png"), format!("OpenDrime — {}", tr("offline"))),
        Status::Error(m) => (include_bytes!("../icons/tray-error.png"), format!("OpenDrime — {}", m.chars().take(60).collect::<String>())),
    };
    if let Some(t) = app.tray_by_id("main") {
        if let Ok(img) = Image::from_bytes(file) {
            let _ = t.set_icon(Some(img));
        }
        let _ = t.set_tooltip(Some(tip));
    }
    if let Some(m) = app.try_state::<TrayMenu>() {
        let _ = m.pause.set_text(tr(if *s == Status::Paused { "Resume syncing" } else { "Pause syncing" }));
    }
}

// ------------------------------------------------------------------ windows

fn popup(app: &AppHandle) -> tauri::WebviewWindow {
    if let Some(w) = app.get_webview_window("popup") {
        return w;
    }
    let w = WebviewWindowBuilder::new(app, "popup", WebviewUrl::App("popup.html".into()))
        .title("OpenDrime")
        .inner_size(POPUP_W, POPUP_H)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .resizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .visible(false)
        .build()
        .expect("popup window");
    let w2 = w.clone();
    let app2 = app.clone();
    w.on_window_event(move |ev| {
        if let WindowEvent::Focused(false) = ev {
            let _ = w2.hide();
            *app2.state::<AppState>().popup_hidden_at.lock() = Some(Instant::now());
        }
    });
    w
}

fn show_popup_at(app: &AppHandle, anchor: Option<(f64, f64, f64, f64)>) {
    let w = popup(app);
    // the monitor the tray icon is on (not the one the hidden popup last was on: monitors come and
    // go, and each can have its own scaling); fall back to the primary monitor
    let monitors = w.available_monitors().unwrap_or_default();
    let contains = |m: &tauri::Monitor, x: f64, y: f64| {
        let (p, s) = (m.position(), m.size());
        x >= p.x as f64 && y >= p.y as f64 && x < p.x as f64 + s.width as f64 && y < p.y as f64 + s.height as f64
    };
    let mon = anchor
        .and_then(|(ax, ay, aw, ah)| monitors.iter().find(|m| contains(m, ax + aw / 2.0, ay + ah / 2.0)).cloned())
        .or_else(|| w.primary_monitor().ok().flatten())
        .or_else(|| monitors.first().cloned());
    let scale = mon.as_ref().map(|m| m.scale_factor()).unwrap_or(1.0);
    let work = mon
        .as_ref()
        .map(|m| {
            let a = m.work_area();
            (a.position.x as f64, a.position.y as f64, a.size.width as f64, a.size.height as f64)
        })
        .unwrap_or((0.0, 0.0, 1920.0, 1040.0));
    let anchor = anchor.filter(|(ax, ay, aw, _)| mon.as_ref().is_some_and(|m| contains(m, ax + aw / 2.0, *ay)));
    let (x, y, pw, ph) = popup_rect(work, scale, anchor);
    let pos = PhysicalPosition::new(x.round() as i32, y.round() as i32);
    // move first: on a monitor with another scaling Windows resizes the window as it arrives, so a
    // size set before that would be scaled twice
    let _ = w.set_position(pos);
    let _ = w.set_size(tauri::PhysicalSize::new(pw.round() as u32, ph.round() as u32));
    let _ = w.set_position(pos);
    let _ = w.show();
    let _ = w.set_focus();
}

/// Where the popup goes (x, y, width, height in physical pixels): at the tray icon, else in the
/// bottom-right corner, and never larger than the work area (small or strongly scaled screens).
fn popup_rect(work: (f64, f64, f64, f64), scale: f64, anchor: Option<(f64, f64, f64, f64)>) -> (f64, f64, f64, f64) {
    let (mx, my, mw, mh) = work;
    let (pw, ph) = ((POPUP_W * scale).min(mw), (POPUP_H * scale).min(mh));
    let (x, y) = match anchor {
        Some((ax, ay, aw, _)) => {
            let x = (ax + aw / 2.0 - pw / 2.0).clamp(mx + 4.0, (mx + mw - pw - 4.0).max(mx + 4.0));
            (x, if ay > my + mh / 2.0 { my + mh - ph } else { my + 4.0 })
        }
        None => (mx + mw - pw - 8.0, my + mh - ph - 8.0),
    };
    (x.min(mx + mw - pw).max(mx), y.min(my + mh - ph).max(my), pw, ph)
}

#[cfg(test)]
mod popup_tests {
    use super::*;

    #[test]
    fn popup_stays_on_the_screen() {
        // work areas (taskbar at the bottom, the top or the left) in physical pixels, each at its scaling
        for (work, scale) in [
            ((0.0, 0.0, 1366.0, 728.0), 1.25), ((0.0, 0.0, 1280.0, 672.0), 1.5), ((0.0, 0.0, 1920.0, 1032.0), 1.75),
            ((-2560.0, 0.0, 2560.0, 1392.0), 1.0), ((2560.0, 48.0, 3840.0, 2112.0), 2.0), ((72.0, 0.0, 1208.0, 720.0), 1.0), ((0.0, 0.0, 600.0, 400.0), 2.0),
        ] {
            let (mx, my, mw, mh) = work;
            for a in [None, Some((mx + mw - 30.0, my + mh + 8.0, 24.0, 24.0)), Some((mx + 5.0, my, 24.0, 24.0))] {
                let (x, y, w, h) = popup_rect(work, scale, a);
                assert!(x >= mx && y >= my && x + w <= mx + mw && y + h <= my + mh, "{work:?} {scale} {a:?}: {:?}", (x, y, w, h));
                assert!(w <= POPUP_W * scale && h <= POPUP_H * scale);
            }
        }
        assert_eq!(popup_rect((0.0, 0.0, 2560.0, 1392.0), 1.0, None), (2152.0, 724.0, 400.0, 660.0));
    }
}

fn toggle_popup(app: &AppHandle, anchor: Option<(f64, f64, f64, f64)>) {
    let w = popup(app);
    if w.is_visible().unwrap_or(false) {
        let _ = w.hide();
        return;
    }
    // the click that took focus away already hid it: don't reopen immediately
    if let Some(t) = *app.state::<AppState>().popup_hidden_at.lock() {
        if t.elapsed().as_millis() < 250 {
            return;
        }
    }
    show_popup_at(app, anchor);
}

fn show_login(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("login") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let _ = WebviewWindowBuilder::new(app, "login", WebviewUrl::App("login.html".into()))
        .title("Sign in · OpenDrime")
        .inner_size(460.0, 620.0)
        .resizable(false)
        .decorations(false)
        .center()
        .build();
}

fn show_settings(app: &AppHandle, section: Option<String>) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        if let Some(s) = section {
            let _ = w.emit("open-section", s);
        }
        return;
    }
    let url = match section {
        Some(s) => format!("settings.html?s={s}"),
        None => "settings.html".into(),
    };
    let _ = WebviewWindowBuilder::new(app, "settings", WebviewUrl::App(url.into()))
        .title("OpenDrime Settings")
        .inner_size(880.0, 620.0)
        .min_inner_size(720.0, 480.0)
        .decorations(false)
        .center()
        .build();
}

fn open_url(u: &str) {
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", u]).spawn();
}

// ------------------------------------------------------------------ commands

#[tauri::command]
async fn get_state(app: AppHandle, st: State<'_, AppState>) -> Res<Value> {
    let cfg = Config::load();
    let signed_in = auth::load_tokens().is_ok();
    let sess = st.session.lock().await;
    let (status, recent, issues, stats, unlocked) = match sess.as_ref() {
        Some(s) => {
            let e = &s.engine;
            let (files, folders, vault_files) = e.stats();
            let (local, total, last) = *e.storage.lock();
            let (account_used, account_total) = *e.account.lock();
            (
                serde_json::to_value(e.bus.status()).unwrap(),
                serde_json::to_value(e.bus.recent()).unwrap(),
                serde_json::to_value(e.bus.issues()).unwrap(),
                json!({ "files": files, "folders": folders, "vault_files": vault_files, "local_bytes": local, "total_bytes": total, "last_sync": last, "account_used": account_used, "account_total": account_total }),
                e.vault.is_some(),
            )
        }
        None => (
            if signed_in { json!({ "state": "starting" }) } else { json!({ "state": "signed_out" }) },
            json!([]),
            json!([]),
            json!({}),
            false,
        ),
    };
    let _ = app;
    Ok(json!({
        "signed_in": signed_in,
        "account": st.account.lock().clone(),
        "status": status,
        "recent": recent,
        "issues": issues,
        "stats": stats,
        "pending": PENDING.load(Ordering::Relaxed),
        "config": cfg,
        "vault": { "exists": st.vault_id.lock().is_some(), "id": *st.vault_id.lock(), "unlocked": unlocked, "stored": runner::load_vault().is_some() },
        "last_sync": st.last_sync.load(Ordering::Relaxed),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

#[tauri::command]
async fn sign_in(app: AppHandle, st: State<'_, AppState>) -> Res<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    *st.login_cancel.lock() = Some(tx);
    let tokens = tokio::select! {
        r = auth::login() => r.map_err(ae)?,
        _ = rx => return Err("cancelled".into()),
    };
    auth::save_tokens(&tokens).map_err(ae)?;
    info!("signed in");
    // the sign-in window continues with folder + Vault steps, then calls finish_onboarding
    start_session(&app).await.map_err(ae)
}

#[tauri::command]
async fn finish_onboarding(app: AppHandle) {
    if let Some(w) = app.get_webview_window("login") {
        let _ = w.close();
    }
    show_popup_at(&app, None);
}

#[tauri::command]
fn cancel_sign_in(st: State<'_, AppState>) {
    if let Some(tx) = st.login_cancel.lock().take() {
        let _ = tx.send(());
    }
}

#[tauri::command]
async fn sign_out(app: AppHandle, st: State<'_, AppState>) -> Res<()> {
    stop_session(&app).await;
    auth::remove("tokens.bin").map_err(ae)?;
    auth::remove("vault.bin").map_err(ae)?;
    *st.account.lock() = None;
    *st.vault_id.lock() = None;
    set_tray(&app, &Status::Offline("signed out".into()));
    let _ = app.emit("state-changed", ());
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.close();
    }
    show_login(&app);
    Ok(())
}

#[tauri::command]
async fn unlock_vault(app: AppHandle, password: String) -> Res<()> {
    let c = runner::client(60).map_err(ae)?;
    let v = c.vaults().await.map_err(ae)?.into_iter().next().ok_or("This account has no Vault.")?;
    let check = v.check.clone().ok_or("The Vault has no password check value.")?;
    let salt = match &v.salt {
        Some(s) => Some(base64::Engine::decode(&base64::engine::general_purpose::STANDARD, s).map_err(e2s)?),
        None => None,
    };
    let keys = tauri::async_runtime::spawn_blocking(move || crypto::VaultKeys::derive(&password, salt.as_deref()))
        .await
        .map_err(e2s)?
        .map_err(ae)?;
    if !keys.verify_check(&check) {
        return Err("That Vault Pass is not correct.".into());
    }
    runner::store_vault(v.id, &keys).map_err(ae)?;
    let mut cfg = Config::load();
    if !cfg.sync_vault {
        cfg.sync_vault = true;
        cfg.save().map_err(ae)?;
    }
    start_session(&app).await.map_err(ae)
}

#[tauri::command]
async fn lock_vault(app: AppHandle) -> Res<()> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    let vdir = root.join(drime_od::engine::VAULT_DIR);
    // refuse while local Vault changes are not uploaded yet
    let mut pending = 0;
    let mut stack = vec![vdir.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            match cf::placeholder_info(&p) {
                Ok(Some(i)) if i.in_sync => {}
                _ if drime_od::engine::ignored(&e.file_name().to_string_lossy()) => {}
                _ => pending += 1,
            }
            if p.is_dir() {
                stack.push(p);
            }
        }
    }
    if pending > 0 {
        return Err(format!("{pending} Vault item(s) haven't finished uploading. Try again in a moment."));
    }
    stop_session(&app).await;
    auth::remove("vault.bin").map_err(ae)?;
    // our own process removing placeholders is not reported back as deletes (verified by selftest)
    if vdir.exists() {
        if let Err(e) = std::fs::remove_dir_all(&vdir) {
            warn!("removing {}: {e}", vdir.display());
        }
    }
    start_session(&app).await.map_err(ae)
}

#[tauri::command]
async fn set_paused(app: AppHandle, st: State<'_, AppState>, paused: bool) -> Res<()> {
    let mut cfg = Config::load();
    cfg.paused = paused;
    cfg.save().map_err(ae)?;
    if let Some(s) = st.session.lock().await.as_ref() {
        for x in std::iter::once(s).chain(s.workspaces.iter()) {
            x.engine.set_paused(paused);
            if !paused {
                x.refresh_now.notify_one();
            }
        }
    }
    set_tray(&app, &if paused { Status::Paused } else { Status::Syncing });
    Ok(())
}

#[tauri::command]
async fn refresh_now(st: State<'_, AppState>) -> Res<()> {
    if let Some(s) = st.session.lock().await.as_ref() {
        s.refresh_now.notify_one();
    }
    Ok(())
}

#[tauri::command]
async fn clear_issues(st: State<'_, AppState>) -> Res<()> {
    if let Some(s) = st.session.lock().await.as_ref() {
        s.engine.bus.clear_issues();
    }
    Ok(())
}

#[tauri::command]
fn open_folder(sub: Option<String>) -> Res<()> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    let p = match sub {
        Some(s) => root.join(s),
        None => root,
    };
    std::process::Command::new("explorer").arg(&p).spawn().map_err(e2s)?;
    Ok(())
}

#[tauri::command]
fn reveal(rel: String) -> Res<()> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    let p = root.join(rel);
    use std::os::windows::process::CommandExt;
    std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", p.display())).spawn().map_err(e2s)?;
    Ok(())
}

#[tauri::command]
fn open_web() {
    open_url("https://app.drime.cloud/drive");
}

#[tauri::command]
async fn open_settings(app: AppHandle, section: Option<String>) {
    if let Some(p) = app.get_webview_window("popup") {
        let _ = p.hide();
    }
    show_settings(&app, section);
}

/// Sign in again in the browser (new permissions, fresh tokens); syncing keeps running.
#[tauri::command]
async fn reauth(app: AppHandle) -> Res<()> {
    let tokens = auth::login().await.map_err(ae)?;
    auth::save_tokens(&tokens).map_err(ae)?;
    info!("signed in again");
    notify(&app, "OpenDrime", &tr("Signed in again. Share links are available."));
    let _ = app.emit("state-changed", ());
    Ok(())
}

#[tauri::command]
async fn show_login_cmd(app: AppHandle) {
    if let Some(p) = app.get_webview_window("popup") {
        let _ = p.hide();
    }
    show_login(&app);
}

#[tauri::command]
fn hide_popup(app: AppHandle) {
    if let Some(p) = app.get_webview_window("popup") {
        let _ = p.hide();
    }
}

#[tauri::command]
async fn quit(app: AppHandle) {
    stop_session(&app).await;
    app.exit(0);
}

/// Folders the user can set to "always on this PC" / "on demand": the Drive and Vault roots and
/// their direct subfolders.
#[tauri::command]
async fn list_keep_folders() -> Res<Vec<Value>> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut out = vec![];
        for area in [drime_od::engine::DRIVE_DIR, drime_od::engine::VAULT_DIR] {
            let a = root.join(area);
            if !a.is_dir() {
                continue;
            }
            let mut kids: Vec<_> = std::fs::read_dir(&a).into_iter().flatten().flatten().filter(|e| e.path().is_dir()).collect();
            kids.sort_by_key(|e| e.file_name().to_string_lossy().to_lowercase());
            for (depth, p) in std::iter::once((0, a.clone())).chain(kids.iter().map(|e| (1, e.path()))) {
                let pinned = cf::placeholder_info(&p).ok().flatten().map(|i| i.pinned).unwrap_or(false);
                out.push(json!({
                    "rel": p.strip_prefix(&root).unwrap().to_string_lossy(),
                    "name": p.file_name().unwrap().to_string_lossy(),
                    "area": area,
                    "depth": depth,
                    "pinned": pinned,
                    "local_bytes": drime_od::engine::local_bytes(&p),
                }));
            }
        }
        out
    })
    .await
    .map_err(e2s)
}

#[tauri::command]
async fn set_keep(st: State<'_, AppState>, rel: String, keep: bool) -> Res<()> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    let p = root.join(&rel);
    if !p.starts_with(&root) {
        return Err("bad path".into());
    }
    cf::set_pin(&p, if keep { Some(true) } else { None }, true).map_err(ae)?;
    if keep {
        // download everything below it in the background, 8 files at a time
        tauri::async_runtime::spawn_blocking(move || drime_od::engine::hydrate_tree(&p));
    }
    if let Some(s) = st.session.lock().await.as_ref() {
        s.refresh_now.notify_one();
    }
    Ok(())
}

#[tauri::command]
async fn free_up(st: State<'_, AppState>, rel: Option<String>) -> Res<Value> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    let p = rel.map(|r| root.join(r)).unwrap_or(root.clone());
    let (n, bytes) = tauri::async_runtime::spawn_blocking(move || drime_od::engine::free_up(&p)).await.map_err(e2s)?;
    if let Some(s) = st.session.lock().await.as_ref() {
        s.refresh_now.notify_one();
    }
    Ok(json!({ "files": n, "bytes": bytes }))
}

// ------------------------------------------------------------------ storage, versions, trash

#[tauri::command]
async fn storage_breakdown(st: State<'_, AppState>) -> Res<Value> {
    match st.session.lock().await.as_ref() {
        Some(s) => Ok(s.engine.breakdown()),
        None => Err("not syncing".into()),
    }
}

/// Team workspaces of the account and whether each is synced here.
#[tauri::command]
async fn list_workspaces() -> Res<Vec<Value>> {
    let c = runner::client(60).map_err(ae)?;
    let cfg = Config::load();
    Ok(c.workspaces().await.map_err(ae)?.into_iter().map(|(id, name)| {
        let enabled = cfg.workspaces.iter().any(|w| w.id == id && w.enabled);
        json!({ "id": id, "name": name, "enabled": enabled, "path": cfg.workspace_root(&name).to_string_lossy() })
    }).collect())
}

#[tauri::command]
async fn history(query: String, kind: String, offset: usize) -> Res<Value> {
    let (items, total) = tauri::async_runtime::spawn_blocking(move || drime_od::history::read(&query, &kind, offset, 100)).await.map_err(e2s)?;
    Ok(json!({ "items": items, "total": total }))
}

#[tauri::command]
async fn cleanup_report(st: State<'_, AppState>) -> Res<Value> {
    match st.session.lock().await.as_ref() {
        Some(s) => Ok(s.engine.cleanup_report()),
        None => Err("not syncing".into()),
    }
}

/// Move entries to the Drime trash (from the clean-up view; recoverable from the trash).
#[tauri::command]
async fn trash_entries(st: State<'_, AppState>, drive: Vec<i64>, vault: Vec<i64>) -> Res<()> {
    let c = runner::client(300).map_err(ae)?;
    if !drive.is_empty() {
        c.delete(&drive, false).await.map_err(ae)?;
    }
    if !vault.is_empty() {
        c.delete(&vault, true).await.map_err(ae)?;
    }
    if let Some(s) = st.session.lock().await.as_ref() {
        s.refresh_now.notify_one();
    }
    Ok(())
}

/// Drime entry id behind a local path (from its placeholder identity).
fn entry_for(rel: &str) -> Res<(i64, bool, PathBuf)> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    let p = root.join(rel);
    let info = cf::placeholder_info(&p).map_err(ae)?.ok_or("This file is not synced yet.")?;
    let id = drime_od::engine::Id::decode(&info.identity).ok_or("Unknown file.")?;
    Ok((id.id, id.area == drime_od::engine::Area::Vault, p))
}

fn first_array(v: &Value) -> Vec<Value> {
    for k in ["versions", "data", "entries"] {
        if let Some(a) = v.get(k).and_then(|x| x.as_array()) {
            return a.clone();
        }
        if let Some(a) = v.get("pagination").and_then(|p| p.get(k)).and_then(|x| x.as_array()) {
            return a.clone();
        }
    }
    v.as_array().cloned().unwrap_or_default()
}

#[tauri::command]
async fn versions(rel: String) -> Res<Value> {
    let (id, vault, _) = entry_for(&rel)?;
    if vault {
        return Err("Version history is not available for Vault files yet.".into());
    }
    let c = runner::client(120).map_err(ae)?;
    let v = c.versions(id).await.map_err(ae)?;
    let list: Vec<Value> = first_array(&v)
        .into_iter()
        .map(|x| {
            let user = x.get("user").map(|u| u["display_name"].as_str().or(u["email"].as_str()).unwrap_or("").to_string()).unwrap_or_default();
            json!({
                "id": x["id"],
                "created_at": x.get("created_at").or(x.get("updated_at")).cloned().unwrap_or(Value::Null),
                "size": x.get("file_size").or(x.get("size")).cloned().unwrap_or(json!(0)),
                "current": x.get("is_current").or(x.get("current")).and_then(|c| c.as_bool().or(c.as_i64().map(|n| n != 0))).unwrap_or(false),
                "user": user,
            })
        })
        .collect();
    Ok(json!({ "entry": id, "versions": list, "raw_keys": v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()) }))
}

#[tauri::command]
async fn version_save(rel: String, version: i64, label: String) -> Res<String> {
    let (_, _, p) = entry_for(&rel)?;
    let c = runner::client(120).map_err(ae)?;
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let safe: String = label.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == ' ' { c } else { '-' }).collect();
    let mut target = p.with_file_name(format!("{stem} (version {safe}){ext}"));
    for i in 2.. {
        if !target.exists() {
            break;
        }
        target = p.with_file_name(format!("{stem} (version {safe} {i}){ext}"));
    }
    // under a name that is never synced until it is complete
    let part = target.with_file_name(format!("{}.partial", target.file_name().unwrap().to_string_lossy()));
    let r = async {
        c.version_download(version, &mut std::fs::File::create(&part)?).await?;
        std::fs::rename(&part, &target)?;
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = r {
        let _ = std::fs::remove_file(&part);
        return Err(ae(e));
    }
    Ok(target.file_name().unwrap().to_string_lossy().to_string())
}

#[tauri::command]
async fn version_restore(st: State<'_, AppState>, rel: String, version: i64) -> Res<()> {
    let (_, _, p) = entry_for(&rel)?;
    let c = runner::client(120).map_err(ae)?;
    c.version_revert(version).await.map_err(ae)?;
    // the local copy is now outdated: free it so the next open fetches the restored content
    if matches!(cf::placeholder_info(&p), Ok(Some(i)) if i.in_sync) {
        let _ = cf::dehydrate(&p);
    }
    if let Some(s) = st.session.lock().await.as_ref() {
        s.refresh_now.notify_one();
    }
    Ok(())
}

#[tauri::command]
async fn version_delete(version: i64) -> Res<()> {
    runner::client(120).map_err(ae)?.version_delete(version).await.map_err(ae)
}

#[tauri::command]
async fn open_versions(app: AppHandle, rel: String) -> Res<()> {
    if let Some(p) = app.get_webview_window("popup") {
        let _ = p.hide();
    }
    if let Some(w) = app.get_webview_window("versions") {
        let _ = w.close();
    }
    let q: String = url::form_urlencoded::byte_serialize(rel.as_bytes()).collect();
    WebviewWindowBuilder::new(&app, "versions", WebviewUrl::App(format!("versions.html?rel={q}").into()))
        .title("Version history · OpenDrime")
        .inner_size(560.0, 560.0)
        .decorations(false)
        .center()
        .build()
        .map_err(e2s)?;
    Ok(())
}

#[tauri::command]
async fn trash_list(page: u32) -> Res<Value> {
    let c = runner::client(120).map_err(ae)?;
    let v = c.trash(page.max(1)).await.map_err(ae)?;
    let items: Vec<Value> = first_array(&v)
        .into_iter()
        .map(|x| json!({ "id": x["id"], "name": x["name"], "type": x["type"], "size": x["file_size"], "deleted_at": x["deleted_at"] }))
        .collect();
    let last = v.get("last_page").and_then(|x| x.as_u64()).unwrap_or(1);
    let total = v.get("total").and_then(|x| x.as_u64()).unwrap_or(items.len() as u64);
    Ok(json!({ "items": items, "page": page.max(1), "last_page": last, "total": total }))
}

/// The Vault's trash, with decrypted names (needs the unlocked Vault).
#[tauri::command]
async fn vault_trash_list(page: u32) -> Res<Value> {
    let v = runner::load_vault().ok_or("Unlock the Vault first.")?;
    let (list, last, total) = runner::client(120).map_err(ae)?.vault_trash(v.id, page.max(1)).await.map_err(ae)?;
    let mut items: Vec<Value> = list
        .into_iter()
        .map(|e| {
            let name = v.keys.decrypt_name(&e.name).unwrap_or_else(|_| "(unreadable name)".into());
            let size = if e.is_folder() { 0 } else { drime_od::crypto::decrypted_size(e.file_size) };
            json!({ "id": e.id, "name": name, "type": if e.is_folder() { "folder" } else { "file" }, "size": size, "deleted_at": e.deleted_at })
        })
        .collect();
    items.sort_by(|a, b| b["deleted_at"].as_str().cmp(&a["deleted_at"].as_str()));
    Ok(json!({ "items": items, "page": page.max(1), "last_page": last, "total": total }))
}

#[tauri::command]
async fn vault_trash_restore(st: State<'_, AppState>, ids: Vec<i64>) -> Res<()> {
    runner::client(120).map_err(ae)?.vault_restore(&ids).await.map_err(ae)?;
    if let Some(s) = st.session.lock().await.as_ref() {
        s.refresh_now.notify_one();
    }
    Ok(())
}

/// Allow a held delete (the popup's "Allow" button).
#[tauri::command]
async fn allow_delete(st: State<'_, AppState>, path: String) -> Res<()> {
    if let Some(s) = st.session.lock().await.as_ref() {
        s.engine.allow_delete(&path);
        for w in &s.workspaces {
            w.engine.allow_delete(&path);
        }
    }
    Ok(())
}

/// Confirm that the items this message reports as missing are really gone on Drime.
#[tauri::command]
async fn accept_missing(st: State<'_, AppState>, message: String) -> Res<()> {
    let g = st.session.lock().await;
    let Some(s) = g.as_ref() else { return Err("Sync is not running.".into()) };
    let mut found = false;
    for x in std::iter::once(s).chain(s.workspaces.iter()) {
        if x.engine.accept_missing(&message) {
            found = true;
            x.refresh_now.notify_one();
        }
    }
    if found { Ok(()) } else { Err("This is no longer held.".into()) }
}

/// Restore what a held delete had already moved to the trash.
#[tauri::command]
async fn undo_delete(st: State<'_, AppState>, path: String) -> Res<usize> {
    let engines: Vec<_> = match st.session.lock().await.as_ref() {
        Some(s) => std::iter::once(s.engine.clone()).chain(s.workspaces.iter().map(|w| w.engine.clone())).collect(),
        None => vec![],
    };
    let mut n = 0;
    for e in engines {
        n += e.undo_delete(&path).await.map_err(ae)?;
    }
    if let Some(s) = st.session.lock().await.as_ref() {
        s.refresh_now.notify_one();
    }
    Ok(n)
}

#[tauri::command]
async fn trash_restore(st: State<'_, AppState>, ids: Vec<i64>) -> Res<()> {
    runner::client(120).map_err(ae)?.trash_restore(&ids).await.map_err(ae)?;
    if let Some(s) = st.session.lock().await.as_ref() {
        s.refresh_now.notify_one();
    }
    Ok(())
}

/// Permanent: the UI asks for confirmation first.
#[tauri::command]
async fn trash_delete(ids: Vec<i64>) -> Res<()> {
    runner::client(120).map_err(ae)?.delete_forever(&ids).await.map_err(ae)
}

#[tauri::command]
async fn list_drive_folders(parent_id: Option<i64>, parent_path: Option<String>) -> Res<Vec<Value>> {
    let c = runner::client(120).map_err(ae)?;
    let items = c.list_folders(parent_id).await.map_err(ae)?;
    let mut out: Vec<Value> = items
        .into_iter()
        .map(|e| {
            let path = match &parent_path {
                Some(p) if !p.is_empty() => format!("{p}/{}", e.name),
                _ => e.name.clone(),
            };
            let protected = config::protection(&path) == Some(config::Relation::Inside);
            json!({ "id": e.id, "name": e.name, "protected": protected })
        })
        .collect();
    out.sort_by_key(|v| v["name"].as_str().unwrap_or("").to_lowercase());
    Ok(out)
}

/// Progress of the storage check.
#[tauri::command]
async fn storage_check_state(st: State<'_, AppState>) -> Res<Value> {
    let Some(e) = st.session.lock().await.as_ref().map(|s| s.engine.clone()) else { return Ok(Value::Null) };
    let done = drime_od::verify::results_file().map(|p| drime_od::verify::load(&p)).unwrap_or_default();
    let files = e.vault_files();
    let (ok, bad, open) = drime_od::verify::summary(files.iter().map(|(x, _)| (x.id, x.file_size)), &done);
    let names: Vec<&String> = files.iter().filter(|(x, _)| done.get(&x.id).is_some_and(|c| c.size == x.file_size && matches!(c.result.as_str(), "missing" | "size"))).map(|(_, r)| r).take(50).collect();
    Ok(json!({ "ok": ok, "bad": bad, "open": open, "names": names }))
}

#[tauri::command]
fn protected_list() -> Vec<String> {
    Config::load().protected
}

#[tauri::command]
async fn protected_add(app: AppHandle, path: String) -> Res<Vec<String>> {
    let p = config::clean_path(&path).ok_or("Enter the path of a Drive folder, for example Photos/Archive.")?;
    // a typo would protect nothing
    let e = runner::client(120).map_err(ae)?.resolve(&p).await.map_err(ae)?;
    if !e.is_some_and(|e| e.is_folder()) {
        return Err(format!("{p} is not a folder on Drime."));
    }
    let mut cfg = Config::load();
    if !cfg.protected.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
        cfg.protected.push(p.clone());
        cfg.save().map_err(ae)?;
        info!("protected folder added: {p}");
        start_session(&app).await.map_err(ae)?;
    }
    Ok(cfg.protected)
}

/// The UI asks for confirmation first.
#[tauri::command]
async fn protected_remove(app: AppHandle, path: String) -> Res<Vec<String>> {
    let mut cfg = Config::load();
    cfg.protected.retain(|x| !x.eq_ignore_ascii_case(&path));
    cfg.save().map_err(ae)?;
    info!("protected folder removed: {path}");
    start_session(&app).await.map_err(ae)?;
    Ok(cfg.protected)
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Res<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().set_title("Choose the OpenDrime folder").pick_folder(move |p| {
        let _ = tx.send(p.map(|p| p.to_string()));
    });
    Ok(rx.await.unwrap_or(None).map(|p| {
        let pb = PathBuf::from(&p);
        // picking an existing folder means "put the sync folder inside it" unless it is empty
        let empty = std::fs::read_dir(&pb).map(|mut r| r.next().is_none()).unwrap_or(true);
        if empty || pb.file_name().map(|n| n.to_string_lossy().eq_ignore_ascii_case("DrimeOD")).unwrap_or(false) {
            p
        } else {
            pb.join("DrimeOD").to_string_lossy().to_string()
        }
    }))
}

const NO_WINDOW: u32 = 0x0800_0000;

fn set_autostart(on: bool) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe()?;
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    let st = if on {
        std::process::Command::new("reg")
            .args(["add", key, "/v", "DrimeOD", "/t", "REG_SZ", "/d", &format!("\"{}\" --hidden", exe.display()), "/f"])
            .creation_flags(NO_WINDOW)
            .output()?
            .status
    } else {
        std::process::Command::new("reg").args(["delete", key, "/v", "DrimeOD", "/f"]).creation_flags(NO_WINDOW).output()?.status
    };
    if on && !st.success() {
        anyhow::bail!("could not update the Windows startup entry");
    }
    Ok(())
}

#[tauri::command]
async fn save_config(app: AppHandle, config: Config) -> Res<()> {
    let old = Config::load();
    let mut cfg = config;
    // backups are managed by their own commands; the settings page may hold an old copy
    cfg.backups = old.backups.clone();
    // only changed by protected_add / protected_remove
    cfg.protected = old.protected.clone();
    cfg.damaged = old.damaged;
    // pause/resume comes from the tray and popup, the settings page may hold an old value
    cfg.paused = old.paused;
    cfg.backup_interval = old.backup_interval;
    cfg.device_uuid = old.device_uuid.clone();
    cfg.device_id = old.device_id;
    cfg.update_repo = old.update_repo.clone();
    cfg.interval = cfg.interval.clamp(15, 3600);
    cfg.rate = cfg.rate.clamp(60, 10_000);
    if cfg.root != old.root {
        let r = cfg.root.to_string_lossy().to_lowercase();
        let windows_dir = std::env::var("SystemRoot").unwrap_or_default().to_lowercase();
        if cfg.root.parent().is_none() || (!windows_dir.is_empty() && r.starts_with(&windows_dir)) {
            return Err("Choose a folder inside your user profile or on a data drive.".into());
        }
        std::fs::create_dir_all(&cfg.root).map_err(e2s)?;
        if std::fs::read_dir(&cfg.root).map(|mut d| d.next().is_some()).unwrap_or(false) {
            return Err("The new sync folder must be empty.".into());
        }
    }
    if cfg.start_with_windows != old.start_with_windows {
        set_autostart(cfg.start_with_windows).map_err(ae)?;
    }
    cfg.save().map_err(ae)?;
    // workspaces switched off: their engines stop with the session; remove their Explorer entry
    let off: Vec<_> = old.workspaces.iter().filter(|w| w.enabled && !cfg.workspaces.iter().any(|n| n.id == w.id && n.enabled)).cloned().collect();
    if !off.is_empty() {
        stop_session(&app).await;
        for w in off {
            if let Ok(r) = runner::normalize_root(&old.workspace_root(&w.name)) {
                let _ = cf::unregister(&r);
                info!("workspace {} no longer synced; its folder stays at {}", w.name, r.display());
            }
        }
    }
    if cfg.root != old.root {
        stop_session(&app).await;
        if let Ok(r) = runner::normalize_root(&old.root) {
            let _ = cf::unregister(&r);
        }
    }
    start_session(&app).await.map_err(ae)
}

// ------------------------------------------------------------------ backups

#[tauri::command]
fn backup_status() -> Value {
    json!({ "jobs": drime_od::backup::status(), "interval": Config::load().backup_interval, "paused": Config::load().paused })
}

#[tauri::command]
async fn backup_add(app: AppHandle, encrypted: Option<bool>) -> Res<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().set_title("Choose a folder to back up").pick_folder(move |p| {
        let _ = tx.send(p.map(|p| p.to_string()));
    });
    let Some(p) = rx.await.unwrap_or(None) else { return Ok(None) };
    let name = drime_od::backup::add_with(&PathBuf::from(p), None, encrypted.unwrap_or(false)).map_err(ae)?;
    Ok(Some(name))
}

#[tauri::command]
fn backup_add_path(path: String, encrypted: Option<bool>) -> Res<String> {
    drime_od::backup::add_with(&PathBuf::from(path), None, encrypted.unwrap_or(false)).map_err(ae)
}

/// The usual folders to back up (Documents, Desktop, Pictures, ...), where they really are
/// (OneDrive/other redirections included), and whether they are backed up already.
#[tauri::command]
fn backup_presets() -> Vec<Value> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let shell = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders").ok();
    let expand = |s: String| -> String {
        let mut out = s.clone();
        for (k, v) in std::env::vars() {
            out = out.replace(&format!("%{k}%"), &v).replace(&format!("%{}%", k.to_uppercase()), &v);
        }
        out
    };
    let have: Vec<String> = Config::load().backups.iter().map(|j| j.path.to_string_lossy().to_lowercase()).collect();
    [("Documents", "Personal"), ("Desktop", "Desktop"), ("Pictures", "My Pictures"), ("Videos", "My Video"), ("Music", "My Music")]
        .iter()
        .filter_map(|(label, val)| {
            let p = shell.as_ref().and_then(|k| k.get_value::<String, _>(*val).ok()).map(expand)?;
            let pb = PathBuf::from(&p);
            pb.is_dir().then(|| json!({ "name": label, "path": p, "added": have.contains(&p.to_lowercase()) }))
        })
        .collect()
}

#[tauri::command]
async fn backup_remove(path: String) -> Res<()> {
    let c = runner::client(120).map_err(ae)?;
    drime_od::backup::remove(&c, &PathBuf::from(path)).await.map_err(ae)
}

#[tauri::command]
fn backup_pause(path: String, paused: bool) -> Res<()> {
    drime_od::backup::set_paused(&PathBuf::from(path), paused).map_err(ae)
}

#[tauri::command]
fn backup_run_now() {
    drime_od::backup::run_now();
}

#[tauri::command]
fn backup_set_exclusions(path: String, exclusions: Vec<String>) -> Res<()> {
    drime_od::backup::set_exclusions(&PathBuf::from(path), exclusions).map_err(ae)
}

#[tauri::command]
fn backup_set_interval(minutes: u64) -> Res<()> {
    let mut c = Config::load();
    c.backup_interval = minutes.clamp(5, 24 * 60);
    c.save().map_err(ae)?;
    drime_od::backup::run_now();
    Ok(())
}

#[tauri::command]
async fn backup_remote_list() -> Res<Value> {
    let c = runner::client(120).map_err(ae)?;
    let list = drime_od::restore::remote_backups(&c).await.map_err(ae)?;
    Ok(json!(list))
}

#[tauri::command]
async fn backup_inventory(backup: i64) -> Res<Value> {
    let c = runner::client(300).map_err(ae)?;
    Ok(json!(drime_od::restore::inventory(&c, backup).await.map_err(ae)?))
}

#[tauri::command]
async fn backup_pick_target(app: AppHandle) -> Res<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().set_title("Restore into this folder").pick_folder(move |p| {
        let _ = tx.send(p.map(|p| p.to_string()));
    });
    Ok(rx.await.unwrap_or(None))
}

#[tauri::command]
async fn backup_restore(backup: i64, only: Vec<String>, target: String) -> Res<()> {
    if target.trim().is_empty() {
        return Err("Choose where to restore to.".into());
    }
    if drime_od::restore::status().running {
        return Err("A restore is already running.".into());
    }
    let c = std::sync::Arc::new(runner::client(1500).map_err(ae)?);
    tauri::async_runtime::spawn(async move {
        if let Err(e) = drime_od::restore::restore(c, backup, only, PathBuf::from(target)).await {
            warn!("restore: {e:#}");
        }
    });
    Ok(())
}

#[tauri::command]
fn backup_restore_status() -> Value {
    json!(drime_od::restore::status())
}

#[tauri::command]
async fn backup_verify(path: String) -> Res<Value> {
    let c = runner::client(300).map_err(ae)?;
    Ok(json!(drime_od::backup::verify(&c, &PathBuf::from(path)).await.map_err(ae)?))
}

#[tauri::command]
fn backup_open(path: String) -> Res<()> {
    std::process::Command::new("explorer").arg(&path).spawn().map_err(e2s)?;
    Ok(())
}

// ------------------------------------------------------------------ Explorer commands, notifications

mod foldericons;
mod install;
mod shellmenu;

/// German UI? ("auto" follows the Windows display language)
fn de() -> bool {
    match Config::load().language.as_str() {
        "de" => true,
        "en" => false,
        _ => (unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() } & 0x3ff) == 0x07,
    }
}

/// Fixed texts the app shows outside the web pages (tray, notifications, dialogs).
fn tr(en: &str) -> String {
    if !de() {
        return en.to_string();
    }
    match en {
        "Open OpenDrime folder" => "OpenDrime-Ordner öffnen",
        "Pause syncing" => "Sync pausieren",
        "Resume syncing" => "Sync fortsetzen",
        "Settings…" => "Einstellungen …",
        "Quit OpenDrime" => "OpenDrime beenden",
        "Copy Drime link" => "Drime-Link kopieren",
        "Open on drime.cloud" => "Auf drime.cloud öffnen",
        "Version history" => "Versionsverlauf",
        "up to date" => "aktuell",
        "syncing" => "synchronisiert",
        "syncing…" => "synchronisiert …",
        "paused" => "pausiert",
        "offline" => "offline",
        "signed out" => "abgemeldet",
        "metered connection" => "getaktete Verbindung",
        "on battery" => "Akkubetrieb",
        "OpenDrime needs attention" => "OpenDrime braucht Aufmerksamkeit",
        "Upload finished" => "Upload fertig",
        "Drime storage almost full" => "Drime-Speicher fast voll",
        "Drime link copied" => "Drime-Link kopiert",
        "OpenDrime update available" => "OpenDrime-Update verfügbar",
        "Some files could not be backed up." => "Einige Dateien konnten nicht gesichert werden.",
        "Signed in again. Share links are available." => "Erneut angemeldet. Freigabelinks sind verfügbar.",
        "Vault files are end-to-end encrypted and can't be shared by link." => "Vault-Dateien sind Ende-zu-Ende-verschlüsselt und lassen sich nicht per Link teilen.",
        "This item is not in the OpenDrime folder." => "Dieses Element liegt nicht im OpenDrime-Ordner.",
        "OpenDrime needs your permission to create share links. Sign in again under Settings › Account (one time)." =>
            "OpenDrime braucht deine Erlaubnis für Freigabelinks. Melde dich einmal unter Einstellungen › Konto erneut an.",
        other => other,
    }
    .to_string()
}

#[tauri::command]
fn set_language(app: AppHandle, lang: String) -> Res<()> {
    let mut c = Config::load();
    c.language = match lang.as_str() { "de" | "en" => lang, _ => "auto".into() };
    c.save().map_err(ae)?;
    if let Some(m) = app.try_state::<TrayMenu>() {
        let _ = m.pause.set_text(tr("Pause syncing"));
        let _ = m.open.set_text(tr("Open OpenDrime folder"));
        let _ = m.settings.set_text(tr("Settings…"));
        let _ = m.quit.set_text(tr("Quit OpenDrime"));
    }
    if let (Ok(exe), Ok(root)) = (std::env::current_exe(), runner::normalize_root(&Config::load().root)) {
        let _ = shellmenu::install(&exe, &root.join("Drive"), tr);
    }
    let _ = app.emit("language-changed", ());
    Ok(())
}

fn message_box(text: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("OpenDrime"), MB_OK | MB_ICONINFORMATION);
    }
}

/// Latest known release, if newer: (version, page).
static UPDATE: parking_lot::Mutex<Option<(String, String)>> = parking_lot::Mutex::new(None);

#[tauri::command]
async fn check_updates(app: AppHandle, notify_user: Option<bool>) -> Res<Value> {
    let repo = Config::load().update_source();
    let found = install::check_update(&repo).await.map_err(ae)?;
    *UPDATE.lock() = found.clone();
    if let (Some((v, _)), Some(true)) = (&found, notify_user) {
        notify(&app, &tr("OpenDrime update available"), &if de() { format!("Version {v} ist da. Zu finden unter Einstellungen › Über.") } else { format!("Version {v} is out. Open Settings › About to get it.") });
    }
    Ok(json!({ "current": env!("CARGO_PKG_VERSION"), "repo": repo, "latest": found.as_ref().map(|f| f.0.clone()), "url": found.map(|f| f.1) }))
}

#[tauri::command]
fn update_info() -> Value {
    let u = UPDATE.lock().clone();
    json!({ "current": env!("CARGO_PKG_VERSION"), "repo": Config::load().update_source(), "latest": u.as_ref().map(|f| f.0.clone()), "url": u.map(|f| f.1),
            "installed": install::is_installed_copy(), "install_dir": install::install_dir().to_string_lossy(),
            "exe": std::env::current_exe().ok().and_then(|e| e.file_name().map(|n| n.to_string_lossy().to_string())).unwrap_or_default() })
}

#[tauri::command]
fn set_update_repo(repo: String) -> Res<()> {
    let r = repo.trim().trim_start_matches("https://github.com/").trim_matches('/').to_string();
    if !r.is_empty() && r.split('/').filter(|s| !s.is_empty()).count() != 2 {
        return Err("Use the form owner/repository.".into());
    }
    let mut c = Config::load();
    c.update_repo = r;
    c.save().map_err(ae)
}

#[tauri::command]
fn open_release(url: String) -> Res<()> {
    if !url.starts_with("https://github.com/") {
        return Err("not a GitHub release page".into());
    }
    open_url(&url);
    Ok(())
}

/// A Windows notification (toast).
pub fn notify(app: &AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        warn!("notification: {e}");
    }
}

/// Path below the sync root, as used by entry_for ("Drive\\a\\b.txt").
fn rel_of(path: &std::path::Path) -> Res<String> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    let p = path.to_string_lossy().trim_end_matches('\\').to_string();
    let r = root.to_string_lossy().to_string();
    if p.len() <= r.len() + 1 || !p[..r.len()].eq_ignore_ascii_case(&r) {
        return Err(tr("This item is not in the OpenDrime folder."));
    }
    Ok(p[r.len() + 1..].to_string())
}

async fn share_link_for(app: &AppHandle, rel: &str) -> Res<String> {
    let (id, vault, p) = entry_for(rel)?;
    if vault {
        return Err(tr("Vault files are end-to-end encrypted and can't be shared by link."));
    }
    let link = runner::client(120).map_err(ae)?.shareable_link(id).await.map_err(|e| {
        if format!("{e:#}").contains("required scope") {
            tr("OpenDrime needs your permission to create share links. Sign in again under Settings › Account (one time).")
        } else {
            ae(e)
        }
    })?;
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard().write_text(link.clone()).map_err(e2s)?;
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    notify(app, &tr("Drime link copied"), &format!("{name}\n{link}"));
    Ok(link)
}

/// Search Drime (Drive via the API, Vault in the local decrypted index).
#[tauri::command]
async fn search_drime(st: State<'_, AppState>, query: String) -> Res<Vec<Value>> {
    use drime_od::engine::{Area, Id};
    let q = query.trim().to_string();
    if q.chars().count() < 2 {
        return Ok(vec![]);
    }
    let c = runner::client(120).map_err(ae)?;
    let found = c.search(&q, 40).await.map_err(ae)?;
    let sess = st.session.lock().await;
    let idx = sess.as_ref().map(|s| s.engine.index.lock());
    let mut out: Vec<Value> = found
        .into_iter()
        .map(|e| {
            let rel = idx.as_ref().and_then(|i| i.nodes.get(&Id { area: Area::Drive, id: e.id })).map(|n| n.rel.to_string_lossy().to_string());
            json!({ "id": e.id, "name": e.name, "folder": e.is_folder(), "size": e.file_size, "updated": e.updated_at, "rel": rel, "vault": false })
        })
        .collect();
    if let Some(i) = idx.as_ref() {
        let ql = q.to_lowercase();
        let mut v: Vec<Value> = i
            .nodes
            .iter()
            .filter(|(id, n)| id.area == Area::Vault && n.name.to_lowercase().contains(&ql))
            .take(20)
            .map(|(id, n)| json!({ "id": id.id, "name": n.name, "folder": n.entry.is_folder(), "size": n.size, "updated": n.entry.updated_at, "rel": n.rel.to_string_lossy(), "vault": true }))
            .collect();
        out.append(&mut v);
    }
    Ok(out)
}

/// Open a synced file or folder (files download on demand).
#[tauri::command]
fn open_item(rel: String) -> Res<()> {
    let root = runner::normalize_root(&Config::load().root).map_err(ae)?;
    let p = root.join(&rel);
    if !p.starts_with(&root) || !p.exists() {
        return Err("Not found in the OpenDrime folder.".into());
    }
    std::process::Command::new("explorer").arg(&p).spawn().map_err(e2s)?;
    Ok(())
}

#[tauri::command]
fn open_on_web(id: i64) {
    open_url(&format!("https://app.drime.cloud/drive/open/{id}"));
}

/// Copy the share link of a synced item (popup / Explorer).
#[tauri::command]
async fn copy_link(app: AppHandle, rel: String) -> Res<String> {
    share_link_for(&app, &rel).await
}

/// "--share <path>", "--web <path>", "--versions <path>" from the Explorer menu.
fn handle_shell_args(app: &AppHandle, args: &[String]) -> bool {
    // maintenance (hidden): `OpenDrime.exe --folder-state <mode> <path>` runs a Cloud Files state
    // change on a folder inside the sync provider (other processes may not); result in the log
    if let Some(i) = args.iter().position(|a| a == "--folder-state") {
        if let (Some(mode), Some(path)) = (args.get(i + 1), args.get(i + 2)) {
            let r = cf::folder_state_op(std::path::Path::new(path), mode);
            info!("folder-state {mode} {path}: {r:?}");
        }
        return true;
    }
    let Some(i) = args.iter().position(|a| a == "--share" || a == "--web" || a == "--versions") else { return false };
    info!("explorer command: {:?}", &args[i..]);
    let Some(path) = args.get(i + 1).cloned() else { return true };
    let verb = args[i].clone();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let r: Res<()> = async {
            let rel = rel_of(std::path::Path::new(&path))?;
            match verb.as_str() {
                "--share" => share_link_for(&app, &rel).await.map(|_| ()),
                "--web" => {
                    if rel.eq_ignore_ascii_case("Drive") {
                        open_url("https://app.drime.cloud/drive");
                        return Ok(());
                    }
                    let (id, vault, _) = entry_for(&rel)?;
                    open_url(&if vault { "https://app.drime.cloud/vault".to_string() } else { format!("https://app.drime.cloud/drive/open/{id}") });
                    Ok(())
                }
                _ => open_versions(app.clone(), rel).await,
            }
        }
        .await;
        match r {
            Ok(()) => info!("explorer {verb} {path}: done"),
            Err(e) => {
                warn!("explorer {verb} {path}: {e}");
                notify(&app, "OpenDrime", &e);
            }
        }
    });
    true
}

/// Turns engine events into a few useful notifications (rate-limited, never one per file).
#[derive(Default)]
struct Notifier {
    last_issue: Option<Instant>,
    held_issues: usize,
    storage_warned: bool,
    enabled: Option<(bool, Instant)>,
}

impl Notifier {
    fn on_event(&mut self, app: &AppHandle, ev: &Event) {
        if !matches!(ev, Event::Issue { .. } | Event::Activity { .. } | Event::Stats { .. }) {
            return;
        }
        let fresh = self.enabled.is_some_and(|(_, t)| t.elapsed() < std::time::Duration::from_secs(30));
        if !fresh {
            self.enabled = Some((Config::load().notifications, Instant::now()));
        }
        if !self.enabled.map(|(e, _)| e).unwrap_or(true) {
            return;
        }
        match ev {
            Event::Issue { issue } => {
                if self.last_issue.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(60)) {
                    self.held_issues += 1;
                    return;
                }
                let more = std::mem::take(&mut self.held_issues);
                let place = issue.path.rsplit('\\').next().unwrap_or("");
                let body = if more > 0 { format!("{}\n(and {more} more)", issue.message) } else { issue.message.clone() };
                notify(app, &if place.is_empty() { tr("OpenDrime needs attention") } else { place.to_string() }, &body);
                self.last_issue = Some(Instant::now());
            }
            // only a single big upload is worth a toast: not one per file of a batch, not test data
            Event::Activity { activity: a }
                if a.done
                    && a.error.is_none()
                    && a.total >= 500 * 1024 * 1024
                    && matches!(a.kind, drime_od::events::Kind::Upload)
                    && !a.path.contains("_drime-od-")
                    && PENDING.load(Ordering::Relaxed) <= 1 =>
            {
                let name = a.path.rsplit('\\').next().unwrap_or(&a.path);
                notify(app, &tr("Upload finished"), &if de() { format!("{name} ({:.0} MB) ist auf Drime", a.total as f64 / 1e6) } else { format!("{name} ({:.0} MB) is on Drime", a.total as f64 / 1e6) });
            }
            Event::Stats { account_used, account_total, .. } if *account_total > 0 && !self.storage_warned => {
                let pct = *account_used as f64 / *account_total as f64;
                if pct >= 0.9 {
                    self.storage_warned = true;
                    notify(app, &tr("Drime storage almost full"), &if de() { format!("{:.0} % deines Speichers sind belegt. Gib auf drime.cloud oder im Papierkorb Platz frei.", pct * 100.0) } else { format!("{:.0}% of your storage is used. Free up space on drime.cloud or in the trash.", pct * 100.0) });
                }
            }
            _ => {}
        }
    }
}

/// Notify when a backup folder runs into problems (checked once a minute).
fn watch_backups(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut bad: std::collections::HashSet<String> = Default::default();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            for j in drime_od::backup::status() {
                if j.state == "error" {
                    if bad.insert(j.path.clone()) && Config::load().notifications {
                        let title = if de() { format!("Sicherung von {} braucht Aufmerksamkeit", j.name) } else { format!("Backup of {} needs attention", j.name) };
                        notify(&app, &title, &j.last_error.clone().unwrap_or_else(|| tr("Some files could not be backed up.")));
                    }
                } else {
                    bad.remove(&j.path);
                }
            }
        }
    });
}

// ------------------------------------------------------------------ conflicts

/// "report (local conflict 2).docx" -> "report.docx"
fn conflict_original(name: &str) -> Option<String> {
    let i = name.find(" (local conflict")?;
    let rest = &name[i + 1..];
    let close = rest.find(')')?;
    Some(format!("{}{}", &name[..i], &rest[close + 1..]))
}

/// Every "(local conflict)" copy next to its original, in all synced areas.
#[tauri::command]
async fn list_conflicts(st: State<'_, AppState>) -> Res<Vec<Value>> {
    let sess = st.session.lock().await;
    let Some(s) = sess.as_ref() else { return Ok(vec![]) };
    let mut out = vec![];
    for e in s.engines() {
        let idx = e.index.lock();
        for n in idx.nodes.values() {
            if n.entry.is_folder() {
                continue;
            }
            let Some(orig) = conflict_original(&n.name) else { continue };
            let copy = e.root.join(&n.rel);
            let original = copy.with_file_name(&orig);
            let o = idx.nodes.values().find(|x| x.rel == n.rel.with_file_name(&orig));
            out.push(json!({
                "copy": copy.to_string_lossy(), "original": original.to_string_lossy(),
                "name": orig, "folder": n.rel.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
                "copy_size": n.size, "copy_updated": n.entry.updated_at,
                "original_size": o.map(|x| x.size), "original_updated": o.and_then(|x| x.entry.updated_at.clone()),
                "text": is_texty(&orig),
            }));
        }
    }
    Ok(out)
}

fn is_texty(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "txt" | "md" | "csv" | "json" | "xml" | "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf" | "log" | "html" | "css" | "js" | "ts" | "py" | "rs" | "c" | "h" | "cpp" | "cs" | "java" | "go" | "sh" | "ps1" | "bat" | "sql" | "tex" | "srt")
}

fn inside_sync_root(p: &std::path::Path) -> Res<()> {
    drime_od::engine::engine_for(p).map(|_| ()).ok_or_else(|| "Not in an OpenDrime folder.".to_string())
}

/// Both versions as text, for comparing (reading downloads online-only files).
#[tauri::command]
async fn conflict_texts(copy: String, original: String) -> Res<Value> {
    let (c, o) = (PathBuf::from(&copy), PathBuf::from(&original));
    inside_sync_root(&c)?;
    inside_sync_root(&o)?;
    tauri::async_runtime::spawn_blocking(move || -> Res<Value> {
        let read = |p: &std::path::Path| -> Res<Option<String>> {
            match std::fs::metadata(p) {
                Err(_) => Ok(None),
                Ok(m) if m.len() > 512 * 1024 => Err("Too large to compare here; open both files instead.".into()),
                Ok(_) => Ok(Some(String::from_utf8_lossy(&std::fs::read(p).map_err(e2s)?).to_string())),
            }
        };
        Ok(json!({ "copy": read(&c)?, "original": read(&o)? }))
    })
    .await
    .map_err(e2s)?
}

/// keep "mine" (the copy becomes the next version of the original), "theirs" (drop the copy),
/// or "both" (rename the copy so it is no longer a conflict).
#[tauri::command]
async fn resolve_conflict(copy: String, original: String, keep: String) -> Res<String> {
    let (c, o) = (PathBuf::from(&copy), PathBuf::from(&original));
    inside_sync_root(&c)?;
    inside_sync_root(&o)?;
    tauri::async_runtime::spawn_blocking(move || -> Res<String> {
        match keep.as_str() {
            "mine" => {
                let data = std::fs::read(&c).map_err(e2s)?;
                std::fs::write(&o, &data).map_err(e2s)?; // next version of the same Drime file
                std::fs::remove_file(&c).map_err(e2s)?; // the copy goes to the Drime trash
                Ok("Your version is now the file; the previous one stays in its version history.".into())
            }
            "theirs" => {
                std::fs::remove_file(&c).map_err(e2s)?;
                Ok("The conflict copy went to the Drime trash.".into())
            }
            "both" => {
                let stem = o.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                let ext = o.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
                let mut i = 2;
                let target = loop {
                    let t = o.with_file_name(format!("{stem} ({i}){ext}"));
                    if !t.exists() {
                        break t;
                    }
                    i += 1;
                };
                std::fs::rename(&c, &target).map_err(e2s)?;
                Ok(format!("Kept both; the copy is now {}.", target.file_name().unwrap_or_default().to_string_lossy()))
            }
            _ => Err("unknown choice".into()),
        }
    })
    .await
    .map_err(e2s)?
}

// ------------------------------------------------------------------ status

/// Current upload/download speed in bytes/s, sampled every 2 s.
static RATES: parking_lot::Mutex<(f64, f64)> = parking_lot::Mutex::new((0.0, 0.0));
static PENDING: AtomicU64 = AtomicU64::new(0);

fn fmt_rate(bps: f64) -> String {
    // bits, like a line speed: 26.5 MB/s shows as "212 Mbit/s"
    let mbit = bps * 8.0 / 1e6;
    if mbit >= 10.0 { format!("{mbit:.0} Mbit/s") } else if mbit >= 0.1 { format!("{mbit:.1} Mbit/s") } else if bps >= 1.0 { format!("{:.0} kbit/s", bps * 8.0 / 1e3) } else { "0".into() }
}

/// Speed sampling + a live tray tooltip ("up to date · ↑ 2.1 MB/s ↓ 0 · 3 waiting").
fn watch_rates(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut last = drime_od::netpolicy::totals();
        let mut t = Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let now = drime_od::netpolicy::totals();
            let dt = t.elapsed().as_secs_f64().max(0.1);
            let rates = ((now.0 - last.0) as f64 / dt, (now.1 - last.1) as f64 / dt);
            *RATES.lock() = rates;
            last = now;
            t = Instant::now();
            let st = app.state::<AppState>();
            let (status, pending) = match st.session.lock().await.as_ref() {
                Some(s) => (Some(s.engine.bus.status()), s.engines().iter().map(|e| e.pending_count()).sum::<usize>()),
                None => (None, 0),
            };
            PENDING.store(pending as u64, Ordering::Relaxed);
            // the popup shows the real backlog (not only the files in flight) and the measured speed
            let _ = app.emit("queue", json!({ "pending": pending, "up_bps": rates.0, "down_bps": rates.1 }));
            let state = match &status {
                Some(Status::UpToDate) => tr("up to date"),
                Some(Status::Syncing) | Some(Status::Starting) => tr("syncing"),
                Some(Status::Paused) => drime_od::netpolicy::auto_paused().map(|r| format!("{} ({})", tr("paused"), tr(r))).unwrap_or_else(|| tr("paused")),
                Some(Status::Offline(_)) => tr("offline"),
                Some(Status::Error(m)) => m.chars().take(40).collect(),
                None => tr("signed out"),
            };
            let mut tip = format!("OpenDrime · {state}");
            if rates.0 > 1e3 || rates.1 > 1e3 {
                tip += &format!("\n↑ {}  ↓ {}", fmt_rate(rates.0), fmt_rate(rates.1));
            }
            if pending > 0 {
                tip += &if de() { format!("\n{pending} warten auf Upload") } else { format!("\n{pending} waiting to upload") };
            }
            if let Some(t) = app.tray_by_id("main") {
                let _ = t.set_tooltip(Some(tip.chars().take(120).collect::<String>()));
            }
        }
    });
}

/// Everything for the Status page in one call.
#[tauri::command]
async fn status_info(st: State<'_, AppState>) -> Res<Value> {
    let (up, down) = *RATES.lock();
    let sess = st.session.lock().await;
    let (status, transfers, issues, stats) = match sess.as_ref() {
        Some(s) => {
            let active: Vec<Value> = s.engines().iter().flat_map(|e| e.bus.recent()).filter(|a| !a.done).take(12).map(|a| json!(a)).collect();
            let issues: Vec<Value> = s.engines().iter().flat_map(|e| e.bus.issues()).take(5).map(|i| json!(i)).collect();
            let (local, total, _) = *s.engine.storage.lock();
            let (used, plan) = *s.engine.account.lock();
            (json!(s.engine.bus.status()), active, issues, json!({ "local_bytes": local, "synced_bytes": total, "account_used": used, "account_total": plan, "files": s.engine.index.lock().nodes.len() }))
        }
        None => (json!({ "state": "signed_out" }), vec![], vec![], json!({})),
    };
    drop(sess);
    let (ul, dl) = drime_od::netpolicy::limits();
    let backups = drime_od::backup::status();
    Ok(json!({
        "status": status,
        "up_bps": up, "down_bps": down,
        "up_limit": ul, "down_limit": dl,
        "auto_paused": drime_od::netpolicy::auto_paused(),
        "pending": PENDING.load(Ordering::Relaxed),
        "transfers": transfers,
        "issues": issues,
        "stats": stats,
        "backups": backups,
        "restore": drime_od::restore::status(),
        "last_sync": st.last_sync.load(Ordering::Relaxed),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

// ------------------------------------------------------------------ main

struct TrayMenu {
    pause: MenuItem<tauri::Wry>,
    open: MenuItem<tauri::Wry>,
    settings: MenuItem<tauri::Wry>,
    quit: MenuItem<tauri::Wry>,
}

fn main() {
    let log_dir = auth::data_dir().ok();
    let filter = tracing_subscriber::EnvFilter::try_from_env("DRIME_OD_LOG").unwrap_or_else(|_| "drime_od=info,drime_od_app=info".into());
    // kept to about 20 MB (+ one older file of the same size)
    match log_dir.and_then(|d| drime_od::logfile::RotatingLog::open(&d.join("drime-od.log"), drime_od::logfile::LIMIT).ok()) {
        Some(f) => tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(std::sync::Mutex::new(f)).init(),
        None => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
    let hidden = std::env::args().any(|a| a == "--hidden");
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--install") {
        match install::install() {
            Ok(exe) => {
                info!("installed to {}", exe.display());
                let _ = std::process::Command::new(&exe).spawn();
                if !args.iter().any(|a| a == "--quiet") {
                    message_box(&if de() {
                        format!("OpenDrime ist installiert.\n\nDu findest es im Startmenü und im Infobereich. Es startet mit Windows; das lässt sich in den Einstellungen ändern.\n\n{}", exe.display())
                    } else {
                        format!("OpenDrime is installed.\n\nYou'll find it in the Start menu and in the tray. It starts with Windows; you can change that in Settings.\n\n{}", exe.display())
                    });
                }
            }
            Err(e) => message_box(&format!("OpenDrime could not be installed:\n{e:#}")),
        }
        return;
    }
    if args.iter().any(|a| a == "--uninstall" || a == "--uninstall-cleanup") {
        // remove what OpenDrime added to Windows for this user; synced files stay where they are
        let _ = std::process::Command::new("taskkill").args(["/IM", "OpenDrime.exe", "/F"]).output();
        shellmenu::uninstall();
        let _ = install::set_run(None);
        let cfg = Config::load();
        if let Ok(root) = runner::normalize_root(&cfg.root) {
            let _ = cf::unregister(&root);
        }
        for w in cfg.workspaces.iter().filter(|w| w.enabled) {
            if let Ok(r) = runner::normalize_root(&cfg.workspace_root(&w.name)) {
                let _ = cf::unregister(&r);
            }
        }
        if args.iter().any(|a| a == "--uninstall") {
            let r = install::uninstall_files();
            if !args.iter().any(|a| a == "--quiet") {
                message_box(&match r {
                    Ok(()) => format!("OpenDrime was removed.\n\nYour files stay in {}. Files that were online-only are still on Drime.", cfg.root.display()),
                    Err(e) => format!("OpenDrime was removed, but some files could not be deleted:\n{e:#}"),
                });
            }
        }
        return;
    }
    drime_od::cf::disable_power_throttling();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if handle_shell_args(app, &args) {
                return;
            }
            if let Some(i) = args.iter().position(|a| a == "--settings") {
                show_settings(app, args.get(i + 1).filter(|s| !s.starts_with('-')).cloned());
            } else if args.iter().any(|a| a == "--login") {
                show_login(app);
            } else if auth::load_tokens().is_ok() {
                show_popup_at(app, None);
            } else {
                show_login(app);
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            get_state, sign_in, finish_onboarding, cancel_sign_in, sign_out, unlock_vault, lock_vault, set_paused, refresh_now,
            clear_issues, open_folder, reveal, open_web, open_settings, show_login_cmd, hide_popup, quit,
            list_drive_folders, storage_check_state, protected_list, protected_add, protected_remove, pick_folder, save_config, list_keep_folders, set_keep, free_up,
            storage_breakdown, versions, version_save, version_restore, version_delete, open_versions,
            trash_list, trash_restore, trash_delete, vault_trash_list, vault_trash_restore, allow_delete, undo_delete, accept_missing,
            backup_status, backup_add, backup_remove, backup_pause, backup_run_now, backup_set_exclusions, backup_set_interval, backup_open, backup_verify,
            backup_remote_list, backup_inventory, backup_pick_target, backup_restore, backup_restore_status, backup_add_path, backup_presets, copy_link, reauth, set_language, list_workspaces, status_info, list_conflicts, conflict_texts, resolve_conflict, check_updates, update_info, set_update_repo, open_release, history, cleanup_report, trash_entries, search_drime, open_item, open_on_web
        ])
        .setup(move |app| {
            let h = app.handle().clone();
            let open = MenuItem::with_id(app, "open", tr("Open OpenDrime folder"), true, None::<&str>)?;
            let pause = MenuItem::with_id(app, "pause", tr("Pause syncing"), true, None::<&str>)?;
            let settings = MenuItem::with_id(app, "settings", tr("Settings…"), true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", tr("Quit OpenDrime"), true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &pause, &PredefinedMenuItem::separator(app)?, &settings, &quit_i])?;
            app.manage(TrayMenu { pause: pause.clone(), open: open.clone(), settings: settings.clone(), quit: quit_i.clone() });
            TrayIconBuilder::with_id("main")
                .icon(Image::from_bytes(include_bytes!("../icons/tray-sync.png"))?)
                .tooltip("OpenDrime")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "open" => {
                        let _ = open_folder(None);
                    }
                    "pause" => {
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let paused = matches!(Config::load().paused, true);
                            let st = app.state::<AppState>();
                            let _ = set_paused(app.clone(), st, !paused).await;
                            let _ = app.emit("state-changed", ());
                        });
                    }
                    "settings" => show_settings(app, None),
                    "quit" => {
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move { quit(app).await });
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } = ev {
                        let app = tray.app_handle();
                        let scale = app.get_webview_window("popup").and_then(|w| w.scale_factor().ok()).unwrap_or(1.0);
                        let p = rect.position.to_physical::<f64>(scale);
                        let s = rect.size.to_physical::<f64>(scale);
                        toggle_popup(app, Some((p.x, p.y, s.width, s.height)));
                    }
                })
                .build(app)?;
            popup(&h); // pre-create so the first click is instant
            if let (Ok(exe), Ok(root)) = (std::env::current_exe(), runner::normalize_root(&Config::load().root)) {
                if let Err(e) = shellmenu::install(&exe, &root.join("Drive"), tr) {
                    warn!("Explorer menu: {e:#}");
                }
            }
            let started_for_shell = handle_shell_args(&h, &std::env::args().collect::<Vec<_>>());
            watch_backups(h.clone());
            watch_rates(h.clone());
            // update check: shortly after start, then daily
            let h3 = h.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(90)).await;
                loop {
                    if !Config::load().update_repo.is_empty() {
                        if let Err(e) = check_updates(h3.clone(), Some(true)).await {
                            warn!("update check: {e}");
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
                }
            });

            if auth::load_tokens().is_ok() {
                let h2 = h.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = start_session(&h2).await {
                        error!("start: {e:#}");
                        set_tray(&h2, &Status::Error(format!("{e:#}")));
                    }
                });
                if !hidden && !started_for_shell {
                    show_popup_at(&h, None);
                }
            } else {
                set_tray(&h, &Status::Offline("signed out".into()));
                show_login(&h);
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building OpenDrime");

    app.run(|_app, ev| {
        if let RunEvent::ExitRequested { api, code: None, .. } = ev {
            api.prevent_exit(); // stay in the tray when the last window closes
        }
    });
}
