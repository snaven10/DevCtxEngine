//! Keep a project's index fresh while its server is running.
//!
//! MCP sessions never open the database: they talk to `devctx serve`. Auto-sync
//! therefore lives on that server. A debounced watcher indexes saved paths
//! (the same window `devctx watch` covers), and a cheap dirty-path poll catches
//! edits the watcher missed. Both submit through the job queue, so they never
//! overlap an `index_repo` already in flight.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{EventKind, RecursiveMode, Watcher};

use crate::jobs::JobSpec;
use crate::state::AppState;

/// Directories never worth watching, whatever `.gitignore` says.
const ALWAYS_SKIP: &[&str] = &[
    ".git",
    ".devctx",
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    ".next",
    ".gradle",
];

/// How often to look for dirty paths the watcher did not report.
const STALE_POLL: Duration = Duration::from_secs(2);

/// Start auto-sync on `state` when the config (and env) say so.
///
/// Idempotent: a second call is a no-op. The thread exits when the process
/// does; the stop flag is raised from [`stop`].
pub fn start(state: Arc<AppState>) {
    if !state.auto_sync_enabled() {
        return;
    }
    if state
        .auto_sync_started
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let stop = state.auto_sync_stop.clone();
    stop.store(false, Ordering::SeqCst);
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("devctx-auto-sync".into())
        .spawn(move || run_loop(state, stop, ready_tx))
        .ok();
    // The caller may edit a file as soon as start() returns; wait until the
    // watch is registered so that first save is not missed. The dirty-path
    // poll would still catch it, but only after STALE_POLL.
    let _ = ready_rx.recv_timeout(Duration::from_secs(5));
}

/// Ask the auto-sync thread to finish after the current batch.
pub fn stop(state: &AppState) {
    state.auto_sync_stop.store(true, Ordering::SeqCst);
}

fn run_loop(state: Arc<AppState>, stop: Arc<AtomicBool>, ready: mpsc::Sender<()>) {
    let root = state.root().to_path_buf();
    let ignore = build_ignore(&root, &state.effective_excludes());
    let debounce = state.auto_sync_debounce();
    let (tx, rx) = mpsc::channel();
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                let _ = tx.send(event);
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("auto-sync: could not create a file watcher: {e}");
                let _ = ready.send(());
                poll_only(state, stop, debounce);
                return;
            }
        };
    if let Err(e) = watcher.watch(&root, RecursiveMode::Recursive) {
        eprintln!("auto-sync: could not watch {}: {e}", root.display());
        let _ = ready.send(());
        poll_only(state, stop, debounce);
        return;
    }
    let _ = ready.send(());
    eprintln!(
        "auto-sync: watching {} (debounce {} ms)",
        root.display(),
        debounce.as_millis()
    );

    let mut pending: HashSet<String> = HashSet::new();
    let mut due: Option<Instant> = None;
    let mut last_poll = Instant::now();

    while !stop.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => {
                if is_content_change(&event.kind) {
                    for path in event.paths {
                        if let Some(rel) = relevant(&root, &path, &ignore) {
                            if state.is_internal_state_path(&rel) {
                                continue;
                            }
                            pending.insert(rel);
                        }
                    }
                    if !pending.is_empty() {
                        due = Some(Instant::now() + debounce);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if last_poll.elapsed() >= STALE_POLL {
            last_poll = Instant::now();
            for p in state.stale_index_paths() {
                pending.insert(p);
            }
            if !pending.is_empty() && due.is_none() {
                due = Some(Instant::now() + debounce);
            }
        }

        if due.is_some_and(|t| Instant::now() >= t) && !pending.is_empty() {
            let batch: Vec<String> = pending.drain().collect();
            due = None;
            submit_paths(&state, batch);
        }
    }
}

fn poll_only(state: Arc<AppState>, stop: Arc<AtomicBool>, debounce: Duration) {
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(debounce.max(STALE_POLL));
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let paths = state.stale_index_paths();
        if !paths.is_empty() {
            submit_paths(&state, paths);
        }
    }
}

fn submit_paths(state: &Arc<AppState>, paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    let spec = JobSpec {
        full: false,
        branch: None,
        paths,
    };
    if let Err(e) = state.submit_index(spec, true) {
        eprintln!("auto-sync: indexing failed: {e}");
    }
}

/// If auto-sync is on and the work tree has moved, queue a path sync without
/// waiting. Search still answers from the index as it is; the next call sees
/// the update.
pub fn kick_if_stale(state: &Arc<AppState>) {
    if !state.auto_sync_started.load(Ordering::SeqCst) {
        return;
    }
    if state.index_running() {
        return;
    }
    let paths = state.stale_index_paths();
    if paths.is_empty() {
        return;
    }
    let spec = JobSpec {
        full: false,
        branch: None,
        paths,
    };
    let _ = state.submit_index_async(spec);
}

fn is_content_change(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

fn relevant(root: &Path, path: &Path, ignore: &Gitignore) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let rel_str = rel.to_str()?;
    if rel_str.is_empty() {
        return None;
    }
    if rel
        .components()
        .any(|c| ALWAYS_SKIP.contains(&c.as_os_str().to_str().unwrap_or("")))
    {
        return None;
    }
    if rel_str.ends_with(".compact.lock") || rel_str.ends_with(".duckdb") {
        return None;
    }
    if is_editor_noise(path) {
        return None;
    }
    if path.is_dir() {
        return None;
    }
    if ignore.matched_path_or_any_parents(rel, false).is_ignore() {
        return None;
    }
    Some(rel_str.replace('\\', "/"))
}

fn is_editor_noise(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.ends_with(".tmp")
        || name.starts_with(".#")
        || name.starts_with('#')
        || name.contains("___jb_")
}

fn build_ignore(root: &Path, exclude: &[String]) -> Gitignore {
    let mut b = GitignoreBuilder::new(root);
    let _ = b.add(root.join(".gitignore"));
    let _ = b.add(root.join(".devctx/.gitignore"));
    for pattern in exclude {
        let _ = b.add_line(None, pattern);
    }
    b.build().unwrap_or_else(|_| Gitignore::empty())
}
