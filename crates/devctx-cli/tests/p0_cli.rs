//! P0 regressions: `memory-forget` / `memory-purge` while servers hold the
//! DuckDB lock, and `devctx tui` without a TTY.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("devctx_p0_it_{tag}_{}", std::process::id()));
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
        common::reap_servers_under(&self.0);
        let _ = Command::new(env!("CARGO_BIN_EXE_devctx"))
            .env("DEVCTX_HOME", self.home())
            .args(["serve", "--central", "--stop"])
            .output();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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

fn db_path(root: &Path) -> PathBuf {
    root.join(".devctx/state/index.duckdb")
}

struct Serve {
    child: Child,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_health(port: u16, log: &Path) {
    let t0 = Instant::now();
    loop {
        if let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            use std::io::{Read, Write};
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let req = "GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
            if s.write_all(req.as_bytes()).is_ok() {
                let mut buf = String::new();
                if s.read_to_string(&mut buf).is_ok() && buf.contains("200") {
                    return;
                }
            }
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "server on {port} never answered\n{}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start_serve(tmp: &Tmp, root: &Path) -> Serve {
    let port = free_port();
    let log = tmp.0.join(format!("serve-{port}.log"));
    let child = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env("DEVCTX_NO_AUTOSERVE", "1")
        .current_dir(root)
        .args(["serve", "--addr", &format!("127.0.0.1:{port}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).expect("creating the serve log"))
        .spawn()
        .expect("spawning serve");
    wait_health(port, &log);
    Serve { child }
}

fn start_central(tmp: &Tmp) -> Serve {
    let port = free_port();
    let log = tmp.0.join("central.log");
    std::fs::create_dir_all(tmp.home()).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env("DEVCTX_NO_AUTOSERVE", "1")
        .args(["serve", "--central", "--addr"])
        .arg(format!("127.0.0.1:{port}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).expect("creating the central log"))
        .spawn()
        .expect("spawning the central daemon");
    let adv = tmp.home().join("serve.json");
    let t0 = Instant::now();
    while !adv.exists() {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the central daemon never advertised\n{}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    Serve { child }
}

/// `devctx memory-forget` used to open the project DuckDB file and
/// `Central::open()` directly, which fails with `Conflicting lock` whenever
/// `serve` or the central daemon holds the file.
#[test]
fn memory_forget_succeeds_while_serve_and_central_hold_the_locks() {
    let tmp = Tmp::new("forget");
    let root = project(&tmp);
    let id = "mem_p0_forget_me";
    {
        let store = devctx_store::Store::open(&db_path(&root), 384).unwrap();
        store
            .upsert_memory(&devctx_store::Memory {
                id: id.into(),
                title: "t".into(),
                content: "c".into(),
                memory_type: "note".into(),
                project: "alpha".into(),
                ..Default::default()
            })
            .unwrap();
    }

    let _central = start_central(&tmp);
    let _serve = start_serve(&tmp, &root);

    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env("DEVCTX_NO_AUTOSERVE", "1")
        .current_dir(&root)
        .args(["memory-forget", id])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "memory-forget failed while servers held the locks:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("Forgot") && stdout.contains(id),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("Conflicting lock") && !stdout.contains("Conflicting lock"),
        "stdout: {stdout}\nstderr: {stderr}"
    );

    drop(_serve);
    drop(_central);
    let store = devctx_store::Store::open(&db_path(&root), 384).unwrap();
    assert!(
        store.get_memory(id).unwrap().is_none(),
        "the memory should be gone after forget"
    );
}

/// `devctx memory-purge` used to open the project DuckDB file directly, which
/// fails with `Conflicting lock` whenever `serve` holds the file.
#[test]
fn memory_purge_succeeds_while_serve_holds_the_lock() {
    let tmp = Tmp::new("purge");
    let root = project(&tmp);
    let id = "mem_p0_purge_me";
    let key = "wrong-key";
    {
        let store = devctx_store::Store::open(&db_path(&root), 384).unwrap();
        store
            .upsert_memory(&devctx_store::Memory {
                id: id.into(),
                title: "t".into(),
                content: "c".into(),
                memory_type: "note".into(),
                project: key.into(),
                ..Default::default()
            })
            .unwrap();
    }

    let _serve = start_serve(&tmp, &root);

    let dry = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env("DEVCTX_NO_AUTOSERVE", "1")
        .current_dir(&root)
        .args(["memory-purge", "--project", key, "--dry-run"])
        .output()
        .unwrap();
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    let dry_err = String::from_utf8_lossy(&dry.stderr);
    assert!(
        dry.status.success(),
        "memory-purge --dry-run failed while serve held the lock:\nstdout: {dry_out}\nstderr: {dry_err}"
    );
    assert!(
        dry_out.contains("would be deleted") && dry_out.contains(key),
        "stdout: {dry_out}\nstderr: {dry_err}"
    );
    assert!(
        !dry_err.contains("Conflicting lock") && !dry_out.contains("Conflicting lock"),
        "stdout: {dry_out}\nstderr: {dry_err}"
    );

    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env("DEVCTX_NO_AUTOSERVE", "1")
        .current_dir(&root)
        .args(["memory-purge", "--project", key])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "memory-purge failed while serve held the lock:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("Deleted") && stdout.contains(key),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("Conflicting lock") && !stdout.contains("Conflicting lock"),
        "stdout: {stdout}\nstderr: {stderr}"
    );

    drop(_serve);
    let store = devctx_store::Store::open(&db_path(&root), 384).unwrap();
    assert!(
        store.get_memory(id).unwrap().is_none(),
        "the memory should be gone after purge"
    );
}

/// `devctx tui` without a TTY must exit with a normal error, not panic (101).
#[test]
fn tui_without_a_tty_exits_with_a_clean_error() {
    let tmp = Tmp::new("tui");
    let root = project(&tmp);
    let out = Command::new(env!("CARGO_BIN_EXE_devctx"))
        .env("DEVCTX_HOME", tmp.home())
        .env("DEVCTX_NO_AUTOSERVE", "1")
        .current_dir(&root)
        .args(["tui"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !out.status.success(),
        "tui succeeded without a TTY:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_ne!(
        out.status.code(),
        Some(101),
        "tui panicked without a TTY:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("interactive terminal") || stderr.contains("TTY"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
}
