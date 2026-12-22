//! Async `index_repo`, job progress, and MCP-session auto-sync.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod common;

/// Serialises tests that embed: loading the model is ~1.5 GB, and cargo runs
/// test binaries in parallel. Same file lock as `mcp_tools.rs`.
struct EmbedLock(PathBuf);

impl EmbedLock {
    fn acquire() -> Self {
        let path = std::env::temp_dir().join("devctx_it_embedding.lock");
        let start = Instant::now();
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Self(path),
                Err(_) => {
                    let stale = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .map(|t| t.elapsed().unwrap_or_default().as_secs() > 300)
                        .unwrap_or(false);
                    if stale || start.elapsed().as_secs() > 600 {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

impl Drop for EmbedLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("devctx_async_it_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        common::share_models(&dir.join("central"));
        Self(dir)
    }
    fn home(&self) -> PathBuf {
        self.0.join("central")
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                if entry.path().join(".devctx").is_dir() {
                    let _ = Command::new(env!("CARGO_BIN_EXE_devctx"))
                        .env("DEVCTX_HOME", self.home())
                        .current_dir(entry.path())
                        .args(["serve", "--stop"])
                        .output();
                }
            }
        }
        let _ = Command::new(env!("CARGO_BIN_EXE_devctx"))
            .env("DEVCTX_HOME", self.home())
            .args(["serve", "--central", "--stop"])
            .output();
        common::reap_servers_under(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn project(tmp: &Tmp) -> PathBuf {
    let root = tmp.0.join("proj");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("lib.rs"), "pub fn greet() {}\n").unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "init"]);
    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .args(["projects", "add", root.to_str().unwrap(), "--init"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    root
}

struct McpOut {
    result: serde_json::Value,
    progress: Vec<serde_json::Value>,
}

fn call_mcp(
    home: &Path,
    cwd: &Path,
    tool: &str,
    arguments: serde_json::Value,
    progress_token: Option<&str>,
    extra_env: &[(&str, &str)],
) -> McpOut {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_devctx"));
    cmd.env("DEVCTX_HOME", home)
        .current_dir(cwd)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawning the MCP server");
    let mut stdin = child.stdin.take().expect("stdin");
    let init = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"#,
        r#""2024-11-05","capabilities":{},"clientInfo":{"name":"it","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
    );
    let meta = match progress_token {
        Some(tok) => format!(r#","_meta":{{"progressToken":"{tok}"}}"#),
        None => String::new(),
    };
    let call = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}{meta}}}}}"#
    );
    stdin.write_all(init.as_bytes()).unwrap();
    stdin.write_all(call.as_bytes()).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();

    let stdout = child.stdout.take().expect("stdout");
    let mut lines = BufReader::new(stdout).lines();
    let mut progress = Vec::new();
    let result = loop {
        let Some(Ok(line)) = lines.next() else {
            let _ = child.kill();
            panic!("the MCP server closed before answering `{tool}`");
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if msg.get("method").and_then(|m| m.as_str()) == Some("notifications/progress") {
            progress.push(msg["params"].clone());
            continue;
        }
        if msg.get("id").and_then(|v| v.as_u64()) != Some(2) {
            continue;
        }
        if let Some(err) = msg.get("error") {
            let _ = child.kill();
            panic!("tool `{tool}` returned an error: {err}");
        }
        let text = msg["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text content in: {msg}"))
            .to_string();
        break serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("tool `{tool}` returned non-JSON ({e}): {text}"));
    };
    drop(stdin);
    let _ = child.wait();
    McpOut { result, progress }
}

#[test]
fn index_repo_wait_false_returns_a_job_and_status_tracks_it() {
    let _serial = EmbedLock::acquire();
    let tmp = Tmp::new("async_job");
    let repo = project(&tmp);
    let started = call_mcp(
        &tmp.home(),
        &repo,
        "index_repo",
        serde_json::json!({ "wait": false }),
        None,
        &[],
    );
    let id = started.result["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no job id in {}", started.result));
    assert!(
        matches!(
            started.result["state"].as_str(),
            Some("running" | "queued" | "completed")
        ),
        "{}",
        started.result
    );

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut done = None;
    while Instant::now() < deadline {
        let status = call_mcp(
            &tmp.home(),
            &repo,
            "index_status",
            serde_json::json!({}),
            None,
            &[],
        );
        if status.result["indexed"] == true {
            done = Some(status.result);
            break;
        }
        if let Some(job) = status.result.pointer("/progress/job") {
            if job["id"] == id && job["state"] == "failed" {
                panic!("index job failed: {job}");
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let status = done.expect("index never completed");
    assert_eq!(status["indexed"], true, "{status}");
    assert!(status.get("progress").is_some(), "{status}");
}

#[test]
fn index_repo_emits_progress_notifications_when_asked() {
    let _serial = EmbedLock::acquire();
    let tmp = Tmp::new("progress_tok");
    let repo = project(&tmp);
    let out = call_mcp(
        &tmp.home(),
        &repo,
        "index_repo",
        serde_json::json!({}),
        Some("tok-1"),
        &[],
    );
    assert!(
        out.result.get("files_indexed").is_some() || out.result.get("commit").is_some(),
        "{}",
        out.result
    );
    assert!(
        !out.progress.is_empty(),
        "expected notifications/progress, got none; result {}",
        out.result
    );
    assert_eq!(out.progress[0]["progressToken"], "tok-1");
}

#[test]
fn mcp_auto_sync_picks_up_an_edit_without_index_repo() {
    let _serial = EmbedLock::acquire();
    let tmp = Tmp::new("autosync_on");
    let repo = project(&tmp);
    let env = [
        ("DEVCTX_AUTO_SYNC", "1"),
        ("DEVCTX_AUTO_SYNC_DEBOUNCE_MS", "120"),
    ];
    let indexed = call_mcp(
        &tmp.home(),
        &repo,
        "index_repo",
        serde_json::json!({}),
        None,
        &env,
    );
    assert!(indexed.result.get("commit").is_some(), "{}", indexed.result);

    std::fs::write(
        repo.join("lib.rs"),
        "pub fn greet() {}\npub fn mcp_autosync_marker() {}\n",
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut synced = false;
    while Instant::now() < deadline {
        let status = call_mcp(
            &tmp.home(),
            &repo,
            "index_status",
            serde_json::json!({}),
            None,
            &env,
        );
        // `dirty` stays true while the work tree differs from HEAD; auto-sync
        // makes the *index* catch the edit, which is `up_to_date`.
        if status.result["up_to_date"] == true {
            synced = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(synced, "auto-sync never caught the uncommitted edit");
}

#[test]
fn mcp_auto_sync_opt_out_leaves_the_edit_dirty() {
    let _serial = EmbedLock::acquire();
    let tmp = Tmp::new("autosync_off");
    let repo = project(&tmp);
    let env = [("DEVCTX_AUTO_SYNC", "0")];
    call_mcp(
        &tmp.home(),
        &repo,
        "index_repo",
        serde_json::json!({}),
        None,
        &env,
    );
    std::fs::write(
        repo.join("lib.rs"),
        "pub fn greet() {}\npub fn leftover() {}\n",
    )
    .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let status = call_mcp(
        &tmp.home(),
        &repo,
        "index_status",
        serde_json::json!({}),
        None,
        &env,
    );
    assert_eq!(status.result["dirty"], true, "{}", status.result);
    assert_eq!(status.result["up_to_date"], false, "{}", status.result);
}
