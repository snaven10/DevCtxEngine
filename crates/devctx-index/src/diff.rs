//! Unified-diff parsing and safe git-ref handling for `detect_changes`.
//!
//! Git is invoked with validated refs and `--end-of-options` so a caller
//! cannot inject flags such as `--exec=…`. Hunks come from `git diff -U0`.

use std::path::Path;

use crate::error::{IndexError, Result};
use crate::git::GitRepo;

/// How a path changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeStatus {
    /// New path.
    Added,
    /// Existing path edited.
    Modified,
    /// Path removed.
    Deleted,
    /// Path moved (and possibly edited).
    Renamed,
    /// Present in the work tree, not tracked, not ignored.
    Untracked,
}

impl FileChangeStatus {
    /// The JSON / CLI name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Untracked => "untracked",
        }
    }
}

/// One `-U0` hunk: old and new line ranges (1-based starts; count 0 = empty).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffHunk {
    /// First old line, or the line after which a pure insertion sits.
    pub old_start: u32,
    /// Old line count.
    pub old_count: u32,
    /// First new line, or the line after which a pure deletion sits.
    pub new_start: u32,
    /// New line count.
    pub new_count: u32,
}

impl DiffHunk {
    /// Inclusive ranges this hunk touches on the indexed (old) and current
    /// (new) sides. A zero-count side still names the adjacent line so a
    /// one-line insertion inside a function maps to that function.
    pub fn line_spans(&self) -> Vec<(i32, i32)> {
        let mut out = Vec::new();
        if let Some(span) = span(self.old_start, self.old_count) {
            out.push(span);
        }
        if let Some(span) = span(self.new_start, self.new_count) {
            if out.last() != Some(&span) {
                out.push(span);
            }
        }
        out
    }

    /// Added plus deleted lines (`-U0` counts).
    pub fn changed_lines(&self) -> u32 {
        self.old_count.saturating_add(self.new_count)
    }
}

fn span(start: u32, count: u32) -> Option<(i32, i32)> {
    if count == 0 {
        if start == 0 {
            return Some((1, 1));
        }
        let line = start as i32;
        return Some((line, line));
    }
    let lo = start.max(1) as i32;
    let hi = (start + count - 1) as i32;
    Some((lo, hi.max(lo)))
}

/// One file in a parsed diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// Path on the new side (old path when deleted).
    pub path: String,
    /// Previous path of a rename.
    pub old_path: Option<String>,
    /// Change kind.
    pub status: FileChangeStatus,
    /// Git reported a binary difference (no hunks).
    pub binary: bool,
    /// `-U0` hunks.
    pub hunks: Vec<DiffHunk>,
}

impl FileDiff {
    /// Lines added plus deleted, or the file length for an untracked file
    /// whose hunks were filled in by the caller.
    pub fn changed_line_count(&self) -> u32 {
        self.hunks.iter().map(DiffHunk::changed_lines).sum()
    }
}

/// Which git comparison to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffSpec {
    /// Work tree (and index) against `base` (usually `HEAD`).
    WorkTree {
        /// Git ref the work tree is compared to.
        base: String,
    },
    /// Index against `base` (`git diff --cached`).
    Staged {
        /// Git ref the index is compared to.
        base: String,
    },
    /// Two refs: `base..target`.
    Range {
        /// Older ref.
        base: String,
        /// Newer ref.
        target: String,
    },
}

/// Reject a ref that could be read as a git flag or that is not a single
/// revision (`HEAD`, `main`, a SHA, `HEAD~1`, `refs/heads/x`).
pub fn validate_git_ref(r: &str) -> std::result::Result<(), String> {
    let r = r.trim();
    if r.is_empty() {
        return Err("detect_changes: invalid git ref: empty".into());
    }
    if r.starts_with('-') {
        return Err(format!(
            "detect_changes: invalid git ref: {r:?} looks like a flag"
        ));
    }
    if r.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "detect_changes: invalid git ref: {r:?} contains whitespace or control characters"
        ));
    }
    if r.contains("..") {
        return Err(format!(
            "detect_changes: invalid git ref: {r:?} is a range; pass base and target separately"
        ));
    }
    if r.contains('\\') {
        return Err(format!(
            "detect_changes: invalid git ref: {r:?} is not a revision"
        ));
    }
    Ok(())
}

/// Parse `git diff -U0` (and optional `--name-status`) into per-file hunks.
pub fn parse_unified_diff(diff: &str) -> Vec<FileDiff> {
    let mut files = Vec::new();
    let mut cur: Option<FileDiff> = None;

    let flush = |files: &mut Vec<FileDiff>, cur: &mut Option<FileDiff>| {
        if let Some(f) = cur.take() {
            files.push(f);
        }
    };

    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(&mut files, &mut cur);
            let (old, new) = parse_diff_git_paths(rest);
            cur = Some(FileDiff {
                path: new.clone().or(old.clone()).unwrap_or_default(),
                old_path: match (&old, &new) {
                    (Some(o), Some(n)) if o != n => Some(o.clone()),
                    _ => None,
                },
                status: FileChangeStatus::Modified,
                binary: false,
                hunks: Vec::new(),
            });
            continue;
        }
        let Some(file) = cur.as_mut() else {
            continue;
        };
        if line.starts_with("new file mode ") {
            file.status = FileChangeStatus::Added;
        } else if line.starts_with("deleted file mode ") {
            file.status = FileChangeStatus::Deleted;
        } else if let Some(from) = line.strip_prefix("rename from ") {
            file.old_path = Some(unquote_path(from));
            file.status = FileChangeStatus::Renamed;
        } else if let Some(to) = line.strip_prefix("rename to ") {
            file.path = unquote_path(to);
            file.status = FileChangeStatus::Renamed;
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            file.binary = true;
        } else if let Some(p) = line.strip_prefix("--- ") {
            let p = strip_ab_prefix(&unquote_path(p));
            if p == "/dev/null" {
                file.status = FileChangeStatus::Added;
            }
        } else if let Some(p) = line.strip_prefix("+++ ") {
            let p = strip_ab_prefix(&unquote_path(p));
            if p == "/dev/null" {
                file.status = FileChangeStatus::Deleted;
            } else if !p.is_empty() {
                file.path = p;
            }
        } else if let Some(h) = parse_hunk_header(line) {
            file.hunks.push(h);
        }
    }
    flush(&mut files, &mut cur);
    files.retain(|f| !f.path.is_empty());
    files
}

fn parse_hunk_header(line: &str) -> Option<DiffHunk> {
    let rest = line.strip_prefix("@@ ")?;
    let rest = rest.split(" @@").next()?;
    let mut parts = rest.split_whitespace();
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let (old_start, old_count) = parse_range(old)?;
    let (new_start, new_count) = parse_range(new)?;
    Some(DiffHunk {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

fn parse_range(s: &str) -> Option<(u32, u32)> {
    match s.split_once(',') {
        Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
        None => Some((s.parse().ok()?, 1)),
    }
}

fn parse_diff_git_paths(rest: &str) -> (Option<String>, Option<String>) {
    let rest = rest.trim();
    if rest.starts_with('"') {
        // "a/foo" "b/bar" — take quoted strings.
        let mut paths = Vec::new();
        let mut chars = rest.chars().peekable();
        while chars.peek().is_some() {
            while chars.peek() == Some(&' ') {
                chars.next();
            }
            if chars.peek() != Some(&'"') {
                break;
            }
            chars.next();
            let mut s = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(n) = chars.next() {
                        s.push(n);
                    }
                } else if c == '"' {
                    break;
                } else {
                    s.push(c);
                }
            }
            paths.push(strip_ab_prefix(&s));
        }
        return (paths.first().cloned(), paths.get(1).cloned());
    }
    // Unquoted: `a/path b/path`. Paths with spaces are rare without quotes;
    // split on ` b/` which git always writes for the second path.
    if let Some(idx) = rest.find(" b/") {
        let old = strip_ab_prefix(&rest[..idx]);
        let new = strip_ab_prefix(&rest[idx + 1..]);
        return (Some(old), Some(new));
    }
    (None, None)
}

fn unquote_path(s: &str) -> String {
    let s = s.trim();
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        let inner = &s[1..s.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        s.to_string()
    }
}

fn strip_ab_prefix(p: &str) -> String {
    p.strip_prefix("a/")
        .or_else(|| p.strip_prefix("b/"))
        .unwrap_or(p)
        .to_string()
}

/// Apply `--name-status -M` onto parsed files so status/rename stay accurate
/// even when a rename has no hunks.
pub fn apply_name_status(files: &mut Vec<FileDiff>, name_status: &str) {
    for line in name_status.lines().filter(|l| !l.is_empty()) {
        let parts: Vec<&str> = line.split('\t').collect();
        let Some(status) = parts.first() else {
            continue;
        };
        let code = status.chars().next().unwrap_or(' ');
        match code {
            'A' => {
                if let Some(p) = parts.get(1) {
                    upsert_status(files, p, FileChangeStatus::Added, None);
                }
            }
            'M' | 'T' => {
                if let Some(p) = parts.get(1) {
                    upsert_status(files, p, FileChangeStatus::Modified, None);
                }
            }
            'D' => {
                if let Some(p) = parts.get(1) {
                    upsert_status(files, p, FileChangeStatus::Deleted, None);
                }
            }
            'R' | 'C' => {
                if let (Some(from), Some(to)) = (parts.get(1), parts.get(2)) {
                    if let Some(f) = files.iter_mut().find(|f| f.path == *to) {
                        f.status = if code == 'R' {
                            FileChangeStatus::Renamed
                        } else {
                            FileChangeStatus::Added
                        };
                        f.old_path = Some((*from).to_string());
                    } else {
                        files.push(FileDiff {
                            path: (*to).to_string(),
                            old_path: Some((*from).to_string()),
                            status: if code == 'R' {
                                FileChangeStatus::Renamed
                            } else {
                                FileChangeStatus::Added
                            },
                            binary: false,
                            hunks: Vec::new(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

fn upsert_status(
    files: &mut Vec<FileDiff>,
    path: &str,
    status: FileChangeStatus,
    old: Option<String>,
) {
    if let Some(f) = files.iter_mut().find(|f| f.path == path) {
        f.status = status;
        if old.is_some() {
            f.old_path = old;
        }
    } else {
        files.push(FileDiff {
            path: path.to_string(),
            old_path: old,
            status,
            binary: false,
            hunks: Vec::new(),
        });
    }
}

/// Treat an untracked file as an added file spanning every line.
pub fn untracked_file_diff(path: &str, content: Option<&str>) -> FileDiff {
    let lines = content
        .map(|c| c.lines().count().max(1) as u32)
        .unwrap_or(0);
    let hunks = if lines == 0 {
        Vec::new()
    } else {
        vec![DiffHunk {
            old_start: 0,
            old_count: 0,
            new_start: 1,
            new_count: lines,
        }]
    };
    FileDiff {
        path: path.to_string(),
        old_path: None,
        status: FileChangeStatus::Untracked,
        binary: content.is_none(),
        hunks,
    }
}

impl GitRepo {
    /// Resolve `r` to a commit SHA after [`validate_git_ref`].
    pub fn resolve_commit(&self, r: &str) -> Result<String> {
        validate_git_ref(r).map_err(|e| IndexError::Git("rev-parse".into(), e))?;
        let spec = format!("{r}^{{commit}}");
        let out = run_git(
            self.root(),
            &["rev-parse", "--verify", "--end-of-options", &spec],
        )
        .map_err(|_| {
            IndexError::Git(
                "rev-parse".into(),
                format!("detect_changes: invalid git ref: {r}"),
            )
        })?;
        let sha = out.trim().to_string();
        if sha.is_empty() {
            return Err(IndexError::Git(
                "rev-parse".into(),
                format!("detect_changes: invalid git ref: {r}"),
            ));
        }
        Ok(sha)
    }

    /// `git diff -U0` plus `--name-status` for `spec`, with refs already
    /// resolved to SHAs so they cannot be flags.
    pub fn detect_diff(&self, spec: &DiffSpec) -> Result<Vec<FileDiff>> {
        let (name_status, unified) = match spec {
            DiffSpec::WorkTree { base } => {
                let sha = self.resolve_commit(base)?;
                (
                    run_git(
                        self.root(),
                        &[
                            "diff",
                            "--name-status",
                            "-M",
                            "--end-of-options",
                            &sha,
                            "--",
                        ],
                    )?,
                    run_git(
                        self.root(),
                        &[
                            "diff",
                            "-U0",
                            "--no-color",
                            "--no-ext-diff",
                            "-M",
                            "--end-of-options",
                            &sha,
                            "--",
                        ],
                    )?,
                )
            }
            DiffSpec::Staged { base } => {
                let sha = self.resolve_commit(base)?;
                (
                    run_git(
                        self.root(),
                        &[
                            "diff",
                            "--cached",
                            "--name-status",
                            "-M",
                            "--end-of-options",
                            &sha,
                            "--",
                        ],
                    )?,
                    run_git(
                        self.root(),
                        &[
                            "diff",
                            "--cached",
                            "-U0",
                            "--no-color",
                            "--no-ext-diff",
                            "-M",
                            "--end-of-options",
                            &sha,
                            "--",
                        ],
                    )?,
                )
            }
            DiffSpec::Range { base, target } => {
                let a = self.resolve_commit(base)?;
                let b = self.resolve_commit(target)?;
                (
                    run_git(
                        self.root(),
                        &[
                            "diff",
                            "--name-status",
                            "-M",
                            "--end-of-options",
                            &a,
                            &b,
                            "--",
                        ],
                    )?,
                    run_git(
                        self.root(),
                        &[
                            "diff",
                            "-U0",
                            "--no-color",
                            "--no-ext-diff",
                            "-M",
                            "--end-of-options",
                            &a,
                            &b,
                            "--",
                        ],
                    )?,
                )
            }
        };
        let mut files = parse_unified_diff(&unified);
        apply_name_status(&mut files, &name_status);
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = devctx_core::clean_git_env(&mut std::process::Command::new("git"))
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(IndexError::Git(
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_flag_like_and_range_refs() {
        assert!(validate_git_ref("--exec=touch").is_err());
        assert!(validate_git_ref("-p").is_err());
        assert!(validate_git_ref("main..HEAD").is_err());
        assert!(validate_git_ref("HEAD").is_ok());
        assert!(validate_git_ref("main").is_ok());
        assert!(validate_git_ref("abc1234").is_ok());
        assert!(validate_git_ref("HEAD~1").is_ok());
    }

    #[test]
    fn parses_single_line_and_omitted_counts() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10 +10 @@
-old
+new
";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].status, FileChangeStatus::Modified);
        assert_eq!(
            files[0].hunks,
            [DiffHunk {
                old_start: 10,
                old_count: 1,
                new_start: 10,
                new_count: 1
            }]
        );
        assert_eq!(files[0].changed_line_count(), 2);
    }

    #[test]
    fn parses_multi_line_hunk() {
        let diff = "\
diff --git a/a.py b/a.py
--- a/a.py
+++ b/a.py
@@ -3,4 +3,5 @@
";
        let files = parse_unified_diff(diff);
        assert_eq!(files[0].hunks[0].old_count, 4);
        assert_eq!(files[0].hunks[0].new_count, 5);
        assert_eq!(files[0].hunks[0].line_spans(), vec![(3, 6), (3, 7)]);
    }

    #[test]
    fn parses_pure_deletion() {
        let diff = "\
diff --git a/gone.rs b/gone.rs
deleted file mode 100644
--- a/gone.rs
+++ /dev/null
@@ -1,3 +0,0 @@
-a
-b
-c
";
        let files = parse_unified_diff(diff);
        assert_eq!(files[0].status, FileChangeStatus::Deleted);
        assert_eq!(files[0].hunks[0].old_count, 3);
        assert_eq!(files[0].hunks[0].new_count, 0);
        assert_eq!(files[0].hunks[0].line_spans(), vec![(1, 3), (1, 1)]);
    }

    #[test]
    fn parses_rename_and_binary() {
        let diff = "\
diff --git a/old.rs b/new.rs
similarity index 90%
rename from old.rs
rename to new.rs
--- a/old.rs
+++ b/new.rs
@@ -2 +2 @@
-a
+b
diff --git a/pic.bin b/pic.bin
index 111..222 100644
Binary files a/pic.bin and b/pic.bin differ
";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].status, FileChangeStatus::Renamed);
        assert_eq!(files[0].old_path.as_deref(), Some("old.rs"));
        assert_eq!(files[0].path, "new.rs");
        assert!(files[1].binary);
        assert_eq!(files[1].path, "pic.bin");
        assert!(files[1].hunks.is_empty());
    }

    #[test]
    fn parses_added_file() {
        let diff = "\
diff --git a/new.rs b/new.rs
new file mode 100644
--- /dev/null
+++ b/new.rs
@@ -0,0 +1,2 @@
+fn a() {}
+fn b() {}
";
        let files = parse_unified_diff(diff);
        assert_eq!(files[0].status, FileChangeStatus::Added);
        assert_eq!(files[0].hunks[0].new_start, 1);
        assert_eq!(files[0].hunks[0].new_count, 2);
    }

    #[test]
    fn name_status_fills_rename_without_hunks() {
        let mut files = parse_unified_diff(
            "diff --git a/a.rs b/b.rs\nsimilarity index 100%\nrename from a.rs\nrename to b.rs\n",
        );
        apply_name_status(&mut files, "R100\ta.rs\tb.rs\n");
        assert_eq!(files[0].status, FileChangeStatus::Renamed);
        assert_eq!(files[0].path, "b.rs");
    }

    #[test]
    fn untracked_spans_the_file() {
        let f = untracked_file_diff("n.rs", Some("a\nb\n"));
        assert_eq!(f.status, FileChangeStatus::Untracked);
        assert_eq!(f.changed_line_count(), 2);
    }
}
