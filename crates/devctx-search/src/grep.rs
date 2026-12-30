//! Exact substring and regex search over the trigram index.
//!
//! The trigram postings pick candidate files; the matcher then walks those
//! files line by line. Queries shorter than three bytes, and regexes from
//! which no required trigram can be extracted, fall back to scanning every
//! indexed file of the branch, still under the same timeout and result cap.

use std::time::{Duration, Instant};

use devctx_store::{trigrams_of, Store, TrigramFile};
use regex::RegexBuilder;
use regex_syntax::hir::{Hir, HirKind, Repetition};

/// Longest pattern accepted, in bytes.
pub const MAX_PATTERN_BYTES: usize = 512;
/// Default hits returned.
pub const DEFAULT_LIMIT: usize = 50;
/// Hard cap on hits returned.
pub const MAX_LIMIT: usize = 500;
/// Default wall-clock budget.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard cap on the wall-clock budget.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest snippet kept per hit, in characters.
const SNIPPET_CHARS: usize = 240;
/// Regex compiled-program size limit (bytes).
const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// What to search for, and how to filter the hits.
#[derive(Debug, Clone)]
pub struct GrepQuery {
    /// Literal substring, or a regex when [`Self::regex`] is set.
    pub pattern: String,
    /// Treat [`Self::pattern`] as a regular expression.
    pub regex: bool,
    /// Match case. Default (`true`) is case-sensitive, like ripgrep.
    pub case_sensitive: bool,
    /// Keep only files of this store language.
    pub language: Option<String>,
    /// Keep only files whose repo-relative path starts with this prefix, or
    /// matches this glob when it contains `*` or `?`.
    pub path: Option<String>,
    /// Maximum hits.
    pub limit: usize,
    /// Wall-clock budget.
    pub timeout: Duration,
}

impl Default for GrepQuery {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            regex: false,
            case_sensitive: true,
            language: None,
            path: None,
            limit: DEFAULT_LIMIT,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// One matching line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepHit {
    /// Repo-relative path.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// The matching line, clipped.
    pub snippet: String,
    /// Store language of the file.
    pub language: String,
}

/// The answer of one grep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepResult {
    /// Hits, in file then line order, truncated to `limit`.
    pub hits: Vec<GrepHit>,
    /// Candidate files the trigram index proposed (or every file, on fallback).
    pub candidates: usize,
    /// Files the matcher actually read.
    pub scanned: usize,
    /// `true` when the query had no usable trigrams and every indexed file
    /// of the branch was a candidate.
    pub fallback_scan: bool,
    /// `true` when the timeout or the limit stopped the scan early.
    pub truncated: bool,
    /// Why it stopped early, when it did.
    pub truncated_reason: Option<String>,
}

/// Errors a caller can fix, plus store failures.
#[derive(Debug, thiserror::Error)]
pub enum GrepError {
    /// The pattern is empty, too long, or not a valid regex.
    #[error("{0}")]
    Invalid(String),
    /// A store operation failed.
    #[error(transparent)]
    Store(#[from] devctx_store::StoreError),
}

/// Validate `query` without touching the store.
pub fn validate(query: &GrepQuery) -> Result<(), GrepError> {
    let pattern = query.pattern.as_str();
    if pattern.trim().is_empty() {
        return Err(GrepError::Invalid(
            "grep: pattern is empty: pass a non-empty substring or regex".into(),
        ));
    }
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(GrepError::Invalid(format!(
            "grep: pattern is longer than {MAX_PATTERN_BYTES} bytes"
        )));
    }
    if query.limit == 0 || query.limit > MAX_LIMIT {
        return Err(GrepError::Invalid(format!(
            "grep: limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    if query.timeout.is_zero() || query.timeout > MAX_TIMEOUT {
        return Err(GrepError::Invalid(format!(
            "grep: timeout must be between 1 ms and {} s",
            MAX_TIMEOUT.as_secs()
        )));
    }
    if let Some(path) = query.path.as_deref() {
        if path.contains("..") || path.starts_with('/') || path.contains('\\') {
            return Err(GrepError::Invalid(
                "grep: path must be a repo-relative prefix or glob, without `..`".into(),
            ));
        }
    }
    if query.regex {
        compile_regex(pattern, query.case_sensitive)?;
    }
    Ok(())
}

/// Search the trigram index of `(repo, branch)`.
pub fn grep(
    store: &Store,
    repo: &str,
    branch: &str,
    query: &GrepQuery,
) -> Result<GrepResult, GrepError> {
    validate(query)?;
    let started = Instant::now();
    let matcher = Matcher::new(query)?;
    let required = required_trigrams(query);
    let fallback_scan = required.is_empty();
    let candidates = store.trigram_candidates(repo, branch, &required)?;
    let candidate_count = candidates.len();

    let mut hits = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    let mut truncated_reason = None;

    // Load candidate text in batches so a fallback scan of a large branch
    // does not pull every file into memory at once, and so the timeout is
    // checked between batches.
    const LOAD_BATCH: usize = 64;
    'batches: for batch in candidates.chunks(LOAD_BATCH) {
        if started.elapsed() >= query.timeout {
            truncated = true;
            truncated_reason = Some("timeout".into());
            break;
        }
        let rows = store.get_trigram_files(repo, branch, batch)?;
        for row in rows {
            if started.elapsed() >= query.timeout {
                truncated = true;
                truncated_reason = Some("timeout".into());
                break 'batches;
            }
            if !keeps(&row, query) {
                continue;
            }
            // Oversized files are marker rows: hash present, content empty,
            // nothing to match.
            if row.content.is_empty() {
                continue;
            }
            scanned += 1;
            for (idx, line) in row.content.lines().enumerate() {
                if matcher.is_match(line) {
                    hits.push(GrepHit {
                        file: row.file.clone(),
                        line: idx + 1,
                        snippet: clip_snippet(line),
                        language: row.language.clone(),
                    });
                    if hits.len() >= query.limit {
                        truncated = true;
                        truncated_reason = Some("limit".into());
                        break;
                    }
                }
            }
            if hits.len() >= query.limit {
                break 'batches;
            }
        }
    }

    Ok(GrepResult {
        hits,
        candidates: candidate_count,
        scanned,
        fallback_scan,
        truncated,
        truncated_reason,
    })
}

/// Rebuild missing or stale trigram rows from `read`. Used after an upgrade
/// and when a write left `file_state` ahead of the trigram tables.
pub fn backfill<F>(
    store: &Store,
    repo: &str,
    repo_path: &str,
    branch: &str,
    mut read: F,
) -> Result<usize, GrepError>
where
    F: FnMut(&str) -> Option<String>,
{
    let stale = store.trigram_stale_files(repo, repo_path, branch)?;
    let mut n = 0usize;
    for (file, hash, language) in stale {
        let Some(content) = read(&file) else {
            continue;
        };
        store.replace_trigram_file(repo, branch, &file, &language, &hash, &content)?;
        n += 1;
    }
    Ok(n)
}

fn keeps(row: &TrigramFile, query: &GrepQuery) -> bool {
    if let Some(lang) = query
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !row.language.eq_ignore_ascii_case(lang) {
            return false;
        }
    }
    if let Some(path) = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !path_matches(&row.file, path) {
            return false;
        }
    }
    true
}

fn path_matches(file: &str, pattern: &str) -> bool {
    if pattern.contains('*') || pattern.contains('?') {
        glob_match(pattern, file)
    } else {
        file == pattern || file.starts_with(pattern) || file.starts_with(&format!("{pattern}/"))
    }
}

/// `*` matches within a path segment's remainder of the whole string; `?` one
/// character. Enough for `src/*.rs` and `crates/**` without another crate.
fn glob_match(pattern: &str, text: &str) -> bool {
    glob_match_bytes(pattern.as_bytes(), text.as_bytes())
}

fn glob_match_bytes(p: &[u8], t: &[u8]) -> bool {
    match (p.first(), t.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            glob_match_bytes(&p[1..], t) || (!t.is_empty() && glob_match_bytes(p, &t[1..]))
        }
        (Some(b'?'), Some(_)) => glob_match_bytes(&p[1..], &t[1..]),
        (Some(a), Some(b)) if a == b => glob_match_bytes(&p[1..], &t[1..]),
        _ => false,
    }
}

fn clip_snippet(line: &str) -> String {
    let mut out = String::new();
    for (i, ch) in line.chars().enumerate() {
        if i >= SNIPPET_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

enum Matcher {
    Literal {
        needle: String,
        case_sensitive: bool,
    },
    Regex(regex::Regex),
}

impl Matcher {
    fn new(query: &GrepQuery) -> Result<Self, GrepError> {
        if query.regex {
            Ok(Self::Regex(compile_regex(
                &query.pattern,
                query.case_sensitive,
            )?))
        } else {
            Ok(Self::Literal {
                needle: query.pattern.clone(),
                case_sensitive: query.case_sensitive,
            })
        }
    }

    fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Literal {
                needle,
                case_sensitive,
            } => {
                if *case_sensitive {
                    line.contains(needle)
                } else {
                    line.to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase())
                }
            }
            Self::Regex(re) => re.is_match(line),
        }
    }
}

fn compile_regex(pattern: &str, case_sensitive: bool) -> Result<regex::Regex, GrepError> {
    RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| GrepError::Invalid(format!("grep: invalid regex: {e}")))
}

/// Trigrams every match must contain. Empty means "scan every file".
pub fn required_trigrams(query: &GrepQuery) -> Vec<String> {
    if query.regex {
        regex_trigrams(&query.pattern, query.case_sensitive)
    } else if query.pattern.len() < 3 {
        Vec::new()
    } else {
        trigrams_of(&query.pattern)
    }
}

fn regex_trigrams(pattern: &str, case_sensitive: bool) -> Vec<String> {
    let hir = match regex_syntax::ParserBuilder::new()
        .case_insensitive(!case_sensitive)
        .build()
        .parse(pattern)
    {
        Ok(h) => h,
        Err(_) => return Vec::new(),
    };
    let mut required = hir_trigrams(&hir);
    required.sort();
    required.dedup();
    required
}

fn hir_trigrams(hir: &Hir) -> Vec<String> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Vec::new(),
        HirKind::Literal(lit) => trigrams_of(&String::from_utf8_lossy(&lit.0)),
        HirKind::Class(_) => Vec::new(),
        HirKind::Repetition(Repetition { min, sub, .. }) => {
            if *min == 0 {
                Vec::new()
            } else {
                hir_trigrams(sub)
            }
        }
        HirKind::Capture(c) => hir_trigrams(&c.sub),
        HirKind::Concat(parts) => concat_trigrams(parts),
        HirKind::Alternation(parts) => {
            let mut sets: Vec<Vec<String>> = parts.iter().map(hir_trigrams).collect();
            if sets.iter().any(|s| s.is_empty()) {
                return Vec::new();
            }
            let mut acc = sets.remove(0);
            for s in sets {
                acc.retain(|t| s.contains(t));
            }
            acc
        }
    }
}

fn concat_trigrams(parts: &[Hir]) -> Vec<String> {
    let mut required = Vec::new();
    let mut literals: Vec<Vec<u8>> = Vec::new();
    for part in parts {
        required.extend(hir_trigrams(part));
        if let Some(lit) = literal_bytes(part) {
            literals.push(lit);
        } else if !literals.is_empty() {
            // A non-literal breaks the run: emit trigrams of the joined run.
            let joined: Vec<u8> = literals.concat();
            required.extend(trigrams_of(&String::from_utf8_lossy(&joined)));
            literals.clear();
        }
    }
    if !literals.is_empty() {
        let joined: Vec<u8> = literals.concat();
        required.extend(trigrams_of(&String::from_utf8_lossy(&joined)));
    }
    required
}

fn literal_bytes(hir: &Hir) -> Option<Vec<u8>> {
    match hir.kind() {
        HirKind::Literal(lit) => Some(lit.0.to_vec()),
        HirKind::Capture(c) => literal_bytes(&c.sub),
        HirKind::Concat(parts) => {
            let mut out = Vec::new();
            for p in parts {
                out.extend(literal_bytes(p)?);
            }
            Some(out)
        }
        _ => None,
    }
}

/// Naive scan of the same files, for the benchmark: no trigram filter.
pub fn naive_scan(files: &[TrigramFile], query: &GrepQuery) -> Result<Vec<GrepHit>, GrepError> {
    validate(query)?;
    let matcher = Matcher::new(query)?;
    let mut hits = Vec::new();
    for row in files {
        if !keeps(row, query) {
            continue;
        }
        for (idx, line) in row.content.lines().enumerate() {
            if matcher.is_match(line) {
                hits.push(GrepHit {
                    file: row.file.clone(),
                    line: idx + 1,
                    snippet: clip_snippet(line),
                    language: row.language.clone(),
                });
                if hits.len() >= query.limit {
                    return Ok(hits);
                }
            }
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use devctx_store::Store;

    fn seed() -> Store {
        let store = Store::open_in_memory(3).unwrap();
        store
            .replace_trigram_file(
                "demo",
                "main",
                "src/auth.rs",
                "rust",
                "h1",
                "pub fn verify_token(raw: &str) -> bool {\n    raw.len() > 0\n}\n",
            )
            .unwrap();
        store
            .replace_trigram_file(
                "demo",
                "main",
                "src/db.py",
                "python",
                "h2",
                "def connect():\n    return VERIFY_TOKEN\n",
            )
            .unwrap();
        store
            .replace_trigram_file(
                "demo",
                "main",
                "README.md",
                "markdown",
                "h3",
                "Call verify_token before connect.\n",
            )
            .unwrap();
        store
    }

    fn q(pattern: &str) -> GrepQuery {
        GrepQuery {
            pattern: pattern.into(),
            ..Default::default()
        }
    }

    #[test]
    fn literal_finds_the_identifier_and_not_the_others() {
        let store = seed();
        let out = grep(&store, "demo", "main", &q("verify_token")).unwrap();
        let files: Vec<_> = out.hits.iter().map(|h| h.file.as_str()).collect();
        assert!(files.contains(&"src/auth.rs"), "{files:?}");
        assert!(files.contains(&"README.md"), "{files:?}");
        assert!(!files.contains(&"src/db.py"), "{files:?}");
        assert!(!out.fallback_scan);
        assert_eq!(out.hits[0].line, 1);
    }

    #[test]
    fn ignore_case_finds_the_other_spelling() {
        let store = seed();
        let mut query = q("verify_token");
        query.case_sensitive = false;
        let out = grep(&store, "demo", "main", &query).unwrap();
        let files: Vec<_> = out.hits.iter().map(|h| h.file.as_str()).collect();
        assert!(files.contains(&"src/db.py"), "{files:?}");
    }

    #[test]
    fn regex_and_language_and_path_filters() {
        let store = seed();
        let mut query = q(r"fn\s+verify_token");
        query.regex = true;
        query.language = Some("rust".into());
        query.path = Some("src/".into());
        let out = grep(&store, "demo", "main", &query).unwrap();
        assert_eq!(out.hits.len(), 1, "{:?}", out.hits);
        assert_eq!(out.hits[0].file, "src/auth.rs");
    }

    #[test]
    fn short_literal_falls_back_to_a_scan() {
        let store = seed();
        let out = grep(&store, "demo", "main", &q("fn")).unwrap();
        assert!(out.fallback_scan);
        assert!(out.hits.iter().any(|h| h.file == "src/auth.rs"));
    }

    #[test]
    fn rejects_escape_paths_and_bad_regex() {
        let mut query = q("x");
        query.path = Some("../etc/passwd".into());
        assert!(validate(&query).is_err());
        query.path = None;
        query.regex = true;
        query.pattern = "(".into();
        assert!(validate(&query).is_err());
    }

    #[test]
    fn glob_path_keeps_matching_files() {
        let store = seed();
        let mut query = q("verify_token");
        query.path = Some("src/*.rs".into());
        let out = grep(&store, "demo", "main", &query).unwrap();
        assert!(out.hits.iter().all(|h| h.file == "src/auth.rs"));
    }

    #[test]
    fn oversized_marker_is_not_a_hit() {
        let store = seed();
        let body = format!(
            "pub fn verify_token() {{}}\n{}",
            "x".repeat(devctx_store::MAX_TRIGRAM_FILE_BYTES)
        );
        store
            .replace_trigram_file("demo", "main", "src/big.rs", "rust", "hbig", &body)
            .unwrap();
        let out = grep(&store, "demo", "main", &q("verify_token")).unwrap();
        assert!(
            out.hits.iter().all(|h| h.file != "src/big.rs"),
            "{:?}",
            out.hits
        );
    }
}
