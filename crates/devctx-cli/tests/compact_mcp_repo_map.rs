//! Compact MCP output and token-budgeted `repo_map`: CLI, HTTP, and MCP.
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
        let dir = std::env::temp_dir().join(format!(
            "devctx_compact_map_it_{tag}_{}",
            std::process::id()
        ));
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
        "pub fn helper() -> i32 {\n    1\n}\n\npub fn caller() -> i32 {\n    helper()\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/extra.rs"),
        "pub fn extra() -> i32 {\n    2\n}\n",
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

fn run(tmp: &Tmp, root: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`devctx {}` failed:\n{}\n{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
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

fn http_get(addr: &str, path: &str, token: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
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

fn call_mcp_text(home: &Path, cwd: &Path, tool: &str, args: serde_json::Value) -> String {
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
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"{tool}","arguments":{args}}}}}"#
    );
    stdin.write_all(init.as_bytes()).unwrap();
    stdin.write_all(call.as_bytes()).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let text = loop {
        let Some(Ok(line)) = lines.next() else {
            let _ = child.kill();
            panic!("MCP closed before answering {tool}");
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if msg.get("id").and_then(|v| v.as_u64()) != Some(2) {
            continue;
        }
        if let Some(err) = msg.get("error") {
            panic!("{tool} error: {err}");
        }
        break msg["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
    };
    drop(stdin);
    let _ = child.wait();
    text
}

#[test]
fn repo_map_cli_http_mcp_and_compact_search() {
    let tmp = Tmp::new("e2e");
    let root = project(&tmp);

    let map = run(&tmp, &root, &["repo-map", "--max-tokens", "256"]);
    assert!(
        map.contains("src/lib.rs") || map.contains("helper"),
        "{map}"
    );
    assert!(tokens(&map) <= 256, "{} tokens:\n{map}", tokens(&map));
    assert!(map.contains("[devctx] repo map:"), "{map}");

    let alias = run(&tmp, &root, &["map", "--budget", "256"]);
    assert!(alias.contains("[devctx] repo map:"), "{alias}");

    let json = run(
        &tmp,
        &root,
        &["repo-map", "--max-tokens", "256", "--format", "json"],
    );
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["budget"]["max_tokens"], 256, "{v}");
    let text = v["text"].as_str().unwrap();
    assert!(tokens(text) <= 256, "{}", tokens(text));
    assert!(
        v["files"].as_array().unwrap().iter().any(|f| {
            f["path"]
                .as_str()
                .is_some_and(|p| p.contains("lib.rs") || p.contains("extra.rs"))
        }),
        "{v}"
    );

    let filtered = run(
        &tmp,
        &root,
        &["repo-map", "--paths", "src/extra.rs", "--max-tokens", "512"],
    );
    assert!(filtered.contains("src/extra.rs"), "{filtered}");
    assert!(!filtered.contains("src/lib.rs\n"), "{filtered}");

    let zero = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .current_dir(&root)
        .args(["repo-map", "--max-tokens", "0"])
        .output()
        .unwrap();
    assert!(!zero.status.success());
    let err = String::from_utf8_lossy(&zero.stderr);
    assert!(
        err.contains("max_tokens") || err.contains("budget"),
        "{err}"
    );

    let _ = run(&tmp, &root, &["status"]);
    let info = wait_for_serve_json(&root);
    let token = info["token"].as_str().expect("token");
    let addr = info["addr"].as_str().expect("addr");
    let (status, body) = http_get(addr, "/repo-map?max_tokens=0", token);
    assert_eq!(status, 400, "{body}");
    let (status, body) = http_get(addr, "/repo-map?max_tokens=256&format=json", token);
    assert_eq!(status, 200, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["budget"]["max_tokens"], 256, "{v}");
    assert!(tokens(v["text"].as_str().unwrap()) <= 256);

    let json_search = call_mcp_text(
        &tmp.home(),
        &root,
        "search",
        serde_json::json!({ "query": "helper", "limit": 5 }),
    );
    let parsed: serde_json::Value = serde_json::from_str(&json_search)
        .unwrap_or_else(|e| panic!("default search must stay JSON ({e}): {json_search}"));
    assert!(parsed.get("results").is_some(), "{parsed}");

    let compact = call_mcp_text(
        &tmp.home(),
        &root,
        "search",
        serde_json::json!({ "query": "helper", "limit": 5, "format": "compact" }),
    );
    assert!(
        serde_json::from_str::<serde_json::Value>(&compact).is_err(),
        "compact search must not be JSON: {compact}"
    );
    assert!(
        compact.contains("src/lib.rs") || compact.contains("helper"),
        "{compact}"
    );
    assert!(
        compact.len() < json_search.len(),
        "compact {} vs json {}",
        compact.len(),
        json_search.len()
    );

    let compact_symbol = call_mcp_text(
        &tmp.home(),
        &root,
        "read_symbol",
        serde_json::json!({ "name": "helper", "format": "compact" }),
    );
    assert!(compact_symbol.contains("helper"), "{compact_symbol}");
    assert!(compact_symbol.contains("src/lib.rs"), "{compact_symbol}");

    let map_mcp = call_mcp_text(
        &tmp.home(),
        &root,
        "repo_map",
        serde_json::json!({ "max_tokens": 256 }),
    );
    assert!(tokens(&map_mcp) <= 256, "{}:\n{map_mcp}", tokens(&map_mcp));

    let detect = call_mcp_text(
        &tmp.home(),
        &root,
        "detect_changes",
        serde_json::json!({ "format": "compact" }),
    );
    assert!(
        detect.contains("detect_changes") || detect.contains("risk:"),
        "{detect}"
    );
}
