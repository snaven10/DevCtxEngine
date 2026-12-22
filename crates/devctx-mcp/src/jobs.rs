//! Coalesced indexing jobs: one run at a time per server, with progress.
//!
//! Concurrent `index_repo` / `POST /index` calls on the same repository used to
//! overlap on DuckDB and on the progress counters. This queue serialises the
//! work, joins callers whose request is already in flight, and keeps the last
//! few finished jobs so a client that started one asynchronously can still
//! read the summary.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// How many finished jobs to keep for lookup.
const RECENT_CAP: usize = 16;

/// What a caller asked the indexer to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSpec {
    /// Full reindex instead of incremental.
    pub full: bool,
    /// Branch to index; `None` means the project's default.
    pub branch: Option<String>,
    /// Explicit paths (watcher / auto-sync). Empty means a normal run.
    pub paths: Vec<String>,
}

impl JobSpec {
    /// Incremental run of the current branch.
    pub fn incremental() -> Self {
        Self {
            full: false,
            branch: None,
            paths: Vec::new(),
        }
    }

    /// Whether a running job already covers this request, so the caller can
    /// join it instead of starting another.
    fn covered_by(&self, running: &JobSpec) -> bool {
        if running.branch != self.branch {
            return false;
        }
        if !self.paths.is_empty() {
            if running.full {
                return true;
            }
            if running.paths.is_empty() && !running.full {
                // An incremental commit-diff run does not see uncommitted
                // tracked edits; a path list still has to run afterwards.
                return false;
            }
            return self.paths.iter().all(|p| running.paths.contains(p));
        }
        if self.full {
            return running.full && running.paths.is_empty();
        }
        // Incremental joins another incremental or a full run of the same branch.
        running.paths.is_empty()
    }

    /// Merge `other` into this queued spec when both are path lists.
    fn merge_paths(&mut self, other: &JobSpec) -> bool {
        if self.full || other.full || self.branch != other.branch {
            return false;
        }
        if self.paths.is_empty() || other.paths.is_empty() {
            return false;
        }
        for p in &other.paths {
            if !self.paths.contains(p) {
                self.paths.push(p.clone());
            }
        }
        true
    }
}

/// Observable state of one indexing job.
#[derive(Debug, Clone)]
pub struct JobSnapshot {
    /// Stable id (`job-1`, `job-2`, …).
    pub id: String,
    /// `queued`, `running`, `completed`, `failed`, or `cancelled`.
    pub state: String,
    /// What the job was asked to do.
    pub spec: JobSpec,
    /// Unix epoch milliseconds when the job was accepted.
    pub started_at_ms: u64,
    /// Unix epoch milliseconds of the last state change.
    pub updated_at_ms: u64,
    /// Pipeline summary on success.
    pub result: Option<Value>,
    /// Error message on failure.
    pub error: Option<String>,
}

impl JobSnapshot {
    /// JSON for MCP / HTTP.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "state": self.state,
            "full": self.spec.full,
            "branch": self.spec.branch,
            "paths": self.spec.paths,
            "started_at_ms": self.started_at_ms,
            "updated_at_ms": self.updated_at_ms,
            "result": self.result,
            "error": self.error,
        })
    }
}

struct LiveJob {
    snap: JobSnapshot,
}

struct Inner {
    next_id: u64,
    current: Option<LiveJob>,
    queued: VecDeque<LiveJob>,
    recent: VecDeque<JobSnapshot>,
    /// A thread is inside [`IndexJobs::drive`].
    driving: bool,
}

/// Queue of indexing jobs for one project server.
pub struct IndexJobs {
    inner: Mutex<Inner>,
    cv: Condvar,
}

/// Outcome of [`IndexJobs::submit`].
pub struct Submit {
    /// The job this caller is attached to.
    pub id: String,
    /// Snapshot at submit time.
    pub snapshot: JobSnapshot,
    /// This caller should run [`IndexJobs::drive`] (no driver is active).
    pub should_drive: bool,
}

impl Default for IndexJobs {
    fn default() -> Self {
        Self::new()
    }
}

impl IndexJobs {
    /// Empty queue.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                next_id: 1,
                current: None,
                queued: VecDeque::new(),
                recent: VecDeque::new(),
                driving: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Accept a request, joining or queueing as needed.
    pub fn submit(&self, spec: JobSpec) -> Submit {
        let mut g = self.lock();
        if let Some(cur) = g.current.as_ref() {
            if spec.covered_by(&cur.snap.spec) {
                let snapshot = cur.snap.clone();
                let should_drive = !g.driving;
                if should_drive {
                    g.driving = true;
                }
                return Submit {
                    id: snapshot.id.clone(),
                    snapshot,
                    should_drive,
                };
            }
        }
        if let Some(last) = g.queued.back_mut() {
            if last.snap.spec.merge_paths(&spec) {
                last.snap.updated_at_ms = now_ms();
                let snapshot = last.snap.clone();
                let should_drive = !g.driving;
                if should_drive {
                    g.driving = true;
                }
                return Submit {
                    id: snapshot.id.clone(),
                    snapshot,
                    should_drive,
                };
            }
        }
        let id = format!("job-{}", g.next_id);
        g.next_id += 1;
        let now = now_ms();
        let snap = JobSnapshot {
            id: id.clone(),
            state: if g.current.is_none() {
                "running".into()
            } else {
                "queued".into()
            },
            spec,
            started_at_ms: now,
            updated_at_ms: now,
            result: None,
            error: None,
        };
        let live = LiveJob { snap: snap.clone() };
        if g.current.is_none() {
            g.current = Some(live);
        } else {
            g.queued.push_back(live);
        }
        let should_drive = !g.driving;
        if should_drive {
            g.driving = true;
        }
        Submit {
            id,
            snapshot: snap,
            should_drive,
        }
    }

    /// Run queued jobs until the queue is empty. `work` performs one spec.
    pub fn drive<F>(&self, mut work: F)
    where
        F: FnMut(&JobSpec) -> Result<String, String>,
    {
        loop {
            let spec = {
                let mut g = self.lock();
                let Some(cur) = g.current.as_mut() else {
                    g.driving = false;
                    self.cv.notify_all();
                    return;
                };
                if cur.snap.state == "queued" {
                    cur.snap.state = "running".into();
                    cur.snap.updated_at_ms = now_ms();
                }
                cur.snap.spec.clone()
            };
            let outcome = work(&spec);
            let mut g = self.lock();
            if let Some(mut done) = g.current.take() {
                done.snap.updated_at_ms = now_ms();
                match outcome {
                    Ok(body) => {
                        let parsed: Value =
                            serde_json::from_str(&body).unwrap_or(Value::String(body));
                        let cancelled = parsed
                            .get("cancelled")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        done.snap.state = if cancelled {
                            "cancelled".into()
                        } else {
                            "completed".into()
                        };
                        done.snap.result = Some(parsed);
                    }
                    Err(e) => {
                        done.snap.state = "failed".into();
                        done.snap.error = Some(e);
                    }
                }
                g.recent.push_back(done.snap);
                while g.recent.len() > RECENT_CAP {
                    g.recent.pop_front();
                }
            }
            if let Some(mut next) = g.queued.pop_front() {
                next.snap.state = "running".into();
                next.snap.started_at_ms = now_ms();
                next.snap.updated_at_ms = next.snap.started_at_ms;
                g.current = Some(next);
            } else {
                g.driving = false;
                self.cv.notify_all();
                return;
            }
            self.cv.notify_all();
        }
    }

    /// Release the driver flag if `drive` was never entered.
    pub fn abandon_drive(&self) {
        let mut g = self.lock();
        g.driving = false;
        self.cv.notify_all();
    }

    /// Block until `id` is finished; return its result body or error.
    pub fn wait(&self, id: &str) -> Result<String, String> {
        let mut g = self.lock();
        loop {
            if let Some(job) = g.recent.iter().find(|j| j.id == id) {
                return finish_result(job);
            }
            g = self
                .cv
                .wait(g)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Snapshot of `id`, current, queued, or recent.
    pub fn get(&self, id: &str) -> Option<JobSnapshot> {
        let g = self.lock();
        if let Some(cur) = g.current.as_ref() {
            if cur.snap.id == id {
                return Some(cur.snap.clone());
            }
        }
        if let Some(q) = g.queued.iter().find(|j| j.snap.id == id) {
            return Some(q.snap.clone());
        }
        g.recent.iter().find(|j| j.id == id).cloned()
    }

    /// The job in flight, if any.
    pub fn current(&self) -> Option<JobSnapshot> {
        self.lock().current.as_ref().map(|j| j.snap.clone())
    }

    /// The most recently finished job, if any.
    pub fn last_finished(&self) -> Option<JobSnapshot> {
        self.lock().recent.back().cloned()
    }
}

fn finish_result(job: &JobSnapshot) -> Result<String, String> {
    match job.state.as_str() {
        "failed" => Err(job
            .error
            .clone()
            .unwrap_or_else(|| "indexing failed".into())),
        _ => Ok(job
            .result
            .as_ref()
            .map(|v| v.to_string())
            .unwrap_or_else(|| json!({ "state": job.state }).to_string())),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn identical_incremental_requests_share_one_run() {
        let jobs = Arc::new(IndexJobs::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let a = jobs.submit(JobSpec::incremental());
        assert!(a.should_drive);
        let b = jobs.submit(JobSpec::incremental());
        assert_eq!(a.id, b.id);
        assert!(!b.should_drive);
        let jobs2 = jobs.clone();
        let runs2 = runs.clone();
        let waiter = thread::spawn(move || jobs2.wait(&b.id));
        jobs.drive(|spec| {
            assert!(!spec.full);
            runs2.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(30));
            Ok(r#"{"files_indexed":1}"#.into())
        });
        let body = waiter.join().unwrap().unwrap();
        assert!(body.contains("files_indexed"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(jobs.get(&a.id).unwrap().state, "completed");
    }

    #[test]
    fn a_full_run_is_queued_behind_an_incremental_one() {
        let jobs = IndexJobs::new();
        let first = jobs.submit(JobSpec::incremental());
        let second = jobs.submit(JobSpec {
            full: true,
            branch: None,
            paths: Vec::new(),
        });
        assert_ne!(first.id, second.id);
        assert_eq!(jobs.get(&second.id).unwrap().state, "queued");
        let mut seen = Vec::new();
        jobs.drive(|spec| {
            seen.push(spec.full);
            Ok(format!(r#"{{"full":{}}}"#, spec.full))
        });
        assert_eq!(seen, vec![false, true]);
        assert_eq!(jobs.get(&second.id).unwrap().state, "completed");
    }

    #[test]
    fn a_failed_run_is_reported_to_waiters() {
        let jobs = IndexJobs::new();
        let s = jobs.submit(JobSpec::incremental());
        jobs.drive(|_| Err("embedder down".into()));
        let err = jobs.wait(&s.id).unwrap_err();
        assert_eq!(err, "embedder down");
        assert_eq!(jobs.get(&s.id).unwrap().state, "failed");
    }

    #[test]
    fn path_batches_merge_while_queued() {
        let jobs = IndexJobs::new();
        let first = jobs.submit(JobSpec::incremental());
        let p1 = jobs.submit(JobSpec {
            full: false,
            branch: None,
            paths: vec!["a.rs".into()],
        });
        let p2 = jobs.submit(JobSpec {
            full: false,
            branch: None,
            paths: vec!["b.rs".into()],
        });
        assert_eq!(p1.id, p2.id);
        jobs.drive(|spec| Ok(format!(r#"{{"n":{}}}"#, spec.paths.len())));
        let done = jobs.get(&p1.id).unwrap();
        assert_eq!(done.spec.paths.len(), 2);
        let _ = first;
    }
}
