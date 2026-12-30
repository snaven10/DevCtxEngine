//! `compress` in the serve: walk the work tree (ignore rules + sandbox),
//! parse with tree-sitter, rank with the repo-map graph when it is current,
//! and draw the signatures-only view.

use std::path::{Component, Path, PathBuf};

use devctx_index::{build_exclude, path_kept_out_of_index, GitRepo};
use devctx_store::Store;

use super::{graph_branch, pick_graph_branch, AppState, BranchChoice};
use crate::compress::{apply_scores, compress_source, path_selected, render, CompressQuery};
use crate::repo_map::{file_scores, MapGraph};

/// Files larger than this are skipped: a generated blob, not orientation.
const MAX_FILE_BYTES: u64 = 1_000_000;

/// A minified line is longer than any line a person writes.
const MINIFIED_LINE: usize = 1_000;

/// `compress` for a bound project.
pub fn compress_on_state(state: &AppState, q: &CompressQuery) -> Result<String, String> {
    q.validate()?;
    let root = GitRepo::open(&state.root)
        .map(|g| g.root().to_path_buf())
        .unwrap_or_else(|_| state.root.clone());
    let files = collect_views(&root, &state.cfg.indexing.effective_excludes(), q)?;
    let (files, how, tail) = rank_with_state(state, files, q)?;
    let budget = env_budget();
    Ok(render(files, q, budget, &how, &tail))
}

/// [`compress_on_state`] for a caller that holds a store but no [`AppState`].
pub fn compress_at(
    store: Option<&Store>,
    root: &Path,
    default_branch: Option<&str>,
    exclude: &[String],
    q: &CompressQuery,
) -> Result<String, String> {
    q.validate()?;
    let git_root = GitRepo::open(root)
        .map(|g| g.root().to_path_buf())
        .unwrap_or_else(|_| root.to_path_buf());
    let files = collect_views(&git_root, exclude, q)?;
    let (files, how, tail) = match store {
        Some(store) => rank_with_store(store, &git_root, default_branch, files, q),
        None => (files, "listed by path (no index)".to_string(), Vec::new()),
    };
    Ok(render(files, q, env_budget(), &how, &tail))
}

fn env_budget() -> usize {
    std::env::var("DEVCTX_MAX_OUTPUT_TOKENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8000)
}

fn rank_with_state(
    state: &AppState,
    files: Vec<crate::compress::FileView>,
    q: &CompressQuery,
) -> Result<(Vec<crate::compress::FileView>, String, Vec<String>), String> {
    let store = match state.open_store() {
        Ok(s) => s,
        Err(_) => {
            return Ok((files, "listed by path (no index)".to_string(), Vec::new()));
        }
    };
    let chosen = match graph_branch(state, &store) {
        Ok(c) => c,
        Err(_) => {
            return Ok((
                files,
                "listed by path (index unavailable)".to_string(),
                Vec::new(),
            ));
        }
    };
    Ok(rank_chosen(files, q, &chosen, || {
        state.repo_map_graph(&store, &chosen)
    }))
}

fn rank_with_store(
    store: &Store,
    root: &Path,
    default_branch: Option<&str>,
    files: Vec<crate::compress::FileView>,
    q: &CompressQuery,
) -> (Vec<crate::compress::FileView>, String, Vec<String>) {
    let Ok(git) = GitRepo::open(root) else {
        return (files, "listed by path (no git)".to_string(), Vec::new());
    };
    let repo_path = git.root().to_string_lossy().into_owned();
    let chosen = pick_graph_branch(
        store,
        &git.short_name(),
        &repo_path,
        &git.branch(),
        default_branch,
    );
    let Ok(chosen) = chosen.ready() else {
        return (
            files,
            "listed by path (index unavailable)".to_string(),
            Vec::new(),
        );
    };
    rank_chosen(files, q, &chosen, || {
        super::repo_map::load(store, &chosen.repo, &chosen.branch).map(std::sync::Arc::new)
    })
}

fn rank_chosen(
    mut files: Vec<crate::compress::FileView>,
    q: &CompressQuery,
    chosen: &BranchChoice,
    load: impl FnOnce() -> Result<std::sync::Arc<MapGraph>, String>,
) -> (Vec<crate::compress::FileView>, String, Vec<String>) {
    let mut tail = Vec::new();
    if let Some(f) = &chosen.fallback {
        tail.push(format!(
            "[devctx] branch_fallback: {}",
            f.to_json()["why"]
                .as_str()
                .unwrap_or("answered from another branch")
        ));
    }
    match load() {
        Ok(graph) => {
            let scores = file_scores(&graph, &q.as_map_query());
            apply_scores(&mut files, &scores);
            let how = if q.focus_files.is_empty()
                && q.focus_symbols.is_empty()
                && q.query.as_deref().unwrap_or("").trim().is_empty()
            {
                "ranked by global PageRank"
            } else {
                "ranked by PageRank personalized to the focus"
            };
            (files, how.to_string(), tail)
        }
        Err(_) => (
            files,
            "listed by path (symbol graph unavailable; ranking skipped)".to_string(),
            tail,
        ),
    }
}

fn collect_views(
    root: &Path,
    exclude: &[String],
    q: &CompressQuery,
) -> Result<Vec<crate::compress::FileView>, String> {
    let listed = list_files(root)?;
    let ignore = build_exclude(exclude);
    let path = q.path.as_deref();
    let glob = q.glob.as_deref();
    if let Some(p) = path {
        refuse_outside(root, p)?;
    }

    // A literal file path: that one file, sandbox-checked.
    if let Some(p) = path
        .map(str::trim)
        .filter(|s| !s.is_empty() && !crate::compress::is_glob(s))
    {
        let rel = repo_relative(root, p)?;
        let full = root.join(&rel);
        if full.is_file() {
            if path_kept_out_of_index(&rel, &ignore) {
                return Err(format!("{rel} is kept out by ignore rules"));
            }
            return Ok(read_one(root, &rel, q, true)?.into_iter().collect());
        }
        if !full.is_dir()
            && !listed
                .iter()
                .any(|f| f == &rel || f.starts_with(&format!("{rel}/")))
        {
            return Err(format!(
                "{rel} is not a file or directory of this repository"
            ));
        }
    }

    let mut out = Vec::new();
    for rel in listed {
        if path_kept_out_of_index(&rel, &ignore) {
            continue;
        }
        if !path_selected(&rel, path, glob) {
            continue;
        }
        if let Some(lang) = q
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let got = file_language(&rel);
            if !got.eq_ignore_ascii_case(lang) {
                continue;
            }
        }
        if let Some(view) = read_one(root, &rel, q, false)? {
            out.push(view);
        }
    }
    Ok(out)
}

fn read_one(
    root: &Path,
    rel: &str,
    q: &CompressQuery,
    strict: bool,
) -> Result<Option<crate::compress::FileView>, String> {
    if let Some(lang) = q
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !file_language(rel).eq_ignore_ascii_case(lang) {
            return Ok(None);
        }
    }
    let full = match resolve_inside(root, rel) {
        Ok(p) => p,
        Err(e) => {
            if strict {
                return Err(e);
            }
            // A vanished file, a broken symlink, or a link out of the repo:
            // skip it and keep drawing the rest of the skeleton.
            return Ok(None);
        }
    };
    let meta = match std::fs::metadata(&full) {
        Ok(m) => m,
        Err(e) => {
            if strict {
                return Err(format!("reading {rel}: {e}"));
            }
            return Ok(None);
        }
    };
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Ok(None);
    }
    let bytes = match std::fs::read(&full) {
        Ok(b) => b,
        Err(e) => {
            if strict {
                return Err(format!("reading {rel}: {e}"));
            }
            return Ok(None);
        }
    };
    let Ok(source) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    if looks_generated(rel, &source) {
        return Ok(None);
    }
    Ok(compress_source(rel, &source))
}

fn looks_generated(path: &str, content: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name.contains(".min.") || name.contains(".bundle.") || name.ends_with("-lock.json") {
        return true;
    }
    content.lines().any(|l| l.len() > MINIFIED_LINE)
}

fn file_language(path: &str) -> String {
    let ext = path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    devctx_index::lang_for_extension(&ext.to_ascii_lowercase())
        .map(|l| l.name().to_string())
        .unwrap_or_default()
}

fn list_files(root: &Path) -> Result<Vec<String>, String> {
    if let Ok(git) = GitRepo::open(root) {
        let changes = git.changes(None).map_err(|e| e.to_string())?;
        let mut files: Vec<String> = changes
            .into_iter()
            .filter_map(|c| match c {
                devctx_index::Change::Added(p) | devctx_index::Change::Modified(p) => Some(p),
                devctx_index::Change::Deleted(_) => None,
                devctx_index::Change::Renamed { to, .. } => Some(to),
            })
            .collect();
        files.sort();
        files.dedup();
        return Ok(files);
    }
    // Not a git repository: walk, honouring .gitignore.
    let mut files = Vec::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .build();
    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(root) {
            files.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    files.sort();
    Ok(files)
}

fn refuse_outside(root: &Path, asked: &str) -> Result<(), String> {
    let trimmed = asked.trim();
    if crate::compress::is_glob(trimmed) {
        if trimmed.split(['/', '\\']).any(|c| c == "..") {
            return Err(format!(
                "{asked} is outside this repository: pass a repo-relative path, without `..`"
            ));
        }
        return Ok(());
    }
    let _ = repo_relative(root, trimmed)?;
    Ok(())
}

/// Same sandbox as `read_file`: stay inside `root` after `..` and symlinks.
fn resolve_inside(root: &Path, path: &str) -> Result<PathBuf, String> {
    let outside =
        || format!("{path} is outside this repository: pass a repo-relative path, without `..`");
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("path is required: a repo-relative path inside this repository".into());
    }
    let requested = Path::new(trimmed);
    if requested
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(outside());
    }
    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        root.join(requested)
    };
    let canonical_root = root
        .canonicalize()
        .map_err(|e| format!("resolving the repository root {}: {e}", root.display()))?;
    let canonical_target = match candidate.canonicalize() {
        Ok(p) => p,
        Err(e) => {
            if requested.is_absolute()
                && !requested.starts_with(root)
                && !requested.starts_with(&canonical_root)
            {
                return Err(outside());
            }
            return Err(format!("reading {}: {e}", candidate.display()));
        }
    };
    if !canonical_target.starts_with(&canonical_root) {
        return Err(outside());
    }
    Ok(canonical_target)
}

fn repo_relative(root: &Path, file: &str) -> Result<String, String> {
    let f = file.trim().replace('\\', "/");
    let outside =
        || format!("{file} is outside this repository: pass a repo-relative path, without `..`");
    let p = Path::new(&f);
    if p.components().any(|c| c == Component::ParentDir) {
        return Err(outside());
    }
    let rel: PathBuf = if p.is_absolute() {
        let canonical_root = root.canonicalize().ok();
        let lexical = std::iter::once(root)
            .chain(canonical_root.as_deref())
            .find_map(|r| p.strip_prefix(r).ok().map(Path::to_path_buf));
        match lexical {
            Some(r) => r,
            None => match (p.canonicalize(), canonical_root) {
                (Ok(c), Some(r)) => c
                    .strip_prefix(&r)
                    .map(Path::to_path_buf)
                    .map_err(|_| outside())?,
                _ => return Err(outside()),
            },
        }
    } else {
        PathBuf::from(&f)
    };
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(x) => parts.push(x.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return Err(outside()),
        }
    }
    if parts.is_empty() {
        return Ok(String::new()); // whole repo
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::CompressQuery;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devctx_compress_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_init(dir: &Path) {
        let ok = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git init {}", dir.display());
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn draw(dir: &Path, q: CompressQuery) -> String {
        compress_at(None, dir, None, &[], &q).unwrap()
    }

    #[test]
    fn walk_elides_bodies_and_honours_a_folder() {
        let dir = tmp();
        git_init(&dir);
        write(
            &dir,
            "src/lib.rs",
            "pub fn keep() {\n    let secret = 1;\n}\n",
        );
        write(
            &dir,
            "tests/other.rs",
            "pub fn skip_me() {\n    let hidden = 2;\n}\n",
        );
        let out = draw(
            &dir,
            CompressQuery {
                path: Some("src".into()),
                max_tokens: Some(8000),
                ..Default::default()
            },
        );
        assert!(out.contains("src/lib.rs"), "{out}");
        assert!(out.contains("pub fn keep()"), "{out}");
        assert!(out.contains('…'), "{out}");
        assert!(!out.contains("secret"), "{out}");
        assert!(!out.contains("tests/other.rs"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_and_language_filter_the_walk() {
        let dir = tmp();
        git_init(&dir);
        write(&dir, "src/a.rs", "pub fn rust_fn() {}\n");
        write(&dir, "src/b.py", "def py_fn():\n    return 1\n");
        let rust = draw(
            &dir,
            CompressQuery {
                glob: Some("**/*.rs".into()),
                max_tokens: Some(8000),
                ..Default::default()
            },
        );
        assert!(rust.contains("src/a.rs"), "{rust}");
        assert!(!rust.contains("src/b.py"), "{rust}");
        let py = draw(
            &dir,
            CompressQuery {
                language: Some("python".into()),
                max_tokens: Some(8000),
                ..Default::default()
            },
        );
        assert!(py.contains("src/b.py"), "{py}");
        assert!(!py.contains("src/a.rs"), "{py}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gitignore_and_default_excludes_are_honoured() {
        let dir = tmp();
        git_init(&dir);
        write(&dir, ".gitignore", "ignored.rs\n");
        write(&dir, "kept.rs", "pub fn kept() {}\n");
        write(&dir, "ignored.rs", "pub fn ignored() {}\n");
        write(&dir, "node_modules/pkg.rs", "pub fn vendored() {}\n");
        let excludes: Vec<String> = devctx_core::config::DEFAULT_EXCLUDES
            .iter()
            .map(|s| s.to_string())
            .collect();
        let out = compress_at(
            None,
            &dir,
            None,
            &excludes,
            &CompressQuery {
                max_tokens: Some(8000),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out.contains("kept.rs"), "{out}");
        assert!(!out.contains("ignored.rs"), "{out}");
        assert!(!out.contains("node_modules"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_outside_the_repo_is_refused() {
        let dir = tmp();
        git_init(&dir);
        write(&dir, "a.rs", "pub fn a() {}\n");
        let err = compress_at(
            None,
            &dir,
            None,
            &[],
            &CompressQuery {
                path: Some("../secret".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("outside"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_tracked_file_is_skipped() {
        let dir = tmp();
        git_init(&dir);
        write(&dir, "gone.rs", "pub fn gone() {}\n");
        write(&dir, "stay.rs", "pub fn stay() {}\n");
        let added = Command::new("git")
            .args(["add", "gone.rs", "stay.rs"])
            .current_dir(&dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(added, "git add");
        fs::remove_file(dir.join("gone.rs")).unwrap();
        let out = draw(
            &dir,
            CompressQuery {
                max_tokens: Some(8000),
                ..Default::default()
            },
        );
        assert!(out.contains("stay.rs"), "{out}");
        assert!(!out.contains("gone.rs"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }
}
