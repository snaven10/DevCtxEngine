//! P1 regressions: empty search queries, and bearer tokens on auto-spawned servers.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

mod common;

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("devctx_p1_it_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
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
        common::reap_servers_under(&self.0);
        let _ = Command::new(env!("CARGO_BIN_EXE_devctx"))
            .env("DEVCTX_HOME", self.home())
            .args(["serve", "--central", "--stop"])
            .output();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn project(tmp: &Tmp) -> PathBuf {
    let root = tmp.0.join("alpha");
    std::fs::create_dir_all(&root).unwrap();
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(git.success());
    std::fs::write(root.join("lib.rs"), "pub fn alpha() {}\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env("DEVCTX_NO_AUTOSERVE", "1")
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

fn http_get(addr: &str, path: &str, token: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to auto-spawned server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).unwrap();
    let status = buf
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, buf)
}

fn wait_for_serve_json(root: &Path) -> serde_json::Value {
    let path = root.join(".devctx/state/serve.json");
    let start = Instant::now();
    loop {
        if let Ok(raw) = std::fs::read(&path) {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                return v;
            }
        }
        if start.elapsed() > Duration::from_secs(30) {
            panic!("serve.json did not appear at {}", path.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Empty and whitespace-only queries fail before a search runs.
#[test]
fn search_rejects_an_empty_or_whitespace_query() {
    let tmp = Tmp::new("empty_query");
    let root = project(&tmp);
    for query in ["", "   "] {
        let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
            .env("DEVCTX_HOME", tmp.home())
            .env("DEVCTX_NO_AUTOSERVE", "1")
            .current_dir(&root)
            .args(["search", query])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "empty query succeeded: {stderr}");
        assert!(stderr.contains("query is empty"), "stderr: {stderr}");
    }
}

/// An auto-spawned server writes a non-null token, rejects unauthenticated
/// calls to protected routes, and accepts the token from `serve.json`.
#[test]
fn autospawned_server_requires_the_serve_json_token() {
    let tmp = Tmp::new("autospawn_token");
    let root = project(&tmp);
    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env_remove("DEVCTX_NO_AUTOSERVE")
        .current_dir(&root)
        .args(["status"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "status failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let info = wait_for_serve_json(&root);
    let token = info["token"]
        .as_str()
        .unwrap_or_else(|| panic!("serve.json token is null: {info}"));
    assert!(!token.is_empty(), "{info}");
    let addr = info["addr"].as_str().expect("addr");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(root.join(".devctx/state/serve.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "serve.json mode {mode:o}");
    }

    let (health, _) = http_get(addr, "/health", None);
    assert_eq!(health, 200, "health must stay unauthenticated");

    let (unauth, body) = http_get(addr, "/status", None);
    assert_eq!(unauth, 401, "{body}");

    let (ok, body) = http_get(addr, "/status", Some(token));
    assert_eq!(ok, 200, "{body}");
}
