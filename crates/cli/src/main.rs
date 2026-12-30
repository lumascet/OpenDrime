use drime_od::{api, auth, cf, config, crypto, runner, selftest};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tracing::{info, warn};

#[derive(Parser)]
#[command(name = "drime-od", version, about = "On-demand Drime sync for Windows (Cloud Files placeholders), including the encrypted Vault")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sign in to Drime in the browser (OAuth, your password never touches drime-od)
    Login,
    /// Forget the stored Drime tokens
    Logout,
    /// Show the signed-in account and vaults
    Whoami,
    /// Unlock a vault with its Vault Pass and keep the derived keys (DPAPI-protected) for `run`
    VaultUnlock {
        /// vault id (default: the first vault)
        #[arg(long)]
        vault: Option<i64>,
    },
    /// Forget the stored vault keys; the Vault folder disappears on the next `run`
    VaultLock,
    /// Run the sync client
    Run {
        /// sync root folder (default from config.json: %USERPROFILE%\DrimeOD)
        #[arg(long)]
        root: Option<PathBuf>,
        /// seconds between remote refreshes
        #[arg(long)]
        interval: Option<u64>,
        /// max Drime API requests per minute for this client (the account limit is shared with other clients)
        #[arg(long)]
        rate: Option<usize>,
    },
    /// Keep files on this device (hydrate, recursive for folders)
    Pin { path: PathBuf },
    /// Free up space (dehydrate, recursive for folders)
    Free { path: PathBuf },
    /// Folder backups to Drime's Backups area (one-way)
    #[command(subcommand)]
    Backup(BackupOp),
    /// Update the Explorer registration in place with this name (refreshes a stale label)
    #[command(hide = true)]
    Relabel {
        name: String,
        #[arg(long, default_value_os_t = default_root())]
        root: PathBuf,
    },
    /// Remove the sync root registration (files that were downloaded stay)
    Unregister {
        #[arg(long, default_value_os_t = default_root())]
        root: PathBuf,
    },
    /// POST JSON to an API path and print the response (diagnostics for read-only endpoints)
    #[command(hide = true)]
    ProbePost { path: String, body: String },
    /// GET an API path and print the JSON shape (keys/types, values redacted); --values prints the first item
    #[command(hide = true)]
    Probe {
        path: String,
        /// query parameters as key=value
        #[arg(short, long)]
        query: Vec<String>,
        #[arg(long)]
        values: bool,
        /// print the whole response as JSON
        #[arg(long)]
        raw: bool,
    },
    /// Check that every Vault file can be read from Drime's storage (changes nothing; resumable)
    StorageCheck {
        /// files per second
        #[arg(long, default_value_t = 1.0)]
        rate: f64,
        /// in random order (a sample says something about all files)
        #[arg(long)]
        random: bool,
        /// check at most this many files now
        #[arg(long)]
        limit: Option<usize>,
        /// only show the results so far
        #[arg(long)]
        show: bool,
    },
    /// Confirm that items missing from Drime's list are really gone (see the message in OpenDrime)
    AcceptMissing,
    /// Change things on Drime directly (as another device would) — for tests
    #[command(hide = true)]
    Remote {
        #[command(subcommand)]
        op: RemoteOp,
    },
    /// Measure raw API throughput (uploads to Drive/_drime-od-bench, then trashes it)
    #[command(hide = true)]
    Bench {
        /// big file size in MiB (0 = skip)
        #[arg(long, default_value_t = 200)]
        mib: u64,
        /// part size in MiB for multipart uploads
        #[arg(long, default_value_t = 5)]
        part: u64,
        /// parallel part uploads
        #[arg(long, default_value_t = 12)]
        up: usize,
        /// parallel range downloads
        #[arg(long, default_value_t = 6)]
        down: usize,
        /// range window in MiB
        #[arg(long, default_value_t = 4)]
        window: u64,
        /// number of small files (0 = skip)
        #[arg(long, default_value_t = 0)]
        small: usize,
        /// small file size in KiB
        #[arg(long, default_value_t = 64)]
        small_kib: usize,
        /// parallel small-file transfers
        #[arg(long, default_value_t = 8)]
        small_par: usize,
        /// big files transferred at the same time (aggregate throughput)
        #[arg(long, default_value_t = 1)]
        files: usize,
    },
    /// Test the Cloud Files layer with a temporary sync root and a fake provider (no network)
    #[command(hide = true)]
    Selftest,
}

#[derive(Subcommand)]
enum BackupOp {
    /// back up a folder
    Add { path: PathBuf, #[arg(long)] name: Option<String>, #[arg(long)] encrypted: bool, #[arg(long)] vault_dest: Option<String> },
    /// stop backing up a folder (its copy on Drime stays)
    Remove { path: PathBuf },
    /// list backups and their state
    List,
    /// run every backup once now
    Run,
    /// download a sample of backed-up files and compare them with the originals
    Verify { path: PathBuf },
    /// list the backups on Drime (all devices)
    Remote,
    /// restore a backup (or parts: --only a/b) into a folder
    Restore { backup: i64, target: PathBuf, #[arg(long)] only: Vec<String> },
}

#[derive(Subcommand)]
enum RemoteOp {
    /// list a folder: `name<TAB>type<TAB>size<TAB>id`
    Ls { path: String },
    Mkdir { path: String },
    /// upload a local file to a drive path (parent must exist)
    Put { local: PathBuf, path: String },
    /// download a drive file to a local path
    Get { path: String, local: PathBuf },
    Rename { path: String, name: String },
    /// move to another folder ("" = root)
    Mv { path: String, dest: String },
    /// move to the Drime trash
    Rm { path: String },
    /// replace a file's content in place (a new version of the same entry, like another device saving it)
    Replace { local: PathBuf, path: String },
    /// list a file's older versions: `version id<TAB>size<TAB>created`
    Versions { path: String },
    /// the 100 most recently trashed items: `name<TAB>size<TAB>id`
    Trash,
    /// search the Drive: `name<TAB>type<TAB>size<TAB>id`
    Search { query: String },
    /// share link of a drive path (created if needed); --delete removes it
    Link { path: String, #[arg(long)] delete: bool },
    /// restore a trashed entry by id
    Restore { id: i64 },
    /// Vault: list everything below a decrypted path, recursively: `path<TAB>type<TAB>plain size<TAB>id`
    Vls { path: String },
    /// Upload a file into a Vault folder (its entry id, see vls), like the app does; tests only
    Vput { local: String, folder: i64 },
    /// Vault: download + decrypt a file to a local path
    Vget { path: String, local: PathBuf },
    /// Vault: compare one-request uploads with the multipart flow in Vault/_drime-od-tests
    /// (n small files each way, verified by decrypting them back; everything is trashed after)
    /// Vault: delete and restore test files (in a test folder, deleted after)
    Vtrashtest,
    /// Vault: delete one test folder below _drime-od-tests
    Vrm { path: String },
    /// Vault: does registering the same stored object twice make two files? (test folder, trashed after)
    Vreplay,
    /// Vault: small-file upload benchmark in Vault/_drime-od-tests (trashed after).
    /// Configs: flow:parallel:rate[:paced], e.g. multipart:32:4000 single:32:8000:paced
    Vbench { configs: Vec<String>, #[arg(long, default_value_t = 600)] n: usize, #[arg(long, default_value_t = 20_000)] size: usize },
    Vprobe { #[arg(default_value_t = 40)] n: usize, #[arg(long, default_value_t = 16)] par: usize },
    /// Diagnostics (read-only): byte range through the download manifest
    Mrange { path: String, a: u64, b: u64 },
    /// Diagnostics (read-only): resolve the storage URL and fetch the file via ranges, save to local
    Viastorage { path: String, local: PathBuf },
}

fn default_root() -> PathBuf {
    PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join("DrimeOD")
}

use runner::{client, load_vault};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("DRIME_OD_LOG").unwrap_or_else(|_| "drime_od=info".into()))
        .with_target(false)
        .init();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Login => {
            let t = auth::login().await?;
            auth::save_tokens(&t)?;
            let me = client(60)?.me().await?;
            let u = me.get("user").unwrap_or(&me);
            println!("Signed in as {} (user {}).", u["email"].as_str().unwrap_or("?"), u["id"]);
        }
        Cmd::Logout => {
            auth::remove("tokens.bin")?;
            println!("Signed out.");
        }
        Cmd::StorageCheck { rate, random, limit, show } => {
            use drime_od::verify;
            let done = verify::load(&verify::results_file()?);
            if show {
                let mut n: std::collections::BTreeMap<&str, usize> = Default::default();
                for c in done.values() {
                    *n.entry(c.result.as_str()).or_default() += 1;
                }
                println!("{n:?}");
                return Ok(());
            }
            let c = client(4000)?;
            let v = load_vault().ok_or_else(|| anyhow!("vault keys not stored: run `drime-od vault-unlock`"))?;
            let mut todo = verify::todo(c.vault_index(v.id).await?, &done);
            // newest first: what was uploaded last has been checked least
            if random {
                todo.sort_by_cached_key(|_| rand::random::<u64>());
            } else {
                todo.sort_by_key(|e| std::cmp::Reverse(e.id));
            }
            println!("{} files to check ({} done before)", todo.len(), done.len());
            todo.truncate(limit.unwrap_or(usize::MAX));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let t = std::time::Instant::now();
            verify::run(&c, todo, rate, stop, |p, msg| {
                println!("{:.0} s: {}/{} checked, missing {}, wrong size {}, errors {} {msg}", t.elapsed().as_secs_f64(), p.checked, p.total, p.missing, p.wrong_size, p.errors);
            })
            .await?;
        }
        Cmd::AcceptMissing => {
            // the app goes by the file's time: set it, since rewriting an empty file doesn't change it
            let f = std::fs::File::create(auth::data_dir()?.join("accept-missing"))?;
            f.set_modified(std::time::SystemTime::now())?;
            println!("If OpenDrime has reported missing items, it accepts exactly those at its next refresh. This is valid for 30 minutes and not for a later report.");
        }
        Cmd::Whoami => {
            let c = client(60)?;
            let me = c.me().await?;
            let u = me.get("user").unwrap_or(&me);
            println!("user {} <{}>", u["id"], u["email"].as_str().unwrap_or("?"));
            for v in c.vaults().await.unwrap_or_default() {
                println!("vault {} {:?} (salt: {}, check: {})", v.id, v.name.unwrap_or_default(), v.salt.is_some(), v.check.is_some());
            }
            println!("vault keys stored: {}", load_vault().is_some());
        }
        Cmd::VaultUnlock { vault } => {
            let c = client(60)?;
            let vaults = c.vaults().await?;
            let v = match vault {
                Some(id) => vaults.into_iter().find(|v| v.id == id).ok_or_else(|| anyhow!("no vault {id}"))?,
                None => vaults.into_iter().next().ok_or_else(|| anyhow!("this account has no vault"))?,
            };
            let check = v.check.clone().ok_or_else(|| anyhow!("vault {} has no password check value", v.id))?;
            let salt = match &v.salt {
                Some(s) => Some(base64::Engine::decode(&base64::engine::general_purpose::STANDARD, s).context("vault salt")?),
                None => None,
            };
            let pw = rpassword::prompt_password(format!("Vault Pass for {:?}: ", v.name.clone().unwrap_or_default()))?;
            println!("Deriving keys (scrypt)...");
            let keys = crypto::VaultKeys::derive(&pw, salt.as_deref())?;
            drop(pw);
            if !keys.verify_check(&check) {
                bail!("wrong Vault Pass");
            }
            runner::store_vault(v.id, &keys)?;
            println!("Vault {} unlocked; keys stored for this Windows user (DPAPI). `drime-od vault-lock` removes them.", v.id);
        }
        Cmd::VaultLock => {
            auth::remove("vault.bin")?;
            println!("Vault keys removed.");
        }
        Cmd::Pin { path } => {
            cf::set_pin(&path, Some(true), path.is_dir())?;
            if path.is_dir() {
                for e in walk(&path) {
                    if e.is_file() {
                        if let Err(err) = cf::hydrate(&e) {
                            warn!("{err:#}");
                        }
                    }
                }
            } else {
                cf::hydrate(&path)?;
            }
            println!("Pinned {}", path.display());
        }
        Cmd::Free { path } => {
            cf::set_pin(&path, Some(false), path.is_dir())?;
            let files: Vec<PathBuf> = if path.is_dir() { walk(&path).into_iter().filter(|p| p.is_file()).collect() } else { vec![path.clone()] };
            for f in files {
                if let Err(err) = cf::dehydrate(&f) {
                    warn!("{err:#}");
                }
            }
            println!("Freed {}", path.display());
        }
        Cmd::Backup(op) => match op {
            BackupOp::Add { path, name, encrypted, vault_dest } => {
                let n = drime_od::backup::add_with(&path, name, encrypted)?;
                if let Some(d) = vault_dest {
                    let mut c = config::Config::load();
                    if let Some(j) = c.backups.iter_mut().find(|j| j.name == n) {
                        j.vault_dest = Some(d);
                    }
                    c.save()?;
                }
                println!("backing up {} as {n:?}", path.display());
            }
            BackupOp::Remove { path } => drime_od::backup::remove(&client(600)?, &path).await?,
            BackupOp::List => println!("{}", serde_json::to_string_pretty(&drime_od::backup::status())?),
            BackupOp::Verify { path } => println!("{}", serde_json::to_string_pretty(&drime_od::backup::verify(&client(600)?, &path).await?)?),
            BackupOp::Remote => println!("{}", serde_json::to_string_pretty(&drime_od::restore::remote_backups(&client(600)?).await?)?),
            BackupOp::Restore { backup, target, only } => {
                let r = drime_od::restore::restore(std::sync::Arc::new(client(1500)?), backup, only, target).await?;
                println!("{}", serde_json::to_string_pretty(&r)?);
            }
            BackupOp::Run => {
                drime_od::backup::run_once(std::sync::Arc::new(client(1500)?)).await?;
                println!("{}", serde_json::to_string_pretty(&drime_od::backup::status())?);
            }
        },
        Cmd::Relabel { name, root } => {
            let c = client(60)?;
            let me = c.me().await?;
            let account = me.get("user").unwrap_or(&me)["id"].to_string();
            let root = runner::normalize_root(&root)?;
            cf::register_shell_named(&root, &account, &name)?;
            cf::refresh_shell();
            println!("registration of {} now labelled {name:?}", root.display());
        }
        Cmd::Unregister { root } => {
            cf::unregister(&root)?;
            println!("Unregistered {}", root.display());
        }
        Cmd::ProbePost { path, body } => {
            let v: serde_json::Value = serde_json::from_str(&body)?;
            match client(60)?.post_raw(&path, v).await {
                Ok(r) => println!("{}", serde_json::to_string_pretty(&first_items(&r))?),
                Err(e) => println!("ERR {}", format!("{e:#}").chars().take(400).collect::<String>()),
            }
        }
        Cmd::Probe { path, query, values, raw } => {
            let q: Vec<(String, String)> = query.iter().filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.into(), v.into()))).collect();
            let v = client(60)?.get_raw(&path, &q).await?;
            println!("{}", if raw { v.to_string() } else if values { serde_json::to_string_pretty(&first_items(&v))? } else { shape(&v, 0) });
        }
        Cmd::Remote { op } => remote(op).await?,
        Cmd::Bench { mib, part, up, down, window, small, small_kib, small_par, files } => {
            if files > 1 { bench_multi(mib, part, up, down, window, files).await? } else { bench(mib, part, up, down, window, small, small_kib, small_par).await? }
        }
        Cmd::Selftest => tokio::task::spawn_blocking(selftest::run).await??,
        Cmd::Run { root, interval, rate } => {
            let mut cfg = config::Config::load();
            if let Some(r) = root { cfg.root = r; }
            if let Some(i) = interval { cfg.interval = i; }
            if let Some(r) = rate { cfg.rate = r; }
            run(cfg).await?
        }
    }
    Ok(())
}

/// N big files uploaded together, then downloaded together (each with `down` parallel ranges).
async fn bench_multi(mib: u64, part: u64, up: usize, down: usize, window: u64, files: usize) -> Result<()> {
    use futures_util::stream::{self, StreamExt, TryStreamExt};
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let c = client(6000)?;
    c.tuning.part_size.store(part * 1024 * 1024, Ordering::Relaxed);
    c.tuning.upload_parallel.store(up, Ordering::Relaxed);
    let dir = match c.resolve("_drime-od-bench").await {
        Ok(Some(e)) => e,
        _ => c.create_folder("_drime-od-bench", None, None).await?,
    };
    let res = async {
        let datas: Vec<bytes::Bytes> = (0..files).map(|_| {
            let mut d = vec![0u8; (mib * 1024 * 1024) as usize];
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut d);
            bytes::Bytes::from(d)
        }).collect();
        let total = (mib * files as u64) as f64;
        let t = Instant::now();
        let entries: Vec<api::Entry> = stream::iter(datas.iter().enumerate().map(|(i, d)| { let (c, n, d, p) = (&c, format!("multi-{i}.bin"), d.clone(), dir.id); async move { c.upload(Some(p), &n, d).await } }))
            .buffer_unordered(files).try_collect().await?;
        let s = t.elapsed().as_secs_f64();
        println!("upload   {files} x {mib} MiB together: {s:5.1}s  {:5.0} Mbit/s", total * 8.388 / s);
        let t = Instant::now();
        let w = window * 1024 * 1024;
        let outs: Vec<Vec<u8>> = stream::iter(entries.iter().map(|e| {
            let c = &c;
            async move {
                let u = c.storage_url(&e.hash(), false).await?;
                let size = e.file_size;
                let wins: Vec<(u64, u64)> = (0..size.div_ceil(w)).map(|i| (i * w, ((i + 1) * w).min(size) - 1)).collect();
                let parts: Vec<bytes::Bytes> = stream::iter(wins.into_iter().map(|(a, b)| {
                    let u = u.clone();
                    let h = e.hash();
                    async move { match u { Some(u) => c.get_storage_range(&u, a, b).await, None => c.download(&h, Some((a, b)), false).await } }
                })).buffered(down).try_collect().await?;
                anyhow::Ok(parts.concat())
            }
        })).buffer_unordered(files).try_collect().await?;
        let s = t.elapsed().as_secs_f64();
        let mut sorted = entries.clone();
        sorted.sort_by_key(|e| e.name.clone());
        let ok = outs.iter().all(|o| datas.iter().any(|d| d.as_ref() == o.as_slice()));
        println!("download {files} x {mib} MiB together, {down} ranges x {window} MiB each: {s:5.1}s  {:5.0} Mbit/s  {}", total * 8.388 / s, if ok { "OK" } else { "MISMATCH" });
        anyhow::Ok(())
    }.await;
    c.delete(&[dir.id], false).await?;
    res
}

#[allow(clippy::too_many_arguments)]
async fn bench(mib: u64, part: u64, up: usize, down: usize, window: u64, small: usize, small_kib: usize, small_par: usize) -> Result<()> {
    use futures_util::stream::{self, StreamExt, TryStreamExt};
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let c = client(6000)?;
    c.tuning.part_size.store(part * 1024 * 1024, Ordering::Relaxed);
    c.tuning.upload_parallel.store(up, Ordering::Relaxed);
    let dir = match c.resolve("_drime-od-bench").await {
        Ok(Some(e)) => e,
        _ => c.create_folder("_drime-od-bench", None, None).await?,
    };
    let res = async {
        if mib > 0 {
            let mut data = vec![0u8; (mib * 1024 * 1024) as usize];
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut data);
            let data = bytes::Bytes::from(data);
            let t = Instant::now();
            let e = c.upload(Some(dir.id), &format!("big-{mib}.bin"), data.clone()).await?;
            let s = t.elapsed().as_secs_f64();
            println!("upload   {mib} MiB  part={part}MiB up={up}: {s:5.1}s  {:6.1} MiB/s  {:5.0} Mbit/s", mib as f64 / s, mib as f64 * 8.388 / s);
            let t = Instant::now();
            let url = c.storage_url(&e.hash(), false).await?;
            let t_url = t.elapsed().as_secs_f64();
            let w = window * 1024 * 1024;
            let size = data.len() as u64;
            let wins: Vec<(u64, u64)> = (0..size.div_ceil(w)).map(|i| (i * w, ((i + 1) * w).min(size) - 1)).collect();
            let url = url.clone();
            let got: Vec<bytes::Bytes> = stream::iter(wins.into_iter().map(|(a, b)| {
                let c = &c;
                let url = url.clone();
                let hash = e.hash();
                async move {
                    match url {
                        Some(u) => c.get_storage_range(&u, a, b).await,
                        None => c.download(&hash, Some((a, b)), false).await,
                    }
                }
            }))
            .buffered(down)
            .try_collect()
            .await?;
            let s = t.elapsed().as_secs_f64();
            let ok = got.concat() == data;
            println!("download {mib} MiB  window={window}MiB down={down}: {s:5.1}s  {:6.1} MiB/s  {:5.0} Mbit/s  (url {t_url:.1}s) {}", mib as f64 / s, mib as f64 * 8.388 / s, if ok { "OK" } else { "MISMATCH" });
        }
        if small > 0 {
            let files: Vec<(String, bytes::Bytes)> = (0..small)
                .map(|i| {
                    let mut d = vec![0u8; small_kib * 1024];
                    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut d);
                    (format!("s{i:04}.bin"), bytes::Bytes::from(d))
                })
                .collect();
            let t = Instant::now();
            let entries: Vec<api::Entry> = stream::iter(files.iter().map(|(n, d)| c.upload(Some(dir.id), n, d.clone())))
                .buffer_unordered(small_par)
                .try_collect()
                .await?;
            let s = t.elapsed().as_secs_f64();
            println!("upload   {small} x {small_kib} KiB  par={small_par}: {s:5.1}s  {:5.1} files/s", small as f64 / s);
            // batch manifest first (does it avoid the per-file download lockout?)
            {
                let t = Instant::now();
                let hashes: Vec<String> = entries.iter().map(|e| e.hash()).collect();
                let (token, members) = c.manifest_mint(&hashes).await?;
                let t_mint = t.elapsed().as_secs_f64();
                let want: std::collections::HashMap<String, &bytes::Bytes> = files.iter().map(|(n, d)| (n.clone(), d)).collect();
                let bad = std::sync::atomic::AtomicUsize::new(0);
                stream::iter(members.iter().map(|m| {
                    let (c, token, want, bad) = (&c, &token, &want, &bad);
                    async move {
                        let i = m["i"].as_u64().unwrap_or(0);
                        let name = m["path"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("").to_string();
                        let b = c.manifest_file(token, i, None).await?;
                        if want.get(&name).map(|d| d.as_ref() != b.as_ref()).unwrap_or(true) {
                            bad.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        anyhow::Ok(())
                    }
                }))
                .buffer_unordered(small_par)
                .try_collect::<Vec<()>>()
                .await?;
                let s = t.elapsed().as_secs_f64();
                println!("download {small} x {small_kib} KiB  par={small_par} via manifest: {s:5.1}s  {:5.1} files/s  (mint {t_mint:.1}s, {} members, {} wrong)", small as f64 / s, members.len(), bad.load(std::sync::atomic::Ordering::Relaxed));
            }
            if std::env::var("BENCH_MANIFEST_ONLY").is_ok() {
                return anyhow::Ok(());
            }
            for mode in ["redirect", "storage-url"] {
                let t = Instant::now();
                let n: usize = stream::iter(entries.iter().map(|e| {
                    let c = &c;
                    async move {
                        if mode == "redirect" {
                            c.download(&e.hash(), None, false).await.map(|b| b.len())
                        } else {
                            let u = c.storage_url(&e.hash(), false).await?;
                            match u {
                                Some(u) => c.get_storage_range(&u, 0, e.file_size.max(1) - 1).await.map(|b| b.len()),
                                None => c.download(&e.hash(), None, false).await.map(|b| b.len()),
                            }
                        }
                    }
                }))
                .buffer_unordered(small_par)
                .try_fold(0, |a, b| async move { Ok(a + b) })
                .await?;
                let s = t.elapsed().as_secs_f64();
                println!("download {small} x {small_kib} KiB  par={small_par} via {mode}: {s:5.1}s  {:5.1} files/s  ({} bytes)", small as f64 / s, n);
            }
        }
        anyhow::Ok(())
    }
    .await;
    c.delete(&[dir.id], false).await?;
    res
}

/// The whole Vault index with decrypted '/'-separated paths (needs stored vault keys).
async fn vault_tree(c: &drime_od::api::Client) -> Result<(drime_od::engine::VaultCtx, std::collections::HashMap<String, drime_od::api::Entry>)> {
    let v = load_vault().ok_or_else(|| anyhow!("vault keys not stored: run `drime-od vault-unlock`"))?;
    let entries = c.vault_index(v.id).await?;
    let by_id: std::collections::HashMap<i64, &drime_od::api::Entry> = entries.iter().map(|e| (e.id, e)).collect();
    let mut out = std::collections::HashMap::new();
    for e in &entries {
        let mut parts = vec![];
        let mut cur = Some(e);
        let mut ok = true;
        while let Some(x) = cur {
            match v.keys.decrypt_name(&x.name) {
                Ok(n) => parts.push(n),
                Err(_) => { ok = false; break; }
            }
            cur = x.parent_id.and_then(|p| by_id.get(&p).copied());
            if parts.len() > 64 { ok = false; break; }
        }
        if ok {
            parts.reverse();
            out.insert(parts.join("/"), e.clone());
        }
    }
    Ok((v, out))
}

/// Only ever writes into Vault/_drime-od-tests/_drime-od-vprobe-<time>, and trashes that folder at the end.
async fn vprobe(c: &drime_od::api::Client, n: usize, par: usize) -> Result<()> {
    use futures_util::stream::{self, StreamExt};
    use std::time::Instant;
    let (mut v, idx) = vault_tree(c).await?;
    v.workspace = c.vaults().await?.into_iter().find(|x| x.id == v.id).and_then(|x| x.workspace_id);
    let tests = match idx.get("_drime-od-tests") {
        Some(e) => e.id,
        None => c.create_folder(&v.keys.encrypt_name("_drime-od-tests")?, None, Some(v.id)).await?.id,
    };
    let dir_name = format!("_drime-od-vprobe-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs());
    let dir = c.create_folder(&v.keys.encrypt_name(&dir_name)?, Some(tests), Some(v.id)).await?.id;
    println!("test folder Vault/_drime-od-tests/{dir_name} = {dir}, vault {} workspace {:?}", v.id, v.workspace);
    let enc = |plain: &[u8]| -> (String, bytes::Bytes) {
        let fkey = crypto::random_key();
        let wrapped = v.keys.wrap_file_key(&fkey);
        let (mut e, header) = crypto::Encryptor::new(fkey);
        let mut out = Vec::new();
        out.extend(header);
        for b in plain.chunks(crypto::BLOCK) {
            out.extend(e.block(b));
        }
        (wrapped, bytes::Bytes::from(out))
    };
    let body = |i: usize, kind: &str| format!("vprobe {kind} file {i} {}\n", "x".repeat(2000 + i)).into_bytes();
    let res = async {
        // 1. one file the new way, show Drime's answer
        let plain = body(0, "single");
        let (w, data) = enc(&plain);
        let t = Instant::now();
        let ans = c.upload_vault_single(v.id, v.workspace, Some(dir), &v.keys.encrypt_name("single-0.txt")?, &w, data).await?;
        println!("single upload answered in {} ms:", t.elapsed().as_millis());
        let fe = ans.get("fileEntry").cloned().unwrap_or(ans.clone());
        for k in ["id", "vault_id", "parent_id", "is_encrypted", "file_size", "workspace_id", "type", "disk_prefix"] {
            println!("  {k} = {}", fe.get(k).unwrap_or(&serde_json::Value::Null));
        }
        println!("  wrapped key stored: {}", fe.get("wrapped_file_key").and_then(|x| x.as_str()) == Some(w.as_str()));
        // 2. n each way, timed
        for kind in ["multipart", "single"] {
            let t = Instant::now();
            let results: Vec<Result<()>> = stream::iter(1..=n).map(|i| {
                let plain = body(i, kind);
                let (w, data) = enc(&plain);
                let name = format!("{kind}-{i}.txt");
                let v = &v;
                async move {
                    let en = v.keys.encrypt_name(&name)?;
                    if kind == "single" { c.upload_vault_single(v.id, v.workspace, Some(dir), &en, &w, data).await.map(|_| ()) }
                    else { c.upload_vault_multipart(v.id, v.workspace, Some(dir), &en, &w, data).await.map(|_| ()) }
                }
            }).buffer_unordered(par).collect().await;
            let ok = results.iter().filter(|r| r.is_ok()).count();
            let s = t.elapsed().as_secs_f64();
            println!("{kind}: {ok}/{n} ok in {s:.1} s = {:.1} files/s at {par} parallel", ok as f64 / s);
            if let Some(Err(e)) = results.iter().find(|r| r.is_err()) {
                println!("  first error: {e:#}");
            }
        }
        // 3. read everything back through the vault index and decrypt it
        let (_, idx) = vault_tree(c).await?;
        let pre = format!("_drime-od-tests/{dir_name}/");
        let (mut good, mut bad) = (0, 0);
        for (p, e) in idx.iter().filter(|(p, _)| p.starts_with(&pre)) {
            let name = &p[pre.len()..];
            let (kind, i) = name.trim_end_matches(".txt").split_once('-').unwrap_or(("?", "0"));
            let want = body(i.parse().unwrap_or(0), kind);
            let got = async {
                let enc = c.download(&e.hash(), None, true).await?;
                let key = v.keys.file_key(e.wrapped_file_key.as_deref())?;
                let base = crypto::parse_header(&enc)?;
                crypto::decrypt_blocks(&key, &base, 0, &enc[crypto::HEADER_SIZE..])
            }.await;
            match got {
                Ok(g) if g == want => good += 1,
                Ok(_) => { bad += 1; println!("  {name}: content differs"); }
                Err(e) => { bad += 1; println!("  {name}: {e:#}"); }
            }
        }
        println!("read back: {good} decrypt and match, {bad} bad (expected {})", 2 * n + 1);
        anyhow::Ok(())
    }
    .await;
    c.delete(&[dir], true).await?;
    println!("test folder moved to the trash");
    res
}

/// Only ever writes into Vault/_drime-od-tests/_drime-od-vbench-<time>, and trashes that folder at the end.
async fn vbench(c: &drime_od::api::Client, configs: &[String], n: usize, size: usize) -> Result<()> {
    use futures_util::stream::{self, StreamExt};
    use std::time::Instant;
    let (mut v, idx) = vault_tree(c).await?;
    v.workspace = c.vaults().await?.into_iter().find(|x| x.id == v.id).and_then(|x| x.workspace_id);
    let tests = match idx.get("_drime-od-tests") {
        Some(e) => e.id,
        None => c.create_folder(&v.keys.encrypt_name("_drime-od-tests")?, None, Some(v.id)).await?.id,
    };
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let root_name = format!("_drime-od-vbench-{stamp}");
    let root = c.create_folder(&v.keys.encrypt_name(&root_name)?, Some(tests), Some(v.id)).await?.id;
    let body = |k: usize, i: usize| -> Vec<u8> { format!("vbench {k} {i} ").into_bytes().into_iter().cycle().take(size + i).collect() };
    let res = async {
        for (k, cfg) in configs.iter().enumerate() {
            let f: Vec<&str> = cfg.split(':').collect();
            let (flow, par, rate) = (f[0], f[1].parse::<usize>()?, f[2].parse::<usize>()?);
            let mut cl = client(rate)?;
            if let Some(k) = f.get(3).and_then(|x| x.strip_prefix('k')).and_then(|x| x.parse().ok()) {
                cl.entries_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(k));
            }
            cl.set_paced(f.get(3) == Some(&"paced")).await;
            let dir = c.create_folder(&v.keys.encrypt_name(&format!("c{k}"))?, Some(root), Some(v.id)).await?.id;
            // several folders, so a batch holds files of different folders
            let mut dirs = vec![];
            for d in 0..8 {
                dirs.push(c.create_folder(&v.keys.encrypt_name(&format!("d{d}"))?, Some(dir), Some(v.id)).await?.id);
            }
            println!("CONFIG {k} {cfg}");
            let t = Instant::now();
            let results: Vec<Result<()>> = stream::iter(0..n).map(|i| {
                let fkey = crypto::random_key();
                let w = v.keys.wrap_file_key(&fkey);
                let (mut e, header) = crypto::Encryptor::new(fkey);
                let mut out = Vec::new();
                out.extend(header);
                for b in body(k, i).chunks(crypto::BLOCK) {
                    out.extend(e.block(b));
                }
                let data = bytes::Bytes::from(out);
                let (v, cl) = (&v, &cl);
                let dir = dirs[i % 8];
                async move {
                    let en = v.keys.encrypt_name(&format!("f{i}.txt"))?;
                    if flow == "batch" { cl.upload_vault_batch(v.id, v.workspace, Some(dir), &en, &w, data).await.map(|_| ()) }
                    else if flow == "single" { cl.upload_vault_single(v.id, v.workspace, Some(dir), &en, &w, data).await.map(|_| ()) }
                    else { cl.upload_vault_multipart(v.id, v.workspace, Some(dir), &en, &w, data).await.map(|_| ()) }
                }
            }).buffer_unordered(par).collect().await;
            let ok = results.iter().filter(|r| r.is_ok()).count();
            let s = t.elapsed().as_secs_f64();
            println!("RESULT {k} {cfg}: {ok}/{n} ok in {s:.1} s = {:.1} files/s", ok as f64 / s);
            if let Some(Err(e)) = results.iter().find(|r| r.is_err()) {
                println!("  first error: {e:#}");
            }
            // the quota window and any limiter state must not carry over to the next config
            tokio::time::sleep(std::time::Duration::from_secs(65)).await;
        }
        // every file listed exactly once with the right size, and a sample decrypts to its content
        let (_, idx) = vault_tree(c).await?;
        for k in 0..configs.len() {
            let pre = format!("_drime-od-tests/{root_name}/c{k}/");
            let files: Vec<_> = idx.iter().filter(|(p, e)| p.starts_with(&pre) && !e.is_folder()).collect();
            let sized = files.iter().filter(|(p, e)| {
                let (d, f) = p[pre.len()..].split_once('/').unwrap_or(("", ""));
                let i: usize = f.trim_start_matches('f').trim_end_matches(".txt").parse().unwrap_or(usize::MAX);
                d == format!("d{}", i % 8) && crypto::decrypted_size(e.file_size) == (size as u64).saturating_add(i as u64)
            }).count();
            let mut good = 0;
            for s in 0..12 {
                let i = s * (n - 1) / 11;
                if let Some(e) = idx.get(&format!("{pre}d{}/f{i}.txt", i % 8)) {
                    let enc = c.download(&e.hash(), None, true).await?;
                    let key = v.keys.file_key(e.wrapped_file_key.as_deref())?;
                    let base = crypto::parse_header(&enc)?;
                    good += (crypto::decrypt_blocks(&key, &base, 0, &enc[crypto::HEADER_SIZE..])? == body(k, i)) as usize;
                }
            }
            println!("VERIFY {k} {}: {} listed, {sized} right size, {good}/12 sample files decrypt and match (expected {n})", configs[k], files.len());
        }
        anyhow::Ok(())
    }
    .await;
    c.delete(&[root], true).await?;
    println!("test folder moved to the trash");
    res
}

async fn remote(op: RemoteOp) -> Result<()> {
    let c = client(300)?;
    let split = |p: &str| -> (String, String) {
        let p = p.trim_matches('/');
        match p.rsplit_once('/') {
            Some((a, b)) => (a.to_string(), b.to_string()),
            None => (String::new(), p.to_string()),
        }
    };
    match op {
        RemoteOp::Ls { path } => {
            let id = c.resolve(&path).await?.map(|e| e.id);
            for e in c.list_children(id).await? {
                println!("{}\t{}\t{}\t{}", e.name, e.kind, e.file_size, e.id);
            }
        }
        RemoteOp::Mkdir { path } => {
            let (parent, name) = split(&path);
            let p = c.resolve(&parent).await?.map(|e| e.id);
            let e = c.create_folder(&name, p, None).await?;
            println!("{}", e.id);
        }
        RemoteOp::Put { local, path } => {
            let (parent, name) = split(&path);
            let p = c.resolve(&parent).await?.map(|e| e.id);
            let e = c.upload(p, &name, drime_od::upload::FileSource::new(std::path::Path::new(&local))?).await?;
            println!("{}", e.id);
        }
        RemoteOp::Get { path, local } => {
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("root is not a file"))?;
            std::fs::write(&local, c.download(&e.hash(), None, false).await?)?;
        }
        RemoteOp::Rename { path, name } => {
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("cannot rename the root"))?;
            c.rename(e.id, &name).await?;
        }
        RemoteOp::Mv { path, dest } => {
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("cannot move the root"))?;
            let d = c.resolve(&dest).await?.map(|e| e.id);
            c.move_to(&[e.id], d, false).await?;
        }
        RemoteOp::Vls { path } => {
            let (v, idx) = vault_tree(&c).await?;
            let _ = v;
            let pre = path.trim_matches('/').to_string();
            let mut rows: Vec<_> = idx.iter().filter(|(p, _)| pre.is_empty() || *p == &pre || p.starts_with(&format!("{pre}/"))).collect();
            rows.sort_by(|a, b| a.0.cmp(b.0));
            for (p, e) in rows {
                let size = if e.is_folder() { 0 } else { crypto::decrypted_size(e.file_size) };
                println!("{p}\t{}\t{size}\t{}", if e.is_folder() { "folder" } else { "file" }, e.id);
            }
        }
        RemoteOp::Vput { local, folder } => {
            let mut v = drime_od::runner::load_vault().ok_or_else(|| anyhow!("the Vault is locked"))?;
            v.workspace = c.vaults().await?.into_iter().find(|x| x.id == v.id).and_then(|x| x.workspace_id);
            let p = std::path::Path::new(&local);
            let name = p.file_name().and_then(|n| n.to_str()).filter(|n| n.starts_with("_drime-od-")).ok_or_else(|| anyhow!("only for test files (_drime-od-*)"))?;
            let (e, _) = c.upload_vault_file(v.id, v.workspace, Some(folder), &v.keys.encrypt_name(name)?, &drime_od::upload::FileSource::new(p)?, &v.keys).await?;
            println!("{}", e.id);
        }
        RemoteOp::Vget { path, local } => {
            let (v, idx) = vault_tree(&c).await?;
            let e = idx.get(path.trim_matches('/')).ok_or_else(|| anyhow!("{path}: not in the Vault"))?;
            let enc = c.download(&e.hash(), None, true).await?;
            let key = v.keys.file_key(e.wrapped_file_key.as_deref())?;
            let base = crypto::parse_header(&enc)?;
            let plain = crypto::decrypt_blocks(&key, &base, 0, &enc[crypto::HEADER_SIZE..])?;
            std::fs::write(&local, plain)?;
        }
        // the app's request budget, not the 300/min of the other remote ops (it would skew the timing)
        RemoteOp::Vprobe { n, par } => vprobe(&client(4000)?, n, par).await?,
        RemoteOp::Vtrashtest => {
            let (mut v, idx) = vault_tree(&c).await?;
            v.workspace = c.vaults().await?.into_iter().find(|x| x.id == v.id).and_then(|x| x.workspace_id);
            let tests = idx.get("_drime-od-tests").ok_or_else(|| anyhow!("no Vault/_drime-od-tests"))?.id;
            let name = format!("_drime-od-trash-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs());
            let dir = c.create_folder(&v.keys.encrypt_name(&name)?, Some(tests), Some(v.id)).await?.id;
            let up = async |file: &str, text: &str| -> Result<i64> {
                let fkey = crypto::random_key();
                let (mut e, header) = crypto::Encryptor::new(fkey);
                let mut out = Vec::new();
                out.extend(header);
                out.extend(e.block(text.as_bytes()));
                Ok(c.upload_vault(v.id, v.workspace, Some(dir), &v.keys.encrypt_name(file)?, &v.keys.wrap_file_key(&fkey), out.into()).await?.id)
            };
            let a = up("a.txt", "content of a").await?;
            let b = up("b.txt", "content of b").await?;
            let pre = format!("_drime-od-tests/{name}");
            let state = async |when: &str| -> Result<()> {
                let (_, idx) = vault_tree(&c).await?;
                let mut s = vec![];
                for (f, want) in [("a.txt", "content of a"), ("b.txt", "content of b")] {
                    s.push(match idx.get(&format!("{pre}/{f}")) {
                        None => format!("{f}: not listed"),
                        Some(e) => {
                            let enc = c.download(&e.hash(), None, true).await?;
                            let key = v.keys.file_key(e.wrapped_file_key.as_deref())?;
                            let base = crypto::parse_header(&enc)?;
                            let ok = crypto::decrypt_blocks(&key, &base, 0, &enc[crypto::HEADER_SIZE..])? == want.as_bytes();
                            format!("{f}: listed (entry {}), content {}", e.id, if ok { "right" } else { "WRONG" })
                        }
                    });
                }
                println!("{when}: {}", s.join(" | "));
                Ok(())
            };
            println!("entries {a}, {b} in folder {dir}");
            let r = async {
                state("uploaded").await?;
                c.delete(&[a], true).await?;
                state("a.txt deleted").await?;
                c.vault_restore(&[a]).await?;
                state("a.txt restored").await?;
                c.delete(&[dir], true).await?;
                state("folder deleted").await?;
                c.vault_restore(&[dir]).await?;
                state("folder restored").await?;
                anyhow::Ok(())
            }
            .await;
            let _ = c.delete(&[dir], true).await;
            r?;
        }
        RemoteOp::Vrm { path } => {
            let p = path.trim_matches('/');
            if !p.strip_prefix("_drime-od-tests/").is_some_and(|r| r.starts_with("_drime-od-") && !r.contains('/')) {
                bail!("only test folders _drime-od-tests/_drime-od-...");
            }
            let (_, idx) = vault_tree(&c).await?;
            let e = idx.get(p).ok_or_else(|| anyhow!("{p}: not in the Vault"))?;
            c.delete(&[e.id], true).await?;
            println!("deleted {p}");
        }
        RemoteOp::Vreplay => {
            let (mut v, idx) = vault_tree(&c).await?;
            v.workspace = c.vaults().await?.into_iter().find(|x| x.id == v.id).and_then(|x| x.workspace_id);
            let tests = idx.get("_drime-od-tests").ok_or_else(|| anyhow!("no Vault/_drime-od-tests"))?.id;
            let dir = c.create_folder(&v.keys.encrypt_name("_drime-od-replay")?, Some(tests), Some(v.id)).await?.id;
            let fkey = crypto::random_key();
            let (mut e, header) = crypto::Encryptor::new(fkey);
            let mut out = Vec::new();
            out.extend(header);
            out.extend(e.block(b"replay test"));
            let r = c.vault_register_twice(v.id, v.workspace, Some(dir), &v.keys.encrypt_name("replay.txt")?, &v.keys.wrap_file_key(&fkey), out.into()).await;
            match &r {
                Ok(a) => for x in a {
                    println!("status {} id {} replayed {} error {}", x["status"], x["fileEntry"]["id"], x["replayed"], x["error"]);
                },
                Err(e) => println!("{e:#}"),
            }
            let n = c.vault_index(v.id).await?.iter().filter(|e| e.parent_id == Some(dir)).count();
            println!("files in the folder: {n}");
            c.delete(&[dir], true).await?;
        }
        RemoteOp::Vbench { configs, n, size } => vbench(&c, &configs, n, size).await?,
        RemoteOp::Viastorage { path, local } => {
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("root is not a file"))?;
            let u = c.storage_url(&e.hash(), false).await?;
            let host = u.as_deref().map(|x| x.split('?').next().unwrap_or("").to_string()).unwrap_or_else(|| "(served directly)".into());
            println!("entry {} size {} updated {:?}", e.id, e.file_size, e.updated_at);
            println!("storage object: {host}");
            let data = match u {
                Some(u) => c.get_storage_range(&u, 0, e.file_size.max(1) - 1).await?,
                None => c.download(&e.hash(), None, false).await?,
            };
            std::fs::write(&local, data)?;
        }
        RemoteOp::Mrange { path, a, b } => {
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("root is not a file"))?;
            let (token, members) = c.manifest_mint(&[e.hash()]).await?;
            let full = c.manifest_file(&token, members[0]["i"].as_u64().unwrap_or(0), None).await?;
            let part = c.manifest_file(&token, members[0]["i"].as_u64().unwrap_or(0), Some((a, b))).await?;
            let want = &full[(a as usize).min(full.len())..((b + 1) as usize).min(full.len())];
            println!("full {} bytes; range {a}-{b}: got {} bytes, matches slice: {}", full.len(), part.len(), part.as_ref() == want);
        }
        RemoteOp::Rm { path } => {
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("refusing to delete the root"))?;
            if config::Config::default().is_excluded(&path) {
                bail!("refusing to touch protected path {path}");
            }
            c.delete(&[e.id], false).await?;
        }
        RemoteOp::Replace { local, path } => {
            if config::Config::default().is_excluded(&path) {
                bail!("refusing to touch protected path {path}");
            }
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("root is not a file"))?;
            c.replace_content(e.id, &e.name, drime_od::upload::FileSource::new(std::path::Path::new(&local))?).await?;
        }
        RemoteOp::Restore { id } => c.trash_restore(&[id]).await?,
        RemoteOp::Search { query } => {
            for e in c.search(&query, 50).await? {
                println!("{}	{}	{}	{}", e.name, e.kind, e.file_size, e.id);
            }
        }
        RemoteOp::Link { path, delete } => {
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("no root link"))?;
            if delete { c.delete_shareable_link(e.id).await? } else { println!("{}", c.shareable_link(e.id).await?) }
        }
        RemoteOp::Trash => {
            let v = c.trash(1).await?;
            let list = v["data"].as_array().or_else(|| v["pagination"]["data"].as_array()).cloned().unwrap_or_default();
            for x in list {
                println!("{}	{}	{}", x["name"].as_str().unwrap_or(""), x["file_size"].as_u64().unwrap_or(0), x["id"]);
            }
        }
        RemoteOp::Versions { path } => {
            let e = c.resolve(&path).await?.ok_or_else(|| anyhow!("root is not a file"))?;
            let v = c.versions(e.id).await?;
            let list = v.as_array().or_else(|| v["versions"].as_array()).or_else(|| v["data"].as_array()).or_else(|| v["pagination"]["data"].as_array()).cloned().unwrap_or_default();
            for x in list {
                println!("{}	{}	{}", x["id"], x["file_size"].as_u64().or_else(|| x["size"].as_u64()).unwrap_or(0), x["created_at"].as_str().unwrap_or(""));
            }
        }
    }
    Ok(())
}

fn walk(p: &std::path::Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut st = vec![p.to_path_buf()];
    while let Some(d) = st.pop() {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let p = e.path();
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    st.push(p.clone());
                }
                out.push(p);
            }
        }
    }
    out
}

async fn run(cfg: config::Config) -> Result<()> {
    let session = runner::start(cfg).await?;
    tokio::signal::ctrl_c().await?;
    info!("stopping");
    session.stop().await;
    Ok(())
}

/// Keys and types of a JSON value, arrays summarised by their length and first element.
fn shape(v: &serde_json::Value, depth: usize) -> String {
    use serde_json::Value::*;
    let pad = "  ".repeat(depth + 1);
    match v {
        Object(m) => {
            let mut s = std::string::String::from("{
");
            for (k, x) in m {
                s += &format!("{pad}{k}: {}
", shape(x, depth + 1));
            }
            s + &"  ".repeat(depth) + "}"
        }
        Array(a) => match a.first() {
            Some(f) => format!("[{} x {}]", a.len(), shape(f, depth)),
            None => "[]".into(),
        },
        String(_) => "str".into(),
        Number(n) => if n.is_i64() { "int".into() } else { "num".into() },
        Bool(_) => "bool".into(),
        Null => "null".into(),
    }
}

/// Same document with every array cut to its first element.
fn first_items(v: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value::*;
    match v {
        Object(m) => Object(m.iter().map(|(k, x)| (k.clone(), first_items(x))).collect()),
        Array(a) => Array(a.iter().take(1).map(first_items).collect()),
        x => x.clone(),
    }
}
