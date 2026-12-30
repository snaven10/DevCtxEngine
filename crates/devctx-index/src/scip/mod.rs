//! Optional precise resolution of graph edges from SCIP indexes.
//!
//! After the heuristic link pass, a SCIP index (produced offline by
//! `rust-analyzer scip`, `scip-typescript`, `scip-java`, `scip-python`, …)
//! upgrades matching occurrences: destination, `confidence = high`,
//! `resolution = scip`, `edge_source = scip`. Occurrences the heuristics
//! never wrote become `edge_source = scip-added`. Without an index file the
//! graph stays as the link pass left it.
//!
//! LSP is not queried: it needs a live server per language, a project that
//! builds, and a second process lifecycle. SCIP is a file.

mod proto;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use devctx_core::config::{find_config_file, ProjectConfig};
use devctx_store::{Store, StoredSymbol, StoredSymbolEdge};
use sha2::{Digest, Sha256};

use crate::error::{IndexError, Result};
use proto::{decode_index, ScipIndex, ROLE_DEFINITION};

pub use proto::{encode_index, ScipDocument, ScipIndex as FixtureIndex, ScipOccurrence};

/// `index_meta` key of the fingerprint of the SCIP indexes last applied.
pub const SCIP_FINGERPRINT_META_KEY: &str = "scip_fingerprint";

/// `edge_source` of an edge the heuristic pass wrote and SCIP upgraded.
pub const EDGE_SOURCE_SCIP: &str = "scip";
/// `edge_source` of an edge SCIP added (no tree-sitter occurrence).
pub const EDGE_SOURCE_SCIP_ADDED: &str = "scip-added";
/// `resolution` written on every SCIP-upgraded or SCIP-added edge.
pub const RESOLUTION_SCIP: &str = "scip";

/// What a SCIP apply did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScipStats {
    /// Index files read.
    pub indexes: usize,
    /// Heuristic edges whose destination SCIP confirmed or corrected.
    pub upgraded: usize,
    /// Edges SCIP added.
    pub added: usize,
    /// Occurrences whose definition is outside the repository.
    pub external: usize,
    /// Occurrences skipped (local symbol, no enclosing definition, …).
    pub skipped: usize,
    /// Files whose edges were rewritten.
    pub files_written: usize,
}

/// Discover SCIP indexes for `repo_root` from config, env and well-known paths.
pub fn discover(repo_root: &Path) -> Vec<PathBuf> {
    if scip_disabled(repo_root) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Ok(extra) = std::env::var("DEVCTX_SCIP_INDEX") {
        for p in extra.split([':', ';']).filter(|s| !s.is_empty()) {
            push_if_file(&mut out, resolve(repo_root, p));
        }
    }
    if let Some(cfg) = load_scip_cfg(repo_root) {
        for p in &cfg.indexes {
            push_if_file(&mut out, resolve(repo_root, p));
        }
    }
    if out.is_empty() {
        for rel in ["index.scip", ".devctx/index.scip"] {
            push_if_file(&mut out, repo_root.join(rel));
        }
        let dir = repo_root.join(".devctx");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut extra: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("scip"))
                .collect();
            extra.sort();
            for p in extra {
                push_if_file(&mut out, p);
            }
        }
    }
    out
}

/// Fingerprint of the SCIP files (path + sha256 of contents). Empty when none.
pub fn fingerprint(paths: &[PathBuf]) -> Result<String> {
    if paths.is_empty() {
        return Ok(String::new());
    }
    let mut hasher = Sha256::new();
    for p in paths {
        hasher.update(p.to_string_lossy().as_bytes());
        hasher.update([0]);
        let bytes =
            std::fs::read(p).map_err(|e| IndexError::Scip(format!("{}: {e}", p.display())))?;
        hasher.update(&bytes);
        hasher.update([0xff]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Whether the stored SCIP fingerprint differs from `paths` (including going
/// from some indexes to none). A change means heuristic edges must be
/// restored (full link) before SCIP is applied again.
pub fn fingerprint_changed(
    store: &Store,
    repo_path: &str,
    branch: &str,
    paths: &[PathBuf],
) -> Result<bool> {
    let now = fingerprint(paths)?;
    let prev = store
        .get_index_meta(repo_path, branch, SCIP_FINGERPRINT_META_KEY)?
        .unwrap_or_default();
    Ok(now != prev)
}

/// Drop SCIP-added edges so a full link can restore the heuristic graph.
pub fn reset_precise_edges(store: &Store, repo: &str, branch: &str) -> Result<()> {
    store.delete_scip_added_edges(repo, branch)?;
    Ok(())
}

/// Apply every discovered SCIP index to `branch`. Idempotent for a given
/// heuristic baseline: SCIP-added edges of a previous apply are dropped first.
pub fn apply_indexes(
    store: &Store,
    repo: &str,
    branch: &str,
    repo_root: &Path,
    paths: &[PathBuf],
) -> Result<ScipStats> {
    store.delete_scip_added_edges(repo, branch)?;
    let mut stats = ScipStats::default();
    if paths.is_empty() {
        return Ok(stats);
    }
    let mut indexes = Vec::new();
    for p in paths {
        let bytes =
            std::fs::read(p).map_err(|e| IndexError::Scip(format!("{}: {e}", p.display())))?;
        indexes.push(decode_index(&bytes)?);
        stats.indexes += 1;
    }
    apply_decoded(store, repo, branch, repo_root, &indexes, &mut stats)?;
    Ok(stats)
}

/// [`apply_indexes`] and, when any file was rewritten, recompute PageRank so
/// centrality follows the precise edges.
pub fn apply_and_rank(
    store: &Store,
    repo: &str,
    branch: &str,
    repo_root: &Path,
    paths: &[PathBuf],
) -> Result<ScipStats> {
    let stats = apply_indexes(store, repo, branch, repo_root, paths)?;
    if stats.files_written > 0 {
        let symbols = store.branch_symbols(repo, branch)?;
        crate::pagerank::rank_branch(store, repo, branch, &symbols)?;
    }
    Ok(stats)
}

/// Record the fingerprint after a successful apply (or after clearing SCIP).
pub fn store_fingerprint(
    store: &Store,
    repo_path: &str,
    branch: &str,
    paths: &[PathBuf],
) -> Result<()> {
    let fp = fingerprint(paths)?;
    if fp.is_empty() {
        store.delete_index_meta(repo_path, branch, SCIP_FINGERPRINT_META_KEY)?;
    } else {
        store.set_index_meta(repo_path, branch, SCIP_FINGERPRINT_META_KEY, &fp)?;
    }
    Ok(())
}

fn apply_decoded(
    store: &Store,
    repo: &str,
    branch: &str,
    _repo_root: &Path,
    indexes: &[ScipIndex],
    stats: &mut ScipStats,
) -> Result<()> {
    let symbols = store.branch_symbols(repo, branch)?;
    let mut by_file: HashMap<&str, Vec<&StoredSymbol>> = HashMap::new();
    for s in &symbols {
        by_file.entry(s.file.as_str()).or_default().push(s);
    }

    // Definition sites: SCIP symbol → (file, 1-based line).
    let mut defs: HashMap<String, (String, i32)> = HashMap::new();
    let mut external: HashSet<String> = HashSet::new();
    for idx in indexes {
        for s in &idx.external_symbols {
            external.insert(s.clone());
        }
        for doc in &idx.documents {
            let file = normalize_path(&doc.relative_path);
            for occ in &doc.occurrences {
                if occ.symbol.is_empty() || is_local(&occ.symbol) {
                    continue;
                }
                if occ.symbol_roles & ROLE_DEFINITION != 0 {
                    defs.entry(occ.symbol.clone())
                        .or_insert((file.clone(), occ.start_line + 1));
                }
            }
        }
    }

    // Destination DevCtx symbol of each SCIP symbol defined in the repo.
    let mut dest_of: HashMap<String, u64> = HashMap::new();
    for (sym, (file, line)) in &defs {
        if let Some(id) = map_definition(by_file.get(file.as_str()), *line, ident_of(sym)) {
            dest_of.insert(sym.clone(), id);
        }
    }

    // Group occurrences by file.
    let mut occs_by_file: HashMap<String, Vec<(i32, String, i32)>> = HashMap::new();
    for idx in indexes {
        for doc in &idx.documents {
            let file = normalize_path(&doc.relative_path);
            for occ in &doc.occurrences {
                if occ.symbol.is_empty() || is_local(&occ.symbol) {
                    continue;
                }
                if occ.is_definition() {
                    continue;
                }
                occs_by_file.entry(file.clone()).or_default().push((
                    occ.start_line + 1,
                    occ.symbol.clone(),
                    occ.symbol_roles,
                ));
            }
        }
    }

    let mut pending: Vec<(String, Vec<StoredSymbolEdge>)> = Vec::new();
    for (file, occs) in &occs_by_file {
        let Some(file_syms) = by_file.get(file.as_str()) else {
            stats.skipped += occs.len();
            continue;
        };
        let mut edges = store.file_symbol_edges(repo, branch, file)?;
        // contains stays; we rewrite the rest of the file if anything changed.
        let contains: Vec<StoredSymbolEdge> = edges
            .iter()
            .filter(|e| e.kind == "contains")
            .cloned()
            .collect();
        edges.retain(|e| e.kind != "contains");
        let before = edges.clone();
        let mut used: HashSet<usize> = HashSet::new();

        for (line, symbol, roles) in occs {
            let ident = ident_of(symbol);
            if ident.is_empty() {
                stats.skipped += 1;
                continue;
            }
            let dest = dest_of.get(symbol).copied();
            let is_ext =
                dest.is_none() && (external.contains(symbol) || !defs.contains_key(symbol));

            if let Some(i) = match_edge(&edges, &used, *line, ident) {
                used.insert(i);
                let e = &mut edges[i];
                if let Some(id) = dest {
                    e.dst_id = Some(id);
                    e.confidence = Some("high".into());
                    e.resolution = Some(RESOLUTION_SCIP.into());
                    e.external = Some(false);
                    e.edge_source = EDGE_SOURCE_SCIP.into();
                    stats.upgraded += 1;
                } else if is_ext {
                    e.dst_id = None;
                    e.confidence = Some("high".into());
                    e.resolution = Some(RESOLUTION_SCIP.into());
                    e.external = Some(true);
                    e.edge_source = EDGE_SOURCE_SCIP.into();
                    stats.external += 1;
                } else {
                    stats.skipped += 1;
                }
                continue;
            }

            // No heuristic edge: add one when the destination is in the repo.
            let Some(id) = dest else {
                stats.skipped += 1;
                continue;
            };
            let Some(src) = enclosing_symbol(file_syms, *line) else {
                stats.skipped += 1;
                continue;
            };
            let dest_sym = symbols.iter().find(|s| s.id == id);
            let kind = edge_kind(roles, dest_sym);
            let from_test = src.is_test;
            edges.push(StoredSymbolEdge {
                kind: kind.into(),
                src_id: src.id,
                dst_id: Some(id),
                dst_name: dest_sym
                    .map(|s| s.qualified.clone())
                    .unwrap_or_else(|| ident.to_string()),
                file: file.clone(),
                line: *line,
                confidence: Some("high".into()),
                resolution: Some(RESOLUTION_SCIP.into()),
                external: Some(false),
                from_test,
                edge_source: EDGE_SOURCE_SCIP_ADDED.into(),
                hint: None,
            });
            stats.added += 1;
        }

        if edges != before {
            // replace_files_linked_edges refuses `contains`; write only the rest.
            let _ = contains;
            pending.push((file.clone(), edges));
            stats.files_written += 1;
        }
    }

    if !pending.is_empty() {
        let refs: Vec<(&str, Vec<StoredSymbolEdge>)> = pending
            .iter()
            .map(|(f, e)| (f.as_str(), e.clone()))
            .collect();
        store.replace_files_linked_edges(repo, branch, &refs)?;
    }
    Ok(())
}

fn match_edge(
    edges: &[StoredSymbolEdge],
    used: &HashSet<usize>,
    line: i32,
    ident: &str,
) -> Option<usize> {
    let mut same_line_name: Vec<usize> = Vec::new();
    let mut same_line: Vec<usize> = Vec::new();
    for (i, e) in edges.iter().enumerate() {
        if used.contains(&i) {
            continue;
        }
        if e.line != line {
            continue;
        }
        same_line.push(i);
        if leaf(&e.dst_name) == ident || e.dst_name == ident {
            same_line_name.push(i);
        }
    }
    if same_line_name.len() == 1 {
        return Some(same_line_name[0]);
    }
    if same_line_name.len() > 1 {
        // Prefer a call/instantiate/reference over an import on the same line.
        if let Some(&i) = same_line_name.iter().find(|&&i| {
            matches!(
                edges[i].kind.as_str(),
                "calls" | "instantiates" | "references"
            )
        }) {
            return Some(i);
        }
        return Some(same_line_name[0]);
    }
    if same_line.len() == 1 {
        return Some(same_line[0]);
    }
    None
}

fn map_definition(file_syms: Option<&Vec<&StoredSymbol>>, line: i32, ident: &str) -> Option<u64> {
    let syms = file_syms?;
    let mut named: Vec<&&StoredSymbol> = syms
        .iter()
        .filter(|s| s.kind != "file" && s.name == ident)
        .collect();
    named.sort_by_key(|s| (s.end_line - s.start_line, s.start_line));
    if let Some(s) = named
        .iter()
        .find(|s| s.start_line <= line && line <= s.end_line)
    {
        return Some(s.id);
    }
    if named.len() == 1 {
        return Some(named[0].id);
    }
    // Identifier line may sit on the signature; pick the innermost container.
    enclosing_symbol(syms, line).map(|s| s.id)
}

fn enclosing_symbol<'a>(file_syms: &[&'a StoredSymbol], line: i32) -> Option<&'a StoredSymbol> {
    let mut best: Option<&StoredSymbol> = None;
    for s in file_syms {
        if s.start_line <= line && line <= s.end_line {
            match best {
                None => best = Some(*s),
                Some(b) => {
                    let span = s.end_line - s.start_line;
                    let bspan = b.end_line - b.start_line;
                    if span < bspan || (span == bspan && s.kind != "file" && b.kind == "file") {
                        best = Some(*s);
                    }
                }
            }
        }
    }
    best
}

fn edge_kind(roles: &i32, dest: Option<&StoredSymbol>) -> &'static str {
    if roles & proto::ROLE_IMPORT != 0 {
        return "imports";
    }
    match dest.map(|s| s.kind.as_str()) {
        Some("class" | "struct" | "interface" | "enum" | "record" | "trait" | "type") => {
            "references"
        }
        Some("field" | "const") => "references",
        _ => "calls",
    }
}

/// Last descriptor's identifier of a SCIP symbol string.
pub fn ident_of(symbol: &str) -> &str {
    if is_local(symbol) {
        return "";
    }
    let desc = descriptors_part(symbol);
    let trimmed = desc.trim_end_matches(['.', '/', '#', ':', '!', ']', ')']);
    // Method: `name(disambiguator` after stripping trailing `).`
    let trimmed = if let Some(i) = trimmed.rfind('(') {
        &trimmed[..i]
    } else {
        trimmed
    };
    let start = trimmed
        .rfind(['/', '#', ':', '[', ']', '(', ')', '!', ' '])
        .map(|i| i + 1)
        .unwrap_or(0);
    let name = trimmed[start..].trim_matches('`');
    name
}

fn descriptors_part(symbol: &str) -> &str {
    // scheme, manager, name, version, then descriptors. Tokens are separated
    // by a single space; a space inside a token is written as two spaces.
    let mut parts = 0;
    let bytes = symbol.as_bytes();
    let mut i = 0;
    while i < bytes.len() && parts < 4 {
        if bytes[i] == b' ' {
            if i + 1 < bytes.len() && bytes[i + 1] == b' ' {
                i += 2;
                continue;
            }
            parts += 1;
            i += 1;
            continue;
        }
        i += 1;
    }
    if parts < 4 {
        return symbol;
    }
    &symbol[i..]
}

fn is_local(symbol: &str) -> bool {
    symbol.starts_with("local ")
}

fn leaf(name: &str) -> &str {
    let after = name.rsplit("::").next().unwrap_or(name);
    after.rsplit('.').next().unwrap_or(after)
}

fn normalize_path(p: &str) -> String {
    p.trim_start_matches("./").replace('\\', "/")
}

fn scip_disabled(repo_root: &Path) -> bool {
    if let Ok(v) = std::env::var("DEVCTX_SCIP") {
        match v.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" => return true,
            "1" | "true" | "on" | "yes" | "auto" => return false,
            _ => {}
        }
    }
    load_scip_cfg(repo_root).is_some_and(|c| c.mode.eq_ignore_ascii_case("off"))
}

fn load_scip_cfg(repo_root: &Path) -> Option<devctx_core::config::ScipCfg> {
    let path = find_config_file(repo_root)?;
    ProjectConfig::load(&path).ok().map(|c| c.graph.scip)
}

fn resolve(root: &Path, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn push_if_file(out: &mut Vec<PathBuf>, p: PathBuf) {
    if p.is_file() && !out.iter().any(|x| x == &p) {
        out.push(p);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Warn when `graph.scip.mode` is `on` and no index was found.
pub fn warn_if_required_missing(repo_root: &Path, found: &[PathBuf]) {
    if !found.is_empty() {
        return;
    }
    if load_scip_cfg(repo_root).is_some_and(|c| c.required()) {
        eprintln!(
            "· graph.scip.mode is on, but no SCIP index was found \
             (index.scip, .devctx/index.scip, or graph.scip.indexes); \
             the graph stays heuristic"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{encode_index, ScipDocument, ScipIndex, ScipOccurrence, ROLE_READ};

    #[test]
    fn ident_of_reads_the_last_descriptor() {
        assert_eq!(ident_of("scip-test . . . helper()."), "helper");
        assert_eq!(ident_of("scip-rust cargo demo 0.1.0 util/save()."), "save");
        assert_eq!(
            ident_of("scip-java maven . . com/acme/OrderService#"),
            "OrderService"
        );
        assert_eq!(ident_of("local 3"), "");
    }

    #[test]
    fn encode_decode_fixture_index() {
        let idx = ScipIndex {
            tool: "fixture".into(),
            documents: vec![ScipDocument {
                relative_path: "src/app.rs".into(),
                occurrences: vec![ScipOccurrence {
                    start_line: 4,
                    symbol: "scip-test . . . save().".into(),
                    symbol_roles: ROLE_READ,
                }],
            }],
            external_symbols: vec![],
        };
        let bytes = encode_index(&idx);
        let back = decode_index(&bytes).unwrap();
        assert_eq!(
            back.documents[0].occurrences[0].symbol,
            "scip-test . . . save()."
        );
        let _ = ROLE_DEFINITION;
    }
}
