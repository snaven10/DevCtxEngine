//! `compress`: a signatures-only view of a repository, folder, file or glob.
//!
//! Complements [`crate::repo_map`] and [`crate::skeleton`]. Those read the
//! symbol graph; this parses the work tree with tree-sitter, elides bodies
//! and keeps types, functions, methods, exported items and the first line of
//! each docstring. Ignore rules and the `read_file` sandbox apply at the
//! caller ([`crate::state`]); this module is the query, the per-file render
//! and the token budget.
//!
//! Ranking reuses `repo_map`'s PageRank when a current symbol graph is
//! available, so the most central files come first. Without a graph, files
//! are listed by path.

use std::collections::HashMap;
use std::path::Path;

use devctx_parse::{detect_lang, parse, Symbol};
use serde::{Deserialize, Serialize};

use crate::repo_map::{clean_signature, tokens, DEFAULT_REPO_MAP_BUDGET, MIN_REPO_MAP_BUDGET};

/// Tokens a compressed skeleton takes when the request says nothing.
pub const DEFAULT_COMPRESS_BUDGET: usize = DEFAULT_REPO_MAP_BUDGET;

/// The least a compressed skeleton is given: its closing line alone is long.
pub const MIN_COMPRESS_BUDGET: usize = MIN_REPO_MAP_BUDGET;

/// Marker that replaces an elided body.
pub const BODY_MARKER: &str = "…";

/// `compress`'s parameters, as the tool, the API and the CLI take them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompressQuery {
    /// Tokens the skeleton may take (default [`DEFAULT_COMPRESS_BUDGET`]).
    /// Alias of [`Self::max_tokens`]; `max_tokens` wins when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<usize>,
    /// Tokens the skeleton may take. Same meaning as [`Self::budget`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    /// A file, directory, or glob (`src/**/*.rs`). Empty: the whole repository.
    /// A glob may also be passed here when it contains `*`, `?` or `[`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Extra glob filter, applied after `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    /// Keep only files of this language (`rust`, `python`, `java`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Files the agent has open: they rank first when a graph is available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub focus_files: Vec<String>,
    /// Symbols the task is about.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub focus_symbols: Vec<String>,
    /// The task in words: its identifiers count as focus symbols.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// `"text"` / `"compact"` (default), `"markdown"` / `"md"`, or `"json"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// A line the skeleton carries, counted in its budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl CompressQuery {
    /// Tokens asked for: `max_tokens`, else `budget`.
    pub fn token_budget(&self) -> Option<usize> {
        self.max_tokens.or(self.budget)
    }

    /// Whether the answer is structured JSON.
    pub fn wants_json(&self) -> bool {
        matches!(
            self.format
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("json")
        )
    }

    /// Whether the answer is markdown (headings and fenced blocks).
    pub fn wants_markdown(&self) -> bool {
        matches!(
            self.format
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("markdown" | "md")
        )
    }

    /// The caller's error, checked before anything is opened.
    pub fn validate(&self) -> Result<(), String> {
        if self.token_budget() == Some(0) {
            return Err(format!(
                "max_tokens (budget) is the tokens the skeleton may take: a positive number \
                 (default {DEFAULT_COMPRESS_BUDGET}, at least {MIN_COMPRESS_BUDGET} is used)"
            ));
        }
        if let Some(fmt) = self
            .format
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match fmt.to_ascii_lowercase().as_str() {
                "json" | "text" | "compact" | "markdown" | "md" => {}
                other => {
                    return Err(format!(
                        "format must be \"text\", \"compact\", \"markdown\" or \"json\", not {other:?}"
                    ));
                }
            }
        }
        if let Some(p) = self.path.as_deref() {
            refuse_escape(p, "path")?;
        }
        if let Some(g) = self.glob.as_deref() {
            refuse_escape(g, "glob")?;
        }
        Ok(())
    }

    /// The parameters of `GET /compress`: lists comma-separated.
    pub fn query_pairs(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(b) = self.budget {
            out.push(("budget", b.to_string()));
        }
        if let Some(b) = self.max_tokens {
            out.push(("max_tokens", b.to_string()));
        }
        if let Some(p) = self.path.as_deref().filter(|p| !p.trim().is_empty()) {
            out.push(("path", p.to_string()));
        }
        if let Some(g) = self.glob.as_deref().filter(|g| !g.trim().is_empty()) {
            out.push(("glob", g.to_string()));
        }
        if let Some(l) = self.language.as_deref().filter(|l| !l.trim().is_empty()) {
            out.push(("language", l.to_string()));
        }
        if !self.focus_files.is_empty() {
            out.push(("focus_files", self.focus_files.join(",")));
        }
        if !self.focus_symbols.is_empty() {
            out.push(("focus_symbols", self.focus_symbols.join(",")));
        }
        if let Some(q) = self.query.as_deref().filter(|q| !q.trim().is_empty()) {
            out.push(("query", q.to_string()));
        }
        if let Some(f) = self.format.as_deref().filter(|f| !f.trim().is_empty()) {
            out.push(("format", f.to_string()));
        }
        out
    }

    /// The query `GET /compress` describes.
    #[allow(clippy::too_many_arguments)]
    pub fn from_params(
        budget: Option<usize>,
        max_tokens: Option<usize>,
        path: Option<String>,
        glob: Option<String>,
        language: Option<String>,
        focus_files: Option<&str>,
        focus_symbols: Option<&str>,
        query: Option<String>,
        format: Option<String>,
    ) -> Self {
        let list = |s: Option<&str>| -> Vec<String> {
            s.map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
        };
        Self {
            budget,
            max_tokens,
            path: path.filter(|p| !p.trim().is_empty()),
            glob: glob.filter(|g| !g.trim().is_empty()),
            language: language.filter(|l| !l.trim().is_empty()),
            focus_files: list(focus_files),
            focus_symbols: list(focus_symbols),
            query: query.filter(|q| !q.trim().is_empty()),
            format: format.filter(|f| !f.trim().is_empty()),
            label: None,
        }
    }

    /// Ranking parameters in the shape `repo_map` already understands.
    pub fn as_map_query(&self) -> crate::repo_map::RepoMapQuery {
        crate::repo_map::RepoMapQuery {
            budget: self.budget,
            max_tokens: self.max_tokens,
            focus_files: self.focus_files.clone(),
            focus_symbols: self.focus_symbols.clone(),
            query: self.query.clone(),
            paths: Vec::new(),
            language: self.language.clone(),
            format: None,
            label: None,
        }
    }
}

fn refuse_escape(raw: &str, name: &str) -> Result<(), String> {
    let p = raw.trim().replace('\\', "/");
    if p.split('/').any(|c| c == "..") {
        return Err(format!(
            "{name} is outside this repository: pass a repo-relative path, without `..`"
        ));
    }
    Ok(())
}

/// Whether `pattern` is a glob rather than a literal path.
pub fn is_glob(pattern: &str) -> bool {
    pattern.chars().any(|c| matches!(c, '*' | '?' | '['))
}

/// Match a repo-relative path against a glob (`*`, `**`, `?`).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim().trim_start_matches("./").replace('\\', "/");
    let path = path.trim_start_matches("./").replace('\\', "/");
    glob_inner(pat.as_bytes(), path.as_bytes())
}

fn glob_inner(mut pat: &[u8], mut path: &[u8]) -> bool {
    while !pat.is_empty() {
        if pat.starts_with(b"**/") {
            let rest = &pat[3..];
            if glob_inner(rest, path) {
                return true;
            }
            // Consume one path segment and try again.
            if let Some(i) = path.iter().position(|&c| c == b'/') {
                path = &path[i + 1..];
                continue;
            }
            return glob_inner(rest, path);
        }
        if pat == b"**" {
            return true;
        }
        if pat[0] == b'*' {
            let rest = &pat[1..];
            // `*` does not cross `/`.
            let mut i = 0;
            loop {
                if glob_inner(rest, &path[i..]) {
                    return true;
                }
                if i >= path.len() || path[i] == b'/' {
                    return false;
                }
                i += 1;
            }
        }
        if path.is_empty() {
            return false;
        }
        if pat[0] == b'?' {
            if path[0] == b'/' {
                return false;
            }
            pat = &pat[1..];
            path = &path[1..];
            continue;
        }
        if pat[0] == b'[' {
            if let Some((ok, n)) = class_match(&pat[1..], path[0]) {
                if !ok {
                    return false;
                }
                pat = &pat[1 + n..];
                path = &path[1..];
                continue;
            }
        }
        if pat[0] != path[0] {
            return false;
        }
        pat = &pat[1..];
        path = &path[1..];
    }
    path.is_empty()
}

fn class_match(pat: &[u8], ch: u8) -> Option<(bool, usize)> {
    let mut i = 0;
    let negate = pat.first() == Some(&b'!') || pat.first() == Some(&b'^');
    if negate {
        i = 1;
    }
    let start = i;
    let mut matched = false;
    while i < pat.len() {
        if pat[i] == b']' && i > start {
            let ok = if negate { !matched } else { matched };
            return Some((ok, i + 1));
        }
        if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
            if ch >= pat[i] && ch <= pat[i + 2] {
                matched = true;
            }
            i += 3;
            continue;
        }
        if pat[i] == ch {
            matched = true;
        }
        i += 1;
    }
    None
}

/// Whether `path` is kept by `path` / `glob` of the query.
pub fn path_selected(file: &str, path: Option<&str>, glob: Option<&str>) -> bool {
    if let Some(p) = path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = p.trim_start_matches("./").trim_end_matches('/');
        if is_glob(p) {
            if !glob_match(p, file) && !glob_match(&format!("**/{p}"), file) {
                return false;
            }
        } else if file != p && !file.starts_with(&format!("{p}/")) {
            return false;
        }
    }
    if let Some(g) = glob.map(str::trim).filter(|s| !s.is_empty()) {
        let g = g.trim_start_matches("./");
        if !glob_match(g, file) && !glob_match(&format!("**/{g}"), file) {
            return false;
        }
    }
    true
}

/// One file's compressed view, before the budget is applied.
#[derive(Debug, Clone)]
pub struct FileView {
    /// Repo-relative path.
    pub path: String,
    /// Language name (`rust`, `python`, …).
    pub language: String,
    /// Rank score (0 when unranked).
    pub score: f64,
    /// Signature lines, already indented, without the file header.
    pub lines: Vec<String>,
    /// Symbols drawn.
    pub symbols: usize,
}

/// Parse `source` as the language of `path` and draw its signatures.
///
/// `None` when the extension is not a language with symbol extraction.
pub fn compress_source(path: &str, source: &str) -> Option<FileView> {
    let lang = detect_lang(Path::new(path))?;
    let parsed = parse(lang, source).ok()?;
    let language = parsed.language.clone();
    let mut symbols: Vec<&Symbol> = parsed.symbols.iter().collect();
    symbols.sort_by_key(|s| (s.start_byte, std::cmp::Reverse(s.end_byte), s.name.as_str()));
    let parents = parents_of(&symbols);
    let order = tree_order(&symbols, &parents);
    let mut lines = Vec::new();
    for (i, depth) in order {
        let s = symbols[i];
        if let Some(doc) = first_doc_line(source, s) {
            lines.push(format!("{}# {doc}", "  ".repeat(depth)));
        }
        lines.push(format!(
            "{}{}",
            "  ".repeat(depth),
            signature_line(s, &language)
        ));
    }
    Some(FileView {
        path: path.to_string(),
        language,
        score: 0.0,
        symbols: symbols.len(),
        lines,
    })
}

fn parents_of(symbols: &[&Symbol]) -> Vec<Option<usize>> {
    let mut parents = vec![None; symbols.len()];
    for (i, s) in symbols.iter().enumerate() {
        let mut best: Option<(usize, usize)> = None; // (index, span)
        for (j, t) in symbols.iter().enumerate() {
            if i == j {
                continue;
            }
            if t.start_byte <= s.start_byte && s.end_byte <= t.end_byte {
                let span = t.end_byte.saturating_sub(t.start_byte);
                if best.is_none_or(|(_, b)| span < b) {
                    best = Some((j, span));
                }
            }
        }
        parents[i] = best.map(|(j, _)| j);
    }
    parents
}

fn tree_order(symbols: &[&Symbol], parents: &[Option<usize>]) -> Vec<(usize, usize)> {
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); symbols.len()];
    let mut roots = Vec::new();
    for (i, parent) in parents.iter().enumerate() {
        match parent {
            Some(p) if *p != i => children[*p].push(i),
            _ => roots.push(i),
        }
    }
    let by_pos = |a: &usize, b: &usize| {
        symbols[*a]
            .start_byte
            .cmp(&symbols[*b].start_byte)
            .then(symbols[*a].name.cmp(&symbols[*b].name))
    };
    roots.sort_by(by_pos);
    for c in &mut children {
        c.sort_by(by_pos);
    }
    let mut out = Vec::with_capacity(symbols.len());
    let mut stack: Vec<(usize, usize)> = roots.into_iter().rev().map(|i| (i, 0)).collect();
    let mut seen = vec![false; symbols.len()];
    while let Some((i, depth)) = stack.pop() {
        if seen[i] {
            continue;
        }
        seen[i] = true;
        out.push((i, depth));
        for &c in children[i].iter().rev() {
            if !seen[c] {
                stack.push((c, depth + 1));
            }
        }
    }
    out
}

fn signature_line(s: &Symbol, language: &str) -> String {
    let sig = clean_signature(Some(s.signature.as_str()), &s.kind, &s.name);
    let callable = matches!(s.kind.as_str(), "function" | "method" | "constructor");
    if !callable {
        return sig;
    }
    if language == "python" {
        if sig.ends_with(':') {
            format!("{sig} {BODY_MARKER}")
        } else {
            format!("{sig}: {BODY_MARKER}")
        }
    } else if sig.ends_with('{') {
        format!("{sig} {BODY_MARKER} }}")
    } else {
        format!("{sig} {{ {BODY_MARKER} }}")
    }
}

fn first_doc_line(source: &str, s: &Symbol) -> Option<String> {
    if s.doc_start_byte >= s.start_byte || s.start_byte > source.len() {
        return None;
    }
    let doc = source.get(s.doc_start_byte..s.start_byte)?;
    for raw in doc.lines() {
        if let Some(line) = strip_comment(raw) {
            if !line.is_empty() {
                return Some(clip_doc(&line));
            }
        }
    }
    None
}

fn strip_comment(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let t = t
        .strip_prefix("///")
        .or_else(|| t.strip_prefix("//!"))
        .or_else(|| t.strip_prefix("//"))
        .or_else(|| t.strip_prefix('#'))
        .unwrap_or(t);
    let t = t.trim();
    let t = t
        .strip_prefix("/**")
        .or_else(|| t.strip_prefix("/*"))
        .unwrap_or(t);
    let t = t.strip_suffix("*/").unwrap_or(t).trim();
    let t = t.strip_prefix('*').unwrap_or(t).trim();
    let t = t
        .strip_prefix("\"\"\"")
        .or_else(|| t.strip_prefix("'''"))
        .unwrap_or(t);
    let t = t
        .strip_suffix("\"\"\"")
        .or_else(|| t.strip_suffix("'''"))
        .unwrap_or(t)
        .trim();
    if t.is_empty() || t == "\"\"\"" || t == "'''" {
        None
    } else {
        Some(t.to_string())
    }
}

fn clip_doc(s: &str) -> String {
    const MAX: usize = 120;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        let mut c: String = s.chars().take(MAX - 1).collect();
        c.push('…');
        c
    }
}

/// Draw the compressed skeleton of `files` within `budget` tokens.
///
/// `files` are already filtered; they are sorted by score (desc) then path.
/// `how` names the ranking in the closing line. `max_budget` is
/// `DEVCTX_MAX_OUTPUT_TOKENS` (0 = no cap).
pub fn render(
    mut files: Vec<FileView>,
    q: &CompressQuery,
    max_budget: usize,
    how: &str,
    tail: &[String],
) -> String {
    files.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
    });
    let asked = q.token_budget().unwrap_or(DEFAULT_COMPRESS_BUDGET);
    let cap = if max_budget == 0 {
        usize::MAX / 4
    } else {
        max_budget.max(MIN_COMPRESS_BUDGET)
    };
    let budget = if q.token_budget() == Some(0) {
        MIN_COMPRESS_BUDGET
    } else {
        asked.clamp(MIN_COMPRESS_BUDGET, cap)
    };

    let markdown = q.wants_markdown();
    let total_files = files.len();
    let total_symbols: usize = files.iter().map(|f| f.symbols).sum();

    let mut head: Vec<String> = Vec::new();
    if let Some(l) = q.label.as_deref().filter(|l| !l.trim().is_empty()) {
        head.push(l.trim().to_string());
    }

    // Greedy: take files in rank order; within a file, take lines in order.
    let closing_reserve = 220usize; // characters, worst closing line
    let room = budget.saturating_mul(4);
    let mut used = head.iter().map(|l| l.chars().count() + 1).sum::<usize>();
    used += tail.iter().map(|l| l.chars().count() + 1).sum::<usize>();

    let mut shown: Vec<(usize, usize)> = Vec::new(); // (file idx, lines kept)
    let mut shown_symbols = 0usize;
    for (fi, f) in files.iter().enumerate() {
        let header = file_header(f, markdown);
        let fence_open = if markdown {
            format!("```{}\n", f.language)
        } else {
            String::new()
        };
        let fence_close = if markdown { "```\n" } else { "" };
        let overhead =
            header.chars().count() + 1 + fence_open.chars().count() + fence_close.chars().count();
        if used + overhead + closing_reserve > room && !shown.is_empty() {
            break;
        }
        let mut kept = 0usize;
        let mut body = 0usize;
        let mut symbols_here = 0usize;
        for line in &f.lines {
            let c = line.chars().count() + 1;
            if used + overhead + body + c + closing_reserve > room
                && (kept > 0 || !shown.is_empty())
            {
                break;
            }
            body += c;
            kept += 1;
            if !line.trim_start().starts_with('#') {
                symbols_here += 1;
            }
        }
        if kept == 0 && !shown.is_empty() {
            break;
        }
        used += overhead + body;
        shown.push((fi, kept));
        shown_symbols += symbols_here;
        if kept < f.lines.len() {
            break;
        }
    }

    let shown_files = shown.len();
    let truncated =
        shown_files < total_files || shown.iter().any(|&(fi, kept)| kept < files[fi].lines.len());

    let mut text = String::new();
    for l in &head {
        text.push_str(l);
        text.push('\n');
    }
    if files.is_empty() {
        text.push_str("[devctx] compress: no matching files\n");
    }
    for &(fi, kept) in &shown {
        let f = &files[fi];
        text.push_str(&file_header(f, markdown));
        text.push('\n');
        if markdown {
            text.push_str(&format!("```{}\n", f.language));
        }
        for line in f.lines.iter().take(kept) {
            text.push_str(line);
            text.push('\n');
        }
        if markdown {
            text.push_str("```\n");
        }
        if kept < f.lines.len() {
            text.push_str("⋮\n");
        }
    }
    let left = if truncated {
        format!(
            "{} more symbols did not fit the {budget}-token budget",
            total_symbols.saturating_sub(shown_symbols)
        )
    } else {
        "complete".to_string()
    };
    text.push_str(&format!(
        "[devctx] compress: {shown_symbols} of {total_symbols} symbols in {shown_files} of {total_files} files, {how}; {left}. To read code: read_symbol / read_file.\n"
    ));
    for l in tail {
        text.push_str(l);
        text.push('\n');
    }

    if q.wants_json() {
        structured_json(&files, &shown, &text, budget, truncated, total_symbols, how)
    } else {
        // Last resort: never exceed the budget. Drop trailing file blocks
        // rather than slicing a line.
        cap_text(text, budget)
    }
}

fn file_header(f: &FileView, markdown: bool) -> String {
    if markdown {
        format!("## `{}`", f.path)
    } else {
        f.path.clone()
    }
}

fn structured_json(
    files: &[FileView],
    shown: &[(usize, usize)],
    text: &str,
    budget: usize,
    truncated: bool,
    total_symbols: usize,
    how: &str,
) -> String {
    let files_json: Vec<serde_json::Value> = shown
        .iter()
        .map(|&(fi, kept)| {
            let f = &files[fi];
            serde_json::json!({
                "path": f.path,
                "language": f.language,
                "score": f.score,
                "truncated": kept < f.lines.len(),
                "lines": f.lines.iter().take(kept).cloned().collect::<Vec<_>>(),
            })
        })
        .collect();
    serde_json::json!({
        "files": files_json,
        "ranked_by": how,
        "budget": {
            "max_tokens": budget,
            "used_tokens": tokens(text),
            "truncated": truncated,
            "shown_files": shown.len(),
            "total_files": files.len(),
            "shown_symbols": shown.iter().map(|&(fi, kept)| {
                files[fi].lines.iter().take(kept).filter(|l| !l.trim_start().starts_with('#')).count()
            }).sum::<usize>(),
            "total_symbols": total_symbols,
        },
        "text": text,
    })
    .to_string()
}

fn cap_text(text: String, budget: usize) -> String {
    if tokens(&text) <= budget {
        return text;
    }
    let room = budget.saturating_mul(4);
    let mut out = String::new();
    for line in text.lines() {
        if out.chars().count() + line.chars().count() + 1 > room {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !out.contains("[devctx] compress:") {
        out.push_str(&format!(
            "[devctx] compress: output cut to the {budget}-token budget\n"
        ));
    }
    out
}

/// Apply per-file scores from a map of path → score.
pub fn apply_scores(files: &mut [FileView], scores: &HashMap<String, f64>) {
    for f in files {
        if let Some(&s) = scores.get(&f.path) {
            f.score = s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../devctx-parse/tests/fixtures")
    }

    fn draw_fixture(rel: &str) -> FileView {
        let path = fixtures().join(rel);
        let src = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        compress_source(rel, &src).unwrap_or_else(|| panic!("no parser for {rel}"))
    }

    fn text_of(view: &FileView) -> String {
        view.lines.join("\n")
    }

    #[test]
    fn rust_fixture_keeps_signatures_and_elides_bodies() {
        let v = draw_fixture("rust/cache.rs");
        let t = text_of(&v);
        assert!(t.contains("pub struct Cached"), "{t}");
        assert!(t.contains("pub trait Named"), "{t}");
        assert!(t.contains("pub fn new"), "{t}");
        assert!(t.contains("{ … }"), "{t}");
        assert!(!t.contains("self.x"), "{t}");
        assert!(!t.contains("HashMap::new"), "{t}");
        assert!(t.contains("# A value with a hit counter."), "{t}");
        assert!(v.symbols >= 6, "{}", v.symbols);
    }

    #[test]
    fn python_fixture_keeps_signatures_and_elides_bodies() {
        let v = draw_fixture("python/orders.py");
        let t = text_of(&v);
        assert!(t.contains("class OrderService"), "{t}");
        assert!(t.contains("def find"), "{t}");
        assert!(t.contains("def main"), "{t}");
        assert!(t.contains('…'), "{t}");
        assert!(!t.contains("return self.repo.get"), "{t}");
        assert!(!t.contains("OrderService(None)"), "{t}");
    }

    #[test]
    fn go_fixture_keeps_signatures_and_elides_bodies() {
        let v = draw_fixture("go/server.go");
        let t = text_of(&v);
        assert!(
            t.contains("type Server struct") || t.contains("Server struct"),
            "{t}"
        );
        assert!(t.contains("func NewServer"), "{t}");
        assert!(t.contains("Handle"), "{t}");
        assert!(t.contains("{ … }"), "{t}");
        assert!(!t.contains("fmt.Println"), "{t}");
    }

    #[test]
    fn java_fixture_keeps_signatures_and_elides_bodies() {
        let v = draw_fixture("java/OrderService.java");
        let t = text_of(&v);
        assert!(t.contains("class OrderService"), "{t}");
        assert!(t.contains("find"), "{t}");
        assert!(t.contains("{ … }"), "{t}");
        assert!(!t.contains("repository.findById"), "{t}");
        assert!(t.contains("# Places and finds orders."), "{t}");
    }

    #[test]
    fn javascript_fixture_keeps_signatures_and_elides_bodies() {
        let v = draw_fixture("javascript/app.js");
        let t = text_of(&v);
        assert!(t.contains("class App"), "{t}");
        assert!(t.contains("function boot") || t.contains("boot"), "{t}");
        assert!(t.contains("{ … }") || t.contains('…'), "{t}");
        assert!(!t.contains("listen(port)"), "{t}");
    }

    #[test]
    fn typescript_fixture_keeps_signatures_and_elides_bodies() {
        let v = draw_fixture("typescript/token.interceptor.ts");
        let t = text_of(&v);
        assert!(
            t.contains("tokenInterceptor") || t.contains("AuthService"),
            "{t}"
        );
        assert!(t.contains('…'), "{t}");
        assert!(!t.contains("inject(AuthStore)"), "{t}");
    }

    #[test]
    fn tsx_fixture_keeps_signatures_and_elides_bodies() {
        let v = draw_fixture("tsx/Button.tsx");
        let t = text_of(&v);
        assert!(t.contains("Button"), "{t}");
        assert!(t.contains("Panel"), "{t}");
        assert!(t.contains('…'), "{t}");
        assert!(!t.contains("track('click')"), "{t}");
    }

    #[test]
    fn a_budget_of_zero_is_refused() {
        let q = CompressQuery {
            max_tokens: Some(0),
            ..Default::default()
        };
        let e = q.validate().unwrap_err();
        assert!(e.contains("max_tokens") || e.contains("budget"), "{e}");
    }

    #[test]
    fn a_path_with_dotdot_is_refused() {
        let q = CompressQuery {
            path: Some("../secret".into()),
            ..Default::default()
        };
        let e = q.validate().unwrap_err();
        assert!(e.contains("outside"), "{e}");
    }

    #[test]
    fn glob_selects_files() {
        assert!(glob_match("src/**/*.rs", "src/a/b.rs"));
        assert!(glob_match("*.rs", "lib.rs"));
        assert!(!glob_match("*.rs", "src/lib.rs"));
        assert!(path_selected("src/a.rs", Some("src"), None));
        assert!(!path_selected("tests/a.rs", Some("src"), None));
        assert!(path_selected("src/a.rs", None, Some("**/*.rs")));
        assert!(!path_selected("src/a.py", None, Some("**/*.rs")));
        assert!(path_selected("src/a.rs", Some("**/*.rs"), None));
    }

    #[test]
    fn budget_keeps_the_highest_ranked_files() {
        let mut a = compress_source("a.rs", "pub fn alpha() {\n    let secret = 1;\n}\n").unwrap();
        let mut b = compress_source("b.rs", "pub fn beta() {\n    let secret = 2;\n}\n").unwrap();
        a.score = 0.1;
        b.score = 0.9;
        let q = CompressQuery {
            max_tokens: Some(MIN_COMPRESS_BUDGET),
            ..Default::default()
        };
        let out = render(vec![a, b], &q, 8000, "ranked by test", &[]);
        assert!(tokens(&out) <= MIN_COMPRESS_BUDGET, "{out}");
        // Both tiny files fit even the floor; ranking still puts b first.
        let ib = out.find("b.rs").unwrap();
        let ia = out.find("a.rs").unwrap();
        assert!(ib < ia, "{out}");
        assert!(!out.contains("secret"), "{out}");
    }

    #[test]
    fn markdown_uses_headings_and_fences() {
        let v = compress_source("a.rs", "pub fn f() {}\n").unwrap();
        let q = CompressQuery {
            format: Some("markdown".into()),
            max_tokens: Some(8000),
            ..Default::default()
        };
        let out = render(vec![v], &q, 8000, "by path", &[]);
        assert!(out.contains("## `a.rs`"), "{out}");
        assert!(out.contains("```rust"), "{out}");
        assert!(out.contains("pub fn f() { … }"), "{out}");
    }

    #[test]
    fn json_carries_text_and_budget() {
        let v = compress_source("a.rs", "pub fn f() {}\n").unwrap();
        let q = CompressQuery {
            format: Some("json".into()),
            max_tokens: Some(8000),
            ..Default::default()
        };
        let out = render(vec![v], &q, 8000, "by path", &[]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["text"].as_str().unwrap().contains("pub fn f()"), "{v}");
        assert_eq!(v["budget"]["max_tokens"], 8000);
        assert_eq!(v["files"][0]["path"], "a.rs");
    }

    #[test]
    fn query_pairs_round_trip_the_wire_fields() {
        let q = CompressQuery::from_params(
            Some(512),
            Some(1024),
            Some("src".into()),
            Some("**/*.rs".into()),
            Some("rust".into()),
            Some("a.rs,b.rs"),
            Some("Foo.bar"),
            Some("open".into()),
            Some("markdown".into()),
        );
        let pairs = q.query_pairs();
        assert!(pairs.iter().any(|(k, v)| *k == "max_tokens" && v == "1024"));
        assert!(pairs.iter().any(|(k, v)| *k == "path" && v == "src"));
        assert!(pairs.iter().any(|(k, v)| *k == "glob" && v == "**/*.rs"));
        assert!(q.wants_markdown());
        assert_eq!(q.token_budget(), Some(1024));
    }
}
