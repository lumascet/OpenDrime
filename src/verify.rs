//! Storage check: can every Vault file really be read from Drime's storage? Drime's list is not
//! proof: an entry can exist while its stored object is gone. Each file is asked for one byte and
//! the size of the stored object. Nothing is changed on Drime.
//!
//! Results are appended to storage-check.jsonl (one line per file), so the check can be stopped and
//! continued. Downloads are rate-limited by Drime and shared with opening online-only files, so the
//! check runs at a fixed slow pace and waits when Drime asks for it.

use crate::api::{Client, Entry, StoredObject};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Checked {
    pub id: i64,
    /// listed size (of the encrypted object); a later change of it makes the result outdated
    pub size: u64,
    /// "ok", "missing", "size" (stored object has another size) or "error"
    pub result: String,
    #[serde(default)]
    pub detail: String,
    pub ts: u64,
}

pub fn results_file() -> Result<PathBuf> {
    Ok(crate::auth::data_dir()?.join("storage-check.jsonl"))
}

fn append(c: &Checked) -> Result<()> {
    let mut out = std::fs::OpenOptions::new().create(true).append(true).open(results_file()?)?;
    writeln!(out, "{}", serde_json::to_string(c)?)?;
    Ok(())
}

/// The last result per entry.
pub fn load(path: &Path) -> HashMap<i64, Checked> {
    let Ok(f) = std::fs::File::open(path) else { return HashMap::new() };
    std::io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<Checked>(&l).ok())
        .map(|c| (c.id, c))
        .collect()
}

pub fn judge(listed: u64, o: &StoredObject) -> (&'static str, String) {
    match o {
        StoredObject::Found(n) if *n == listed => ("ok", String::new()),
        StoredObject::Found(n) => ("size", format!("stored {n} bytes, listed {listed}")),
        StoredObject::Missing(s) => ("missing", s.clone()),
    }
}

/// What still needs checking: never checked, changed since, or not conclusive last time.
pub fn todo(entries: Vec<Entry>, done: &HashMap<i64, Checked>) -> Vec<Entry> {
    entries
        .into_iter()
        .filter(|e| !e.is_folder() && done.get(&e.id).is_none_or(|c| c.size != e.file_size || c.result == "error"))
        .collect()
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Progress {
    pub checked: usize,
    pub total: usize,
    pub missing: usize,
    pub wrong_size: usize,
    pub errors: usize,
}

/// Check `entries` in order, `per_sec` files per second. Stops early when `stop` is set.
pub async fn run(c: &Client, entries: Vec<Entry>, per_sec: f64, stop: Arc<AtomicBool>, mut report: impl FnMut(&Progress, &str)) -> Result<Progress> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let path = results_file()?;
    let mut out = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    let mut p = Progress { total: entries.len(), ..Default::default() };
    let mut gap = Duration::from_secs_f64(1.0 / per_sec.clamp(0.1, 50.0));
    let mut next = Instant::now();
    let mut queue: std::collections::VecDeque<Entry> = entries.into();
    let mut running = FuturesUnordered::new();
    let mut last_report = Instant::now();
    loop {
        let stopping = stop.load(Ordering::Relaxed);
        if running.is_empty() && (queue.is_empty() || stopping) {
            break;
        }
        let may_start = !stopping && !queue.is_empty() && running.len() < 16;
        tokio::select! {
            _ = tokio::time::sleep_until(next.into()), if may_start => {
                if let Some(e) = queue.pop_front() {
                    next = Instant::now().max(next) + gap;
                    let c = c.clone();
                    running.push(async move {
                        let r = c.stored_object(&e.hash(), true).await;
                        (e, r)
                    });
                }
            }
            Some((e, r)) = running.next() => {
                let (result, detail) = match &r {
                    Ok(o) => judge(e.file_size, o),
                    Err(err) => ("error", format!("{err:#}").chars().take(200).collect()),
                };
                if let Some(wait) = r.as_ref().err().and_then(|e| e.downcast_ref::<crate::api::DownloadLimit>()).map(|l| l.0) {
                    // Drime wants a pause: wait it out (plus a little), then go on more slowly
                    queue.push_front(e);
                    next = next.max(Instant::now() + wait + Duration::from_secs(5));
                    gap = gap.mul_f64(1.3).min(Duration::from_secs(5));
                    report(&p, &format!("Drime asked to wait {} s; continuing at {:.1} files/s", wait.as_secs(), 1.0 / gap.as_secs_f64()));
                    continue;
                }
                p.checked += 1;
                match result {
                    "missing" => p.missing += 1,
                    "size" => p.wrong_size += 1,
                    "error" => p.errors += 1,
                    _ => {}
                }
                if result != "ok" {
                    report(&p, &format!("entry {}: {result} {detail}", e.id));
                }
                let c = Checked { id: e.id, size: e.file_size, result: result.into(), detail, ts: crate::events::now_ms() };
                writeln!(out, "{}", serde_json::to_string(&c)?)?;
                if last_report.elapsed() > Duration::from_secs(30) {
                    last_report = Instant::now();
                    report(&p, "");
                }
            }
        }
    }
    report(&p, if queue.is_empty() { "finished" } else { "stopped" });
    Ok(p)
}

/// Counts of the last results for the files of this Vault: (readable, unreadable, not checked yet).
pub fn summary<'a>(files: impl Iterator<Item = (i64, u64)> + 'a, done: &HashMap<i64, Checked>) -> (usize, usize, usize) {
    files.fold((0, 0, 0), |(ok, bad, open), (id, size)| match done.get(&id).filter(|c| c.size == size) {
        Some(c) if c.result == "ok" => (ok + 1, bad, open),
        Some(c) if c.result != "error" => (ok, bad + 1, open),
        _ => (ok, bad, open + 1),
    })
}

/// The background check of the app: a minute's worth of files at a time while the setting is on and
/// syncing isn't paused. Ends with the session (the engine is gone).
pub async fn background(engine: std::sync::Weak<crate::engine::Engine>) {
    let mut done: Option<HashMap<i64, Checked>> = None;
    // repairs: uploads from here in progress, and how often each file was tried
    let mut uploading: std::collections::HashSet<i64> = Default::default();
    let mut tries: HashMap<i64, u32> = HashMap::new();
    let mut first: std::collections::HashSet<i64> = Default::default();
    loop {
        tokio::time::sleep(Duration::from_secs(20)).await;
        let Some(e) = engine.upgrade() else { return };
        let cfg = crate::config::Config::load();
        if !cfg.storage_check || cfg.damaged || !e.indexed.load(Ordering::Relaxed) || e.paused.load(Ordering::Relaxed) {
            continue;
        }
        let known = done.get_or_insert_with(|| results_file().map(|p| load(&p)).unwrap_or_default());
        // re-uploads that are done: check those files again
        let finished: Vec<i64> = uploading.iter().copied().filter(|id| !e.repairing(*id)).collect();
        for id in finished {
            uploading.remove(&id);
            if let Some(c) = known.get(&id).cloned() {
                let again = Checked { result: "error".into(), detail: "uploaded again from this PC; to be checked again".into(), ts: crate::events::now_ms(), ..c };
                if append(&again).is_ok() {
                    known.insert(id, again);
                    first.insert(id);
                }
            }
        }
        let files: Vec<(Entry, String)> = e.vault_files();
        let sizes: HashMap<i64, u64> = files.iter().map(|(x, _)| (x.id, x.file_size)).collect();
        // unreadable on Drime: upload the copy here again, if there is a usable one (twice at most)
        let broken: Vec<i64> = known
            .values()
            .filter(|c| matches!(c.result.as_str(), "missing" | "size") && sizes.get(&c.id) == Some(&c.size) && !uploading.contains(&c.id))
            .map(|c| c.id)
            .collect();
        for id in broken {
            let n = tries.entry(id).or_default();
            if *n >= 2 {
                continue;
            }
            match e.repair_from_here(id) {
                Ok(rel) => {
                    *n += 1;
                    uploading.insert(id);
                    e.bus.issue(crate::events::Issue {
                        ts: crate::events::now_ms(),
                        path: rel.to_string_lossy().to_string(),
                        message: "Drime had lost this file's content; it is uploaded again from this PC.".into(),
                    });
                }
                Err(why) => {
                    *n = 2; // nothing here to repair it with: not tried again in this session
                    tracing::debug!("storage check: entry {id} can't be repaired from here: {why}");
                }
            }
        }
        let names: HashMap<i64, String> = files.iter().map(|(x, rel)| (x.id, rel.clone())).collect();
        let (again, mut open): (Vec<Entry>, Vec<Entry>) = todo(files.into_iter().map(|(x, _)| x).collect(), known).into_iter().partition(|x| first.contains(&x.id));
        first.clear();
        if open.is_empty() && again.is_empty() {
            continue;
        }
        let per_minute = cfg.storage_check_per_minute.clamp(1, 120) as usize;
        // random order, so the result so far says something about all files
        for i in 0..per_minute.min(open.len()) {
            let j = i + (rand::random::<u64>() % (open.len() - i) as u64) as usize;
            open.swap(i, j);
        }
        open.truncate(per_minute.saturating_sub(again.len()));
        // files uploaded again from here go first
        let open: Vec<Entry> = again.into_iter().chain(open).collect();
        let api = e.api.clone();
        drop(e);
        let r = run(&api, open, per_minute as f64 / 60.0, Arc::new(AtomicBool::new(false)), |_, msg| {
            if !msg.is_empty() && msg != "finished" {
                tracing::info!("storage check: {msg}");
            }
        })
        .await;
        if let Err(err) = r {
            tracing::warn!("storage check: {err:#}");
            continue;
        }
        let now = results_file().map(|p| load(&p)).unwrap_or_default();
        let Some(e) = engine.upgrade() else { return };
        for c in now.values().filter(|c| matches!(c.result.as_str(), "missing" | "size") && known.get(&c.id) != Some(c)) {
            let Some(rel) = names.get(&c.id) else { continue };
            e.bus.issue(crate::events::Issue {
                ts: crate::events::now_ms(),
                path: rel.clone(),
                message: format!("Drime lists this file, but its content can't be read from storage ({}: {}). If you have another copy, keep it.", c.result, c.detail),
            });
        }
        *known = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, size: u64, kind: &str) -> Entry {
        Entry { id, file_size: size, kind: kind.into(), ..Default::default() }
    }

    #[test]
    fn verdicts() {
        assert_eq!(judge(5, &StoredObject::Found(5)).0, "ok");
        assert_eq!(judge(5, &StoredObject::Found(4)).0, "size");
        assert_eq!(judge(5, &StoredObject::Missing("HTTP 404".into())).0, "missing");
    }

    #[test]
    fn summary_counts_only_current_results() {
        let done: HashMap<i64, Checked> = [(1, 10, "ok"), (2, 10, "missing"), (3, 10, "error"), (4, 9, "ok"), (9, 1, "missing")]
            .into_iter()
            .map(|(id, size, r)| (id, Checked { id, size, result: r.into(), detail: String::new(), ts: 0 }))
            .collect();
        assert_eq!(summary([(1, 10), (2, 10), (3, 10), (4, 10), (5, 10)].into_iter(), &done), (1, 1, 3));
    }

    #[test]
    fn only_open_questions_are_checked_again() {
        let done: HashMap<i64, Checked> = [(1, 10, "ok"), (2, 10, "missing"), (3, 10, "error"), (4, 9, "ok")]
            .into_iter()
            .map(|(id, size, r)| (id, Checked { id, size, result: r.into(), detail: String::new(), ts: 0 }))
            .collect();
        let all = vec![entry(1, 10, "file"), entry(2, 10, "file"), entry(3, 10, "file"), entry(4, 10, "file"), entry(5, 10, "file"), entry(6, 0, "folder")];
        assert_eq!(todo(all, &done).iter().map(|e| e.id).collect::<Vec<_>>(), vec![3, 4, 5]);
    }

    #[test]
    fn the_last_result_counts_and_broken_lines_are_skipped() {
        let p = std::env::temp_dir().join(format!("od-verify-{}.jsonl", std::process::id()));
        let l = |r: &str| serde_json::to_string(&Checked { id: 7, size: 1, result: r.into(), detail: String::new(), ts: 0 }).unwrap();
        std::fs::write(&p, format!("{}\n{{broken\n{}\n", l("error"), l("ok"))).unwrap();
        assert_eq!(load(&p)[&7].result, "ok");
        std::fs::remove_file(&p).unwrap();
    }
}
