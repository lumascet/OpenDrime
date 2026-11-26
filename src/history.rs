//! Persistent activity history (%APPDATA%\drime-od\activity.jsonl): what synced, when, and what
//! failed, kept across restarts. Written by a background thread; trimmed to the newest entries.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::mpsc::{channel, Sender};
use std::sync::OnceLock;

const MAX_BYTES: u64 = 6 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub ts: u64,
    /// download, upload, delete, rename, ..., backup, restore
    pub kind: String,
    pub path: String,
    #[serde(default)]
    pub vault: bool,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub error: Option<String>,
}

fn file() -> Option<std::path::PathBuf> {
    crate::auth::data_dir().ok().map(|d| d.join("activity.jsonl"))
}

fn writer() -> &'static Sender<String> {
    static W: OnceLock<Sender<String>> = OnceLock::new();
    W.get_or_init(|| {
        let (tx, rx) = channel::<String>();
        std::thread::spawn(move || {
            let Some(p) = file() else { return };
            while let Ok(first) = rx.recv() {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
                    for line in &batch {
                        let _ = writeln!(f, "{line}");
                    }
                }
                trim(&p);
            }
        });
        tx
    })
}

/// Keep the newest half once the file grows past the limit.
fn trim(p: &std::path::Path) {
    if std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) <= MAX_BYTES {
        return;
    }
    if let Ok(s) = std::fs::read_to_string(p) {
        let lines: Vec<&str> = s.lines().collect();
        let keep = &lines[lines.len() / 2..];
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, keep.join("\n") + "\n").is_ok() {
            let _ = std::fs::rename(tmp, p);
        }
    }
}

pub fn log(r: Record) {
    if let Ok(line) = serde_json::to_string(&r) {
        let _ = writer().send(line);
    }
}

/// Newest first; `query` matches the path (case-insensitive), `kind` filters ("" = all,
/// "errors" = failed only). Returns (page, number of matches).
pub fn read(query: &str, kind: &str, offset: usize, limit: usize) -> (Vec<Record>, usize) {
    let Some(p) = file() else { return (vec![], 0) };
    let Ok(s) = std::fs::read_to_string(p) else { return (vec![], 0) };
    let q = query.trim().to_lowercase();
    let matches: Vec<Record> = s
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Record>(l).ok())
        .filter(|r| q.is_empty() || r.path.to_lowercase().contains(&q))
        .filter(|r| match kind {
            "" => true,
            "errors" => r.error.is_some(),
            k => r.kind == k,
        })
        .collect();
    let total = matches.len();
    (matches.into_iter().skip(offset).take(limit).collect(), total)
}
