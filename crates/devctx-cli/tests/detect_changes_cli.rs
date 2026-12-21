//! End-to-end `detect_changes`: CLI, HTTP `POST /detect_changes`, and MCP.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod common;

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("devctx_detect_it_{tag}_{}", std::process::id()));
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
        common::reap_servers_under(&self.0);
        let _ = Command::new(env!("CARGO_BIN_EXE_devctx"))
            .env("DEVCTX_HOME", self.home())
            .args(["serve", "--central", "--stop"])
            .output();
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
    let root = tmp.0.join("demo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join(".gitignore"), ".devctx/\n").unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn helper() -> i32 {\n    1\n}\n\npub fn caller() -> i32 {\n    helper()\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn helper_works() {\n        let got = helper();\n        assert_eq!(got, 1);\n    }\n}\n",
    )
    .unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "init"]);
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
    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env("DEVCTX_NO_AUTOSERVE", "1")
        .current_dir(&root)
        .args(["index"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "index failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    root
}

fn detect_json(tmp: &Tmp, root: &Path, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["detect-changes", "--format", "json"];
    args.extend_from_slice(extra);
    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .current_dir(root)
        .args(&args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "detect-changes failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("json: {e}\n{}", String::from_utf8_lossy(&out.stdout)))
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

fn http_post(addr: &str, path: &str, token: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).unwrap();
    let status = buf
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let payload = buf.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, payload)
}

fn call_mcp(home: &Path, cwd: &Path, args: serde_json::Value) -> serde_json::Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", home)
        .current_dir(cwd)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let init = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"#,
        r#""2024-11-05","capabilities":{},"clientInfo":{"name":"it","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
    );
    let call = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"detect_changes","arguments":{args}}}}}"#
    );
    stdin.write_all(init.as_bytes()).unwrap();
    stdin.write_all(call.as_bytes()).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let result = loop {
        let Some(Ok(line)) = lines.next() else {
            let _ = child.kill();
            panic!("MCP closed before answering detect_changes");
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if msg.get("id").and_then(|v| v.as_u64()) != Some(2) {
            continue;
        }
        if let Some(err) = msg.get("error") {
            panic!("detect_changes error: {err}");
        }
        break msg["result"].clone();
    };
    drop(stdin);
    let _ = child.wait();
    let text = result["content"][0]["text"].as_str().unwrap_or("");
    serde_json::from_str(text).unwrap_or(result)
}

#[test]
fn detect_changes_cli_http_and_mcp() {
    let tmp = Tmp::new("e2e");
    let root = project(&tmp);

    let clean = detect_json(&tmp, &root, &[]);
    assert!(
        clean["changed_files"].as_array().unwrap().is_empty(),
        "{clean}"
    );
    assert_eq!(clean["risk"]["level"], "low", "{clean}");

    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn helper() -> i32 {\n    2\n}\n\npub fn caller() -> i32 {\n    helper()\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn helper_works() {\n        let got = helper();\n        assert_eq!(got, 1);\n    }\n}\n",
    )
    .unwrap();

    let dirty = detect_json(&tmp, &root, &[]);
    assert!(
        dirty["changed_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "src/lib.rs"),
        "{dirty}"
    );
    assert!(
        dirty["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str().is_some_and(|n| n.contains("helper"))),
        "{dirty}"
    );
    assert!(
        dirty["impacted_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str().is_some_and(|n| n.contains("caller"))),
        "{dirty}"
    );
    assert!(
        dirty["affected_tests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["symbol"]
                .as_str()
                .is_some_and(|n| n.contains("helper_works"))),
        "{dirty}"
    );

    git(&root, &["add", "src/lib.rs"]);
    let staged = detect_json(&tmp, &root, &["--staged"]);
    assert!(
        staged["changed_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "src/lib.rs"),
        "{staged}"
    );
    git(&root, &["commit", "-q", "-m", "edit helper"]);
    let range = detect_json(&tmp, &root, &["--base", "HEAD~1", "--target", "HEAD"]);
    assert!(
        range["changed_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "src/lib.rs"),
        "{range}"
    );

    let bad = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .current_dir(&root)
        .args(["detect-changes", "--depth", "9"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(err.contains("depth must be"), "{err}");

    let info = wait_for_serve_json(&root);
    let token = info["token"].as_str().expect("token");
    let addr = info["addr"].as_str().expect("addr");
    let (status, body) = http_post(addr, "/detect_changes", token, r#"{"depth":9}"#);
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("depth must be"), "{body}");
    let (status, body) = http_post(addr, "/detect_changes", token, r#"{"base":"--exec=id"}"#);
    assert_eq!(status, 400, "{body}");
    let (status, body) = http_post(addr, "/detect_changes", token, "{}");
    assert_eq!(status, 200, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["risk"]["level"], "low", "{v}");

    let mcp = call_mcp(&tmp.home(), &root, serde_json::json!({}));
    assert_eq!(mcp["risk"]["level"], "low", "{mcp}");
}
