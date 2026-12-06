//! Engine -> UI events: overall status, an activity feed with progress, and issues.

use parking_lot::Mutex;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum Status {
    Starting,
    Syncing,
    UpToDate,
    Paused,
    Offline(String),
    Error(String),
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Download,
    Upload,
    NewFolder,
    Delete,
    Rename,
    Move,
    RemoteNew,
    RemoteChange,
    RemoteDelete,
    RemoteMove,
    Free,
    Pin,
}

#[derive(Clone, Debug, Serialize)]
pub struct Activity {
    pub id: u64,
    pub ts: u64,
    pub kind: Kind,
    /// path relative to the sync root
    pub path: String,
    pub vault: bool,
    pub bytes: u64,
    pub total: u64,
    pub done: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Issue {
    pub ts: u64,
    pub path: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Status { status: Status },
    Activity { activity: Activity },
    Issue { issue: Issue },
    /// an issue is resolved: it is no longer in the list
    IssueGone { message: String },
    Stats { files: usize, folders: usize, vault_files: usize, local_bytes: u64, total_bytes: u64, last_sync: u64, account_used: u64, account_total: u64 },
}

pub struct Bus {
    pub tx: broadcast::Sender<Event>,
    status: Mutex<Status>,
    recent: Mutex<VecDeque<Activity>>,
    issues: Mutex<VecDeque<Issue>>,
    next: AtomicU64,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

impl Default for Bus {
    fn default() -> Self {
        Bus {
            tx: broadcast::channel(1024).0,
            status: Mutex::new(Status::Starting),
            recent: Mutex::new(VecDeque::new()),
            issues: Mutex::new(VecDeque::new()),
            next: AtomicU64::new(1),
        }
    }
}

impl Bus {
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    pub fn status(&self) -> Status {
        self.status.lock().clone()
    }

    pub fn set_status(&self, s: Status) {
        let mut cur = self.status.lock();
        if *cur != s {
            *cur = s.clone();
            let _ = self.tx.send(Event::Status { status: s });
        }
    }

    pub fn recent(&self) -> Vec<Activity> {
        self.recent.lock().iter().cloned().collect()
    }

    pub fn issues(&self) -> Vec<Issue> {
        self.issues.lock().iter().cloned().collect()
    }

    /// Remove the issues of one path.
    pub fn clear_issue(&self, path: &str) {
        self.issues.lock().retain(|i| i.path != path);
    }

    /// A general issue (without a path) is resolved: take it out of the list and of open windows.
    pub fn resolve_issue(&self, message: &str) {
        let mut q = self.issues.lock();
        let before = q.len();
        q.retain(|i| !(i.path.is_empty() && i.message == message));
        let found = q.len() != before;
        drop(q);
        if found {
            let _ = self.tx.send(Event::IssueGone { message: message.to_string() });
        }
    }

    pub fn clear_issues(&self) {
        self.issues.lock().clear();
    }

    pub fn start(&self, kind: Kind, path: &str, vault: bool, total: u64) -> u64 {
        let a = Activity {
            id: self.next.fetch_add(1, Ordering::Relaxed),
            ts: now_ms(),
            kind,
            path: path.to_string(),
            vault,
            bytes: 0,
            total,
            done: false,
            error: None,
        };
        self.push(a.clone());
        a.id
    }

    /// One-shot activity (already complete).
    pub fn note(&self, kind: Kind, path: &str, vault: bool) {
        let id = self.start(kind, path, vault, 0);
        self.finish(id, None);
    }

    pub fn progress(&self, id: u64, bytes: u64) {
        self.update(id, |a| a.bytes = bytes);
    }

    pub fn finish(&self, id: u64, error: Option<String>) {
        let mut issue = None;
        let mut done = None;
        self.update(id, |a| {
            a.done = true;
            if a.error.is_none() && error.is_none() && a.total > 0 {
                a.bytes = a.total;
            }
            if let Some(e) = &error {
                issue = Some(Issue { ts: now_ms(), path: a.path.clone(), message: e.clone() });
            }
            a.error = error.clone();
            done = Some(a.clone());
        });
        if let Some(a) = done {
            let kind = serde_json::to_value(a.kind).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            crate::history::log(crate::history::Record { ts: a.ts, kind, path: a.path, vault: a.vault, bytes: a.total.max(a.bytes), error: a.error });
        }
        if let Some(i) = issue {
            self.issue(i);
        }
    }

    pub fn issue(&self, i: Issue) {
        let mut q = self.issues.lock();
        q.push_front(i.clone());
        q.truncate(200);
        drop(q);
        let _ = self.tx.send(Event::Issue { issue: i });
    }

    fn push(&self, a: Activity) {
        let mut r = self.recent.lock();
        r.push_front(a.clone());
        r.truncate(300);
        drop(r);
        let _ = self.tx.send(Event::Activity { activity: a });
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut Activity)) {
        let mut r = self.recent.lock();
        if let Some(a) = r.iter_mut().find(|a| a.id == id) {
            f(a);
            let a = a.clone();
            drop(r);
            let _ = self.tx.send(Event::Activity { activity: a });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resolved_issue_is_taken_out_and_reported_once() {
        let b = Bus::default();
        let mut rx = b.subscribe();
        for (path, message) in [("", "held"), ("", "other"), ("a.txt", "held")] {
            b.issue(Issue { ts: 1, path: path.into(), message: message.into() });
            rx.try_recv().unwrap();
        }
        b.resolve_issue("held");
        let left: Vec<_> = b.issues().into_iter().map(|i| (i.path, i.message)).collect();
        assert_eq!(left, [("a.txt".to_string(), "held".to_string()), (String::new(), "other".to_string())]);
        assert!(matches!(rx.try_recv(), Ok(Event::IssueGone { message }) if message == "held"));
        b.resolve_issue("held");
        assert!(rx.try_recv().is_err());
    }
}
