//! Drive `devctx` against isolated sandboxes: index, serve, search.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::dataset::{self, Dataset};

/// Isolated environment for one evaluation run.
pub struct Sandbox {
    pub root: PathBuf,
    pub home: PathBuf,
    pub model_cache: PathBuf,
}

impl Sandbox {
    /// Open a sandbox. With `reuse`, an existing directory is kept.
    pub fn open(root: PathBuf, model_cache: PathBuf, reuse: bool) -> Result<Self> {
        if root.exists() && !reuse {
            fs::remove_dir_all(&root).with_context(|| format!("clearing {}", root.display()))?;
        }
        fs::create_dir_all(&root)?;
        let home = root.join("home");
        fs::create_dir_all(&home)?;
        Ok(Self {
            root,
            home,
            model_cache,
        })
    }
}

/// A running `devctx serve` for one project.
pub struct Server {
    child: Child,
    pub addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Locate the `devctx` binary: `--devctx`, then `DEVCTX`, then next to this
/// executable, then `PATH`.
pub fn find_devctx(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return absolutize(p);
    }
    if let Ok(p) = std::env::var("DEVCTX") {
        if !p.is_empty() {
            return absolutize(Path::new(&p));
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            let candidate = dir.join("devctx");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Ok(PathBuf::from("devctx"))
}

fn absolutize(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .with_context(|| format!("resolving {}", path.display()))
}

fn apply_env(cmd: &mut Command, sandbox: &Sandbox) {
    cmd.env("HOME", &sandbox.home)
        .env("DEVCTX_HOME", &sandbox.home)
        .env("DEVCTX_MODEL_CACHE", &sandbox.model_cache)
        .env("DEVCTX_NO_AUTO_COMPACT", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR");
}

fn run(
    devctx: &Path,
    sandbox: &Sandbox,
    cwd: &Path,
    args: &[&str],
    no_autoserve: bool,
) -> Result<String> {
    let mut cmd = Command::new(devctx);
    apply_env(&mut cmd, sandbox);
    if no_autoserve {
        cmd.env("DEVCTX_NO_AUTOSERVE", "1");
    }
    cmd.current_dir(cwd).args(args);
    let out = cmd
        .output()
        .with_context(|| format!("running {} {}", devctx.display(), args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "{} {} failed ({}):\n{}\n{}",
            devctx.display(),
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `git init` + commit so the indexer can see the tree.
pub fn git_init_commit(dir: &Path) -> Result<()> {
    git(dir, &["init", "-q", "-b", "main"])?;
    git(dir, &["config", "user.email", "eval@devctx.local"])?;
    git(dir, &["config", "user.name", "devctx-eval"])?;
    git(dir, &["add", "-A"])?;
    git(dir, &["commit", "-q", "-m", "eval corpus"])?;
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .with_context(|| format!("git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Materialize a retrieval corpus, init, index.
pub fn prepare_retrieval_repo(
    devctx: &Path,
    sandbox: &Sandbox,
    dataset: &Dataset,
    model: &str,
) -> Result<PathBuf> {
    let repo = sandbox.root.join("retrieval-corpus");
    if repo.join(".devctx").join("config.yaml").is_file()
        && repo
            .join(".devctx")
            .join("state")
            .join("index.duckdb")
            .is_file()
    {
        eprintln!("reuse indexed retrieval corpus {}", repo.display());
        return Ok(repo);
    }
    fs::create_dir_all(&repo)?;
    dataset::materialize_corpus(dataset, &repo)?;
    git_init_commit(&repo)?;
    init_and_index(devctx, sandbox, &repo, model)?;
    Ok(repo)
}

/// Clone this repository into the sandbox (session corpus) and index it.
pub fn prepare_session_repo(
    devctx: &Path,
    sandbox: &Sandbox,
    source: &Path,
    model: &str,
) -> Result<PathBuf> {
    let repo = sandbox.root.join("session-repo");
    if repo.join(".devctx").join("config.yaml").is_file()
        && repo
            .join(".devctx")
            .join("state")
            .join("index.duckdb")
            .is_file()
    {
        eprintln!("reuse indexed session repo {}", repo.display());
        return Ok(repo);
    }
    let out = Command::new("git")
        .args([
            "clone",
            "--local",
            "--no-hardlinks",
            source.to_str().context("session source path")?,
            repo.to_str().context("session dest path")?,
        ])
        .env_remove("GIT_DIR")
        .output()
        .context("git clone --local for the session corpus")?;
    if !out.status.success() {
        bail!("git clone failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    init_and_index(devctx, sandbox, &repo, model)?;
    Ok(repo)
}

fn init_and_index(devctx: &Path, sandbox: &Sandbox, repo: &Path, model: &str) -> Result<()> {
    eprintln!("init {}", repo.display());
    run(
        devctx,
        sandbox,
        repo,
        &["init", "--yes", "--model", model],
        true,
    )?;
    eprintln!("index --full {}", repo.display());
    run(devctx, sandbox, repo, &["index", "--full"], true)?;
    Ok(())
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

/// Start `devctx serve` and wait until `/health` answers.
pub fn start_server(devctx: &Path, sandbox: &Sandbox, repo: &Path) -> Result<Server> {
    let port = free_port()?;
    let addr = format!("127.0.0.1:{port}");
    let mut cmd = Command::new(devctx);
    apply_env(&mut cmd, sandbox);
    cmd.current_dir(repo)
        .args(["serve", "--addr", &addr, "--no-auto-sync"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = cmd.spawn().context("starting devctx serve")?;
    let mut server = Server {
        child,
        addr: addr.clone(),
    };
    wait_health(&addr, Duration::from_secs(60))?;
    // Detach stderr so a full pipe cannot stall the server.
    if let Some(mut err) = server.child.stderr.take() {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut err, &mut buf);
        });
    }
    Ok(server)
}

fn wait_health(addr: &str, timeout: Duration) -> Result<()> {
    let url = format!("http://{addr}/health");
    let start = Instant::now();
    while start.elapsed() < timeout {
        if ureq::get(&url)
            .timeout(Duration::from_secs(2))
            .call()
            .is_ok()
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(150));
    }
    bail!("devctx serve at {addr} did not become healthy");
}

/// POST `/search` and return the JSON body.
pub fn search(addr: &str, query: &str, mode: &str, limit: usize) -> Result<String> {
    let url = format!("http://{addr}/search");
    let body = serde_json::json!({
        "query": query,
        "limit": limit,
        "mode": mode,
        "rerank": false,
    });
    let resp = ureq::post(&url)
        .timeout(Duration::from_secs(120))
        .send_json(body)
        .with_context(|| format!("POST {url}"))?;
    resp.into_string().context("reading /search body")
}

/// File paths from a search JSON object, in rank order.
pub fn hit_files(json: &str) -> Result<Vec<String>> {
    let v: Value = serde_json::from_str(json).context("search JSON")?;
    let arr = v
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(arr
        .iter()
        .filter_map(|h| h.get("file").and_then(|f| f.as_str()).map(str::to_string))
        .collect())
}

/// Stop the project server if it is still advertised.
pub fn stop_server(devctx: &Path, sandbox: &Sandbox, repo: &Path) {
    let mut cmd = Command::new(devctx);
    apply_env(&mut cmd, sandbox);
    let _ = cmd.current_dir(repo).args(["serve", "--stop"]).output();
}
