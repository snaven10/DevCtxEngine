//! `detect_changes`: map a git diff onto indexed symbols, walk the call
//! graph for impacted dependents, list affected tests, and score risk.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use devctx_core::kind::{path_kind, PathKind};
use devctx_index::{
    untracked_file_diff, validate_git_ref, DiffSpec, FileChangeStatus, FileDiff, GitRepo,
};
use devctx_store::{
    ImpactOptions, MinConfidence, Store, StoredSymbol, DEFAULT_IMPACT_MAX_NODES, TRAVERSE_MAX_DEPTH,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::BranchChoice;

/// Default walk depth for `detect_changes`.
pub const DEFAULT_DETECT_DEPTH: usize = 2;

/// Parameters of `detect_changes` as the tool, the API and the CLI take them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectQuery {
    /// Git ref the diff starts from. Default `HEAD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Git ref the diff ends at. When set, compare `base..target`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Inspect `git diff --cached` instead of the work tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<bool>,
    /// Impact walk depth (default 2, max [`TRAVERSE_MAX_DEPTH`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<usize>,
    /// Include untracked files (default true in work-tree mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_untracked: Option<bool>,
}

impl DetectQuery {
    /// Depth after defaults, or a validation error.
    pub fn depth(&self) -> Result<usize, String> {
        let depth = self.depth.unwrap_or(DEFAULT_DETECT_DEPTH);
        if depth == 0 || depth > TRAVERSE_MAX_DEPTH {
            return Err(format!(
                "detect_changes: depth must be between 1 and {TRAVERSE_MAX_DEPTH}, not {depth}"
            ));
        }
        Ok(depth)
    }

    /// Check flags and refs before git or the store is touched.
    pub fn validate(&self) -> Result<(), String> {
        self.depth()?;
        let staged = self.staged.unwrap_or(false);
        if staged && self.target.as_deref().is_some_and(|t| !t.trim().is_empty()) {
            return Err(
                "detect_changes: staged and target cannot be used together: staged is the index, \
                 target is another commit"
                    .into(),
            );
        }
        if let Some(b) = self.base.as_deref() {
            validate_git_ref(b)?;
        }
        if let Some(t) = self.target.as_deref() {
            validate_git_ref(t)?;
        }
        Ok(())
    }

    fn spec(&self) -> DiffSpec {
        let base = self
            .base
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("HEAD")
            .to_string();
        if self.staged.unwrap_or(false) {
            DiffSpec::Staged { base }
        } else if let Some(target) = self
            .target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            DiffSpec::Range {
                base,
                target: target.to_string(),
            }
        } else {
            DiffSpec::WorkTree { base }
        }
    }

    fn wants_untracked(&self) -> bool {
        if self.staged.unwrap_or(false)
            || self.target.as_deref().is_some_and(|t| !t.trim().is_empty())
        {
            return false;
        }
        self.include_untracked.unwrap_or(true)
    }
}

/// Whether `file` / `name` / the index flag mark a test.
pub fn is_test_symbol(file: &str, name: &str, indexed_test: bool) -> bool {
    if indexed_test || path_kind(file, "") == PathKind::Test {
        return true;
    }
    let bare = name.rsplit(['.', ':']).next().unwrap_or(name);
    let file_name = file.rsplit(['/', '\\']).next().unwrap_or(file);
    if file_name.ends_with("_test.go")
        && (bare.starts_with("Test") || bare.starts_with("Benchmark"))
    {
        return true;
    }
    if (file_name.starts_with("test_") || file_name.ends_with("_test.py"))
        && (bare.starts_with("test_") || bare.starts_with("Test"))
    {
        return true;
    }
    bare.starts_with("test_")
}

/// Inputs to [`assess_risk`].
#[derive(Debug, Clone, Default)]
pub struct RiskInput {
    /// Changed files.
    pub changed_files: usize,
    /// Symbols whose span overlapped a hunk.
    pub changed_symbols: usize,
    /// Transitive dependents.
    pub impacted_symbols: usize,
    /// Affected tests found.
    pub affected_tests: usize,
    /// Distinct files among changed + impacted symbols.
    pub files_touched: usize,
    /// Distinct crate/top-level directories.
    pub crates_touched: usize,
    /// A changed symbol is exported/public.
    pub exported_changed: bool,
    /// Highest `in_degree` among changed symbols.
    pub max_fan_in: i32,
    /// Production (non-test) symbols changed.
    pub production_changed: bool,
}

/// Deterministic risk from concrete signals.
pub fn assess_risk(input: &RiskInput) -> (String, Vec<String>) {
    if input.changed_files == 0 && input.changed_symbols == 0 {
        return (
            "low".into(),
            vec!["working tree is clean: no changed files".into()],
        );
    }
    let mut reasons = Vec::new();
    let mut high = false;
    let mut medium = false;

    if input.impacted_symbols >= 20 {
        high = true;
        reasons.push(format!(
            "blast radius: {} impacted symbols",
            input.impacted_symbols
        ));
    } else if input.impacted_symbols >= 5 {
        medium = true;
        reasons.push(format!(
            "blast radius: {} impacted symbols",
            input.impacted_symbols
        ));
    }

    if input.crates_touched >= 2 {
        high = true;
        reasons.push(format!(
            "cross-crate spread: {} crates or top-level directories",
            input.crates_touched
        ));
    } else if input.files_touched >= 2 {
        medium = true;
        reasons.push(format!("cross-file spread: {} files", input.files_touched));
    }

    if input.exported_changed {
        medium = true;
        reasons.push("public or exported symbol changed".into());
    }

    if input.max_fan_in >= 8 {
        high = true;
        reasons.push(format!(
            "high fan-in symbol touched (in_degree {})",
            input.max_fan_in
        ));
    }

    if input.production_changed && input.affected_tests == 0 {
        high = true;
        reasons.push("changed code with zero affected tests found".into());
    }

    if reasons.is_empty() {
        reasons.push("small localized change".into());
    }

    let level = if high {
        "high"
    } else if medium {
        "medium"
    } else {
        "low"
    };
    (level.into(), reasons)
}

/// DevCtxEngine's own files: the index, its lock, a relocated `.state`.
/// They are never part of a source diff, even when git does not ignore them.
fn is_devctx_artifact(path: &str) -> bool {
    let p = path.replace('\\', "/");
    let first = p.split('/').find(|s| !s.is_empty()).unwrap_or("");
    matches!(first, ".devctx" | ".state" | ".fastembed_cache" | ".git")
        || p.ends_with(".duckdb")
        || p.contains(".duckdb.")
}

fn crate_key(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let mut parts = norm.split('/').filter(|p| !p.is_empty());
    match (parts.next(), parts.next()) {
        (Some("crates"), Some(name)) => format!("crates/{name}"),
        (Some(first), _) => first.to_string(),
        _ => path.to_string(),
    }
}

fn overlaps(sym: &StoredSymbol, lo: i32, hi: i32) -> bool {
    if sym.kind == "file" {
        return false;
    }
    sym.start_line <= hi && sym.end_line >= lo
}

fn changed_symbols_for_file(symbols: &[StoredSymbol], file: &FileDiff) -> Vec<StoredSymbol> {
    let mut spans = Vec::new();
    for h in &file.hunks {
        spans.extend(h.line_spans());
    }
    if spans.is_empty() && file.status == FileChangeStatus::Deleted {
        return symbols
            .iter()
            .filter(|s| s.kind != "file")
            .cloned()
            .collect();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (lo, hi) in spans {
        for s in symbols {
            if overlaps(s, lo, hi) && seen.insert(s.id) {
                out.push(s.clone());
            }
        }
    }
    out.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.start_line.cmp(&b.start_line))
            .then(a.qualified.cmp(&b.qualified))
    });
    out
}

fn symbol_json(s: &StoredSymbol) -> Value {
    json!({
        "symbol": s.qualified,
        "name": s.name,
        "file": s.file,
        "line": s.start_line,
        "end_line": s.end_line,
        "kind": s.kind,
        "test": is_test_symbol(&s.file, &s.name, s.is_test),
        "exported": s.exported.unwrap_or(false),
    })
}

/// Run `detect_changes` against `root` and an indexed `store`.
pub fn detect_on(
    store: &Store,
    chosen: &BranchChoice,
    root: &Path,
    q: &DetectQuery,
) -> Result<Value, String> {
    q.validate()?;
    let depth = q.depth()?;
    let git =
        GitRepo::open(root).map_err(|e| format!("detect_changes: not a git repository: {e}"))?;

    let mut files = git.detect_diff(&q.spec()).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("invalid git ref") || msg.contains("not a git") {
            if msg.contains("detect_changes:") {
                msg
            } else {
                format!("detect_changes: {msg}")
            }
        } else if msg.contains("Needed a single revision")
            || msg.contains("unknown revision")
            || msg.contains("bad revision")
            || msg.contains("invalid git ref")
        {
            format!(
                "detect_changes: invalid git ref: {}",
                q.base.as_deref().or(q.target.as_deref()).unwrap_or("HEAD")
            )
        } else {
            format!("detect_changes: {msg}")
        }
    })?;
    files.retain(|f| !is_devctx_artifact(&f.path));

    if q.wants_untracked() {
        let tracked: HashSet<String> = files.iter().map(|f| f.path.clone()).collect();
        let untracked = git.untracked().map_err(|e| e.to_string())?;
        for path in untracked {
            if tracked.contains(&path) || is_devctx_artifact(&path) {
                continue;
            }
            let full = git.root().join(&path);
            let content = std::fs::read_to_string(&full).ok();
            files.push(untracked_file_diff(&path, content.as_deref()));
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
    }

    let (repo, branch) = (chosen.repo.as_str(), chosen.branch.as_str());
    let use_graph = chosen.indexed
        && !chosen.extractor_stale
        && store.has_symbol_graph(repo, branch).unwrap_or(false);

    let mut changed_files = Vec::new();
    let mut changed_syms: Vec<StoredSymbol> = Vec::new();
    let mut seen_sym = HashSet::new();

    for f in &files {
        changed_files.push(json!({
            "path": f.path,
            "old_path": f.old_path,
            "status": f.status.as_str(),
            "changed_lines": f.changed_line_count(),
            "binary": f.binary,
        }));
        if !use_graph {
            continue;
        }
        let lookup_path = match f.status {
            FileChangeStatus::Renamed => f.old_path.as_deref().unwrap_or(&f.path),
            FileChangeStatus::Deleted => f.path.as_str(),
            _ => f.path.as_str(),
        };
        let symbols = store
            .file_symbols(repo, branch, lookup_path)
            .or_else(|_| store.file_symbols(repo, branch, &f.path))
            .unwrap_or_default();
        for s in changed_symbols_for_file(&symbols, f) {
            if seen_sym.insert(s.id) {
                changed_syms.push(s);
            }
        }
        // A rename's new path may already be indexed under the destination.
        if f.status == FileChangeStatus::Renamed {
            if let Ok(symbols) = store.file_symbols(repo, branch, &f.path) {
                for s in changed_symbols_for_file(&symbols, f) {
                    if seen_sym.insert(s.id) {
                        changed_syms.push(s);
                    }
                }
            }
        }
    }

    let mut impacted: BTreeMap<u64, (StoredSymbol, usize)> = BTreeMap::new();
    if use_graph {
        let opts = ImpactOptions {
            depth,
            min_confidence: MinConfidence::Medium,
            include_tests: true,
            include_external: false,
            max_nodes: DEFAULT_IMPACT_MAX_NODES,
            dispatch: true,
        };
        let seed_ids: HashSet<u64> = changed_syms.iter().map(|s| s.id).collect();
        for seed in &changed_syms {
            let im = store
                .impact_graph(repo, branch, &seed.qualified, Some(&seed.file), &opts)
                .map_err(|e| e.to_string())?;
            for node in im.upstream.nodes {
                let Some(id) = node.id else {
                    continue;
                };
                if seed_ids.contains(&id) {
                    continue;
                }
                if let Ok(Some(sym)) = store.symbol_by_id(repo, branch, id) {
                    impacted
                        .entry(id)
                        .and_modify(|(_, d)| {
                            if node.depth < *d {
                                *d = node.depth;
                            }
                        })
                        .or_insert((sym, node.depth));
                }
            }
        }
    }

    let mut impacted_list: Vec<(StoredSymbol, usize)> = impacted.into_values().collect();
    impacted_list.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then(a.0.file.cmp(&b.0.file))
            .then(a.0.qualified.cmp(&b.0.qualified))
    });

    let mut affected = Vec::new();
    let mut seen_test: HashSet<(String, String)> = HashSet::new();

    for s in &changed_syms {
        if is_test_symbol(&s.file, &s.name, s.is_test)
            && seen_test.insert((s.file.clone(), s.qualified.clone()))
        {
            affected.push(json!({
                "symbol": s.qualified,
                "file": s.file,
                "line": s.start_line,
                "reason": "direct",
                "distance": 0,
            }));
        }
    }
    for f in &files {
        if path_kind(&f.path, "") == PathKind::Test {
            let key_sym = format!("file:{}", f.path);
            if seen_test.insert((f.path.clone(), key_sym.clone()))
                && !changed_syms
                    .iter()
                    .any(|s| s.file == f.path && is_test_symbol(&s.file, &s.name, s.is_test))
            {
                affected.push(json!({
                    "symbol": key_sym,
                    "file": f.path,
                    "line": 1,
                    "reason": "direct",
                    "distance": 0,
                }));
            }
        }
    }
    for (s, dist) in &impacted_list {
        if is_test_symbol(&s.file, &s.name, s.is_test)
            && seen_test.insert((s.file.clone(), s.qualified.clone()))
        {
            affected.push(json!({
                "symbol": s.qualified,
                "file": s.file,
                "line": s.start_line,
                "reason": "transitive",
                "distance": dist,
            }));
        }
    }
    affected.sort_by(|a, b| {
        a["file"]
            .as_str()
            .cmp(&b["file"].as_str())
            .then(a["symbol"].as_str().cmp(&b["symbol"].as_str()))
    });

    let mut files_touched: BTreeSet<String> = changed_syms.iter().map(|s| s.file.clone()).collect();
    for (s, _) in &impacted_list {
        files_touched.insert(s.file.clone());
    }
    for f in &files {
        files_touched.insert(f.path.clone());
    }
    let crates_touched: BTreeSet<String> = files_touched.iter().map(|p| crate_key(p)).collect();

    let production_changed = !files.is_empty()
        && (changed_syms
            .iter()
            .any(|s| !is_test_symbol(&s.file, &s.name, s.is_test))
            || files
                .iter()
                .any(|f| path_kind(&f.path, "") != PathKind::Test));

    let risk_in = RiskInput {
        changed_files: files.len(),
        changed_symbols: changed_syms.len(),
        impacted_symbols: impacted_list.len(),
        affected_tests: affected.len(),
        files_touched: files_touched.len(),
        crates_touched: crates_touched.len(),
        exported_changed: changed_syms.iter().any(|s| s.exported.unwrap_or(false)),
        max_fan_in: changed_syms
            .iter()
            .map(|s| s.in_degree.unwrap_or(0))
            .max()
            .unwrap_or(0),
        production_changed: production_changed && !files.is_empty(),
    };
    let (level, reasons) = assess_risk(&risk_in);

    let summary = if files.is_empty() {
        "working tree is clean: no changed files, symbols, or tests".to_string()
    } else {
        format!(
            "{} changed file(s), {} changed symbol(s), {} impacted symbol(s), {} affected test(s); risk {level}",
            files.len(),
            changed_syms.len(),
            impacted_list.len(),
            affected.len()
        )
    };

    let mut out = json!({
        "base": q.base.as_deref().unwrap_or("HEAD"),
        "target": q.target,
        "staged": q.staged.unwrap_or(false),
        "depth": depth,
        "changed_files": changed_files,
        "changed_symbols": changed_syms.iter().map(symbol_json).collect::<Vec<_>>(),
        "impacted_symbols": impacted_list.iter().map(|(s, d)| {
            json!({
                "symbol": s.qualified,
                "file": s.file,
                "line": s.start_line,
                "depth": d,
                "test": is_test_symbol(&s.file, &s.name, s.is_test),
            })
        }).collect::<Vec<_>>(),
        "affected_tests": affected,
        "risk": { "level": level, "reasons": reasons },
        "summary": summary,
    });
    chosen.annotate(&mut out);
    if !use_graph && !files.is_empty() {
        let w = out
            .get("warning")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let extra = "symbol graph is missing or stale: changed files are listed, symbols and impact need devctx index --full";
        out["warning"] = json!(if w.is_empty() {
            extra.to_string()
        } else {
            format!("{w}; {extra}")
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::lookup::tests::{git, indexed_files};
    use crate::state::{do_detect_changes, DetectQuery};

    #[test]
    fn classifies_language_test_conventions() {
        assert!(is_test_symbol("src/lib.rs", "opens", true));
        assert!(is_test_symbol("tests/foo.rs", "it_works", false));
        assert!(is_test_symbol("web/foo.test.ts", "renders", false));
        assert!(is_test_symbol("web/foo.spec.ts", "renders", false));
        assert!(is_test_symbol("web/__tests__/foo.ts", "renders", false));
        assert!(is_test_symbol("pkg/foo_test.go", "TestOpen", false));
        assert!(is_test_symbol("pkg/test_foo.py", "test_open", false));
        assert!(is_test_symbol("pkg/foo_test.py", "test_open", false));
        assert!(is_test_symbol("src/FooTest.java", "updates", false));
        assert!(!is_test_symbol("src/lib.rs", "open", false));
        assert!(is_test_symbol("src/app.py", "test_helper", false));
    }

    #[test]
    fn risk_is_deterministic_and_covers_signals() {
        let (level, reasons) = assess_risk(&RiskInput::default());
        assert_eq!(level, "low");
        assert!(reasons[0].contains("clean"));

        let (level, reasons) = assess_risk(&RiskInput {
            changed_files: 1,
            changed_symbols: 1,
            impacted_symbols: 1,
            affected_tests: 1,
            files_touched: 1,
            crates_touched: 1,
            production_changed: true,
            ..Default::default()
        });
        assert_eq!(level, "low", "{reasons:?}");

        let (level, reasons) = assess_risk(&RiskInput {
            changed_files: 2,
            changed_symbols: 2,
            impacted_symbols: 6,
            affected_tests: 1,
            files_touched: 3,
            crates_touched: 1,
            exported_changed: true,
            production_changed: true,
            ..Default::default()
        });
        assert_eq!(level, "medium", "{reasons:?}");

        let (level, reasons) = assess_risk(&RiskInput {
            changed_files: 1,
            changed_symbols: 1,
            impacted_symbols: 0,
            affected_tests: 0,
            files_touched: 1,
            crates_touched: 1,
            production_changed: true,
            max_fan_in: 12,
            ..Default::default()
        });
        assert_eq!(level, "high", "{reasons:?}");
        assert!(reasons.iter().any(|r| r.contains("zero affected tests")));
        assert!(reasons.iter().any(|r| r.contains("fan-in")));
    }

    #[test]
    fn rejects_bad_depth_and_flag_refs() {
        let q = DetectQuery {
            depth: Some(9),
            ..Default::default()
        };
        assert!(q.validate().unwrap_err().contains("depth must be"));
        let q = DetectQuery {
            base: Some("--exec=id".into()),
            ..Default::default()
        };
        assert!(q.validate().unwrap_err().contains("invalid git ref"));
        let q = DetectQuery {
            staged: Some(true),
            target: Some("main".into()),
            ..Default::default()
        };
        assert!(q.validate().unwrap_err().contains("staged and target"));
    }

    const FIXTURE: &[(&str, &str)] = &[
        (
            "src/lib.rs",
            "pub fn helper() -> i32 {\n    1\n}\n\npub fn caller() -> i32 {\n    helper()\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn helper_works() {\n        let got = helper();\n        assert_eq!(got, 1);\n    }\n}\n",
        ),
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
    ];

    fn detect(state: &crate::state::AppState, q: &DetectQuery) -> Value {
        serde_json::from_str(&do_detect_changes(state, q).unwrap()).unwrap()
    }

    #[test]
    fn clean_working_tree_is_low_risk() {
        let (state, repo) = indexed_files("detect_clean", FIXTURE);
        let v = detect(&state, &DetectQuery::default());
        assert!(v["changed_files"].as_array().unwrap().is_empty(), "{v}");
        assert!(v["changed_symbols"].as_array().unwrap().is_empty(), "{v}");
        assert_eq!(v["risk"]["level"], "low", "{v}");
        assert!(v["summary"].as_str().unwrap().contains("clean"), "{v}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn uncommitted_edit_finds_symbol_caller_and_test() {
        let (state, repo) = indexed_files("detect_edit", FIXTURE);
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn helper() -> i32 {\n    2\n}\n\npub fn caller() -> i32 {\n    helper()\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn helper_works() {\n        let got = helper();\n        assert_eq!(got, 1);\n    }\n}\n",
        )
        .unwrap();
        let v = detect(&state, &DetectQuery::default());
        let files: Vec<&str> = v["changed_files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(files.contains(&"src/lib.rs"), "{v}");
        let changed: Vec<&str> = v["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["symbol"].as_str())
            .collect();
        assert!(
            changed.iter().any(|s| s.contains("helper")),
            "changed_symbols: {v}"
        );
        let impacted: Vec<&str> = v["impacted_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["symbol"].as_str())
            .collect();
        assert!(
            impacted.iter().any(|s| s.contains("caller")),
            "impacted: {v}"
        );
        let tests = v["affected_tests"].as_array().unwrap();
        assert!(
            tests.iter().any(|t| {
                t["symbol"]
                    .as_str()
                    .is_some_and(|s| s.contains("helper_works"))
                    && t["reason"] == "transitive"
            }),
            "affected_tests: {v}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn staged_and_commit_range_diffs() {
        let (state, repo) = indexed_files("detect_staged", FIXTURE);
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn helper() -> i32 {\n    3\n}\n\npub fn caller() -> i32 {\n    helper()\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn helper_works() {\n        let got = helper();\n        assert_eq!(got, 1);\n    }\n}\n",
        )
        .unwrap();
        git(&repo, &["add", "src/lib.rs"]);
        let staged = detect(
            &state,
            &DetectQuery {
                staged: Some(true),
                include_untracked: Some(false),
                ..Default::default()
            },
        );
        assert!(
            staged["changed_files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "src/lib.rs"),
            "{staged}"
        );

        git(&repo, &["commit", "-q", "-m", "change helper"]);
        let range = detect(
            &state,
            &DetectQuery {
                base: Some("HEAD~1".into()),
                target: Some("HEAD".into()),
                ..Default::default()
            },
        );
        assert!(
            range["changed_files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "src/lib.rs"),
            "{range}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn invalid_ref_is_a_validation_error() {
        let (state, repo) = indexed_files("detect_badref", FIXTURE);
        let err = do_detect_changes(
            &state,
            &DetectQuery {
                base: Some("definitely-not-a-ref".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err.contains("invalid git ref") || err.contains("detect_changes:"),
            "{err}"
        );
        let err = do_detect_changes(
            &state,
            &DetectQuery {
                depth: Some(0),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("depth must be"), "{err}");
        let _ = std::fs::remove_dir_all(&repo);
    }
}
