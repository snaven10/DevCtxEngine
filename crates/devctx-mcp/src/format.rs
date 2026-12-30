//! Compact MCP output: markdown/text that keeps the signal of a tool answer
//! (paths, line ranges, symbols, scores, short snippets) and drops the JSON
//! punctuation that spends a model's context.
//!
//! JSON remains the default. A call asks for compact with `format: "compact"`;
//! a session default comes from `DEVCTX_MCP_FORMAT` (`json` | `compact`), which
//! the CLI sets from `--format` or from `mcp.output` in the project config.

use serde_json::Value;

/// How a tool answer is serialized for the MCP client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// The historical JSON (or native text of `repo_map` / `skeleton` / `compress` / …).
    Json,
    /// Compact markdown/text.
    Compact,
}

impl OutputFormat {
    /// Parse `json` | `compact` | `markdown` | `text`. Empty is JSON.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "json" => Ok(Self::Json),
            "compact" | "markdown" | "md" | "text" => Ok(Self::Compact),
            other => Err(format!(
                "format must be \"json\" or \"compact\" (markdown/text), not {other:?}"
            )),
        }
    }

    /// The name written in docs and config.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Compact => "compact",
        }
    }
}

/// Resolve the format of one call: the call's `format`, then
/// `DEVCTX_MCP_FORMAT`, then JSON.
pub fn resolve(per_call: Option<&str>) -> Result<OutputFormat, String> {
    if let Some(raw) = per_call.map(str::trim).filter(|s| !s.is_empty()) {
        return OutputFormat::parse(raw);
    }
    match std::env::var("DEVCTX_MCP_FORMAT") {
        Ok(v) if !v.trim().is_empty() => OutputFormat::parse(&v),
        _ => Ok(OutputFormat::Json),
    }
}

/// Apply the resolved format to a tool's native answer.
///
/// JSON (the default) returns `out` unchanged. Compact turns a JSON object or
/// array into markdown; a tool that already answers text (`repo_map`,
/// `skeleton`, `compress`, `read_file`, `build_context`, `summarize`) is left as it is.
pub fn emit(tool: &str, per_call: Option<&str>, out: String) -> Result<String, String> {
    match resolve(per_call)? {
        OutputFormat::Json => Ok(out),
        OutputFormat::Compact => Ok(compact(tool, &out)),
    }
}

/// Compact rendering of `out` for `tool`. Non-JSON stays as it is.
pub fn compact(tool: &str, out: &str) -> String {
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return out.to_string();
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return out.to_string();
    };
    let mut body = match tool {
        "search" | "search_project" => compact_search(&value),
        "grep" => compact_grep(&value),
        "read_symbol" => compact_read_symbol(&value),
        "get_references" => compact_references(&value),
        "impact_analysis" => compact_impact(&value),
        "detect_changes" => compact_detect(&value),
        "traverse" => compact_traverse(&value),
        "repo_map" => compact_repo_map(&value),
        "skeleton" => compact_skeleton(&value),
        "compress" => compact_compress(&value),
        "recall" | "memory_context" | "memories_by_symbol" | "memories_by_file" => {
            compact_memories(tool, &value)
        }
        "search_routes" | "routes_for_handler" => compact_routes(&value),
        "list_projects" => compact_projects(&value),
        "index_status" => compact_index_status(&value),
        "plan_status" => compact_plan_status(&value),
        _ => compact_generic(tool, &value),
    };
    append_notes(&value, &mut body);
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body
}

/// Characters / 4, rounded up — the same estimate `repo_map` uses.
pub fn tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

fn compact_search(v: &Value) -> String {
    let results = v
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = format!("# search ({} hits)\n", results.len());
    for (i, hit) in results.iter().enumerate() {
        let file = str_field(hit, "file");
        let start = num_field(hit, "start_line");
        let end = num_field(hit, "end_line");
        let symbol = str_field(hit, "symbol");
        let score = hit.get("score").and_then(|s| s.as_f64());
        let kind = str_field(hit, "kind");
        out.push_str(&format!("{}. `{file}`", i + 1));
        if !start.is_empty() {
            out.push_str(&format!(":{start}"));
            if !end.is_empty() && end != start {
                out.push_str(&format!("-{end}"));
            }
        }
        if !symbol.is_empty() {
            out.push_str(&format!("  **{symbol}**"));
        }
        if let Some(s) = score {
            out.push_str(&format!("  score={s:.3}"));
        }
        if !kind.is_empty() {
            out.push_str(&format!("  [{kind}]"));
        }
        if hit.get("anchored").and_then(|a| a.as_bool()) == Some(true) {
            out.push_str("  anchored");
        }
        out.push('\n');
        let snippet = clip_snippet(str_field(hit, "text"), 240);
        if !snippet.is_empty() {
            for line in snippet.lines().take(6) {
                out.push_str("   ");
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

fn compact_grep(v: &Value) -> String {
    let results = v
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = format!("# grep ({} hits)\n", results.len());
    for (i, hit) in results.iter().enumerate() {
        let file = str_field(hit, "file");
        let line = num_field(hit, "line");
        out.push_str(&format!("{}. `{file}`", i + 1));
        if !line.is_empty() {
            out.push_str(&format!(":{line}"));
        }
        out.push('\n');
        let snippet = clip_snippet(str_field(hit, "snippet"), 240);
        if !snippet.is_empty() {
            out.push_str("   ");
            out.push_str(&snippet);
            out.push('\n');
        }
    }
    out
}

fn compact_read_symbol(v: &Value) -> String {
    let name = str_field(v, "symbol");
    let defs = v
        .get("definitions")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = format!("# read_symbol `{name}` ({} definitions)\n", defs.len());
    for d in &defs {
        let file = str_field(d, "file");
        let start = num_field(d, "start_line");
        let end = num_field(d, "end_line");
        let kind = first_str(d, &["kind", "type"]);
        let q = first_str(d, &["qualified", "symbol"]);
        out.push_str(&format!("## {q}"));
        if !kind.is_empty() {
            out.push_str(&format!("  [{kind}]"));
        }
        out.push('\n');
        out.push_str(&format!("`{file}`"));
        if !start.is_empty() {
            out.push_str(&format!(":{start}"));
            if !end.is_empty() && end != start {
                out.push_str(&format!("-{end}"));
            }
        }
        out.push('\n');
        let code = str_field(d, "code");
        if !code.is_empty() {
            out.push_str("```\n");
            out.push_str(&clip_snippet(code, 1200));
            if !code.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("```\n");
        }
    }
    if let Some(s) = v.get("suggestions").and_then(|s| s.as_array()) {
        if !s.is_empty() {
            out.push_str("suggestions:");
            for item in s {
                if let Some(t) = item.as_str() {
                    out.push_str(&format!(" `{t}`"));
                } else if let Some(t) = item.get("symbol").and_then(|x| x.as_str()) {
                    out.push_str(&format!(" `{t}`"));
                }
            }
            out.push('\n');
        }
    }
    out
}

fn compact_references(v: &Value) -> String {
    let name = str_field(v, "symbol");
    let refs = v
        .get("references")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = format!("# get_references `{name}` ({} sites)\n", refs.len());
    for r in &refs {
        let file = str_field(r, "file");
        let line = any_field(r, &["line", "start_line"]);
        let src = first_str(r, &["source", "symbol", "caller"]);
        out.push_str(&format!("- `{file}`"));
        if !line.is_empty() {
            out.push_str(&format!(":{line}"));
        }
        if !src.is_empty() {
            out.push_str(&format!("  {src}"));
        }
        let conf = str_field(r, "confidence");
        if !conf.is_empty() {
            out.push_str(&format!("  {conf}"));
        }
        let via = str_field(r, "via");
        if !via.is_empty() {
            out.push_str(&format!("  via {via}"));
        }
        out.push('\n');
    }
    out
}

fn compact_impact(v: &Value) -> String {
    let name = str_field(v, "symbol");
    let mut out = format!("# impact_analysis `{name}`\n");
    for (key, title) in [("upstream", "callers"), ("downstream", "callees")] {
        let rows = v
            .get(key)
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        out.push_str(&format!("## {title} ({})\n", rows.len()));
        for r in &rows {
            let sym = first_str(r, &["symbol", "name"]);
            let file = str_field(r, "file");
            let line = any_field(r, &["line", "start_line"]);
            let depth = num_field(r, "depth");
            out.push_str(&format!("- **{sym}**"));
            if !file.is_empty() {
                out.push_str(&format!("  `{file}`"));
                if !line.is_empty() {
                    out.push_str(&format!(":{line}"));
                }
            }
            if !depth.is_empty() {
                out.push_str(&format!("  d={depth}"));
            }
            let via = str_field(r, "via");
            if !via.is_empty() {
                out.push_str(&format!("  via {via}"));
            }
            out.push('\n');
        }
    }
    out
}

fn compact_detect(v: &Value) -> String {
    let mut out = String::from("# detect_changes\n");
    let summary = str_field(v, "summary");
    if !summary.is_empty() {
        out.push_str(summary);
        out.push('\n');
    }
    if let Some(level) = v.pointer("/risk/level").and_then(|l| l.as_str()) {
        out.push_str(&format!("risk: **{level}**\n"));
        if let Some(reasons) = v.pointer("/risk/reasons").and_then(|r| r.as_array()) {
            for r in reasons {
                if let Some(t) = r.as_str() {
                    out.push_str(&format!("- {t}\n"));
                }
            }
        }
    }
    section_paths(&mut out, "changed files", v.get("changed_files"), "path");
    section_symbols(&mut out, "changed symbols", v.get("changed_symbols"));
    section_symbols(&mut out, "impacted symbols", v.get("impacted_symbols"));
    if let Some(tests) = v.get("affected_tests").and_then(|t| t.as_array()) {
        out.push_str(&format!("## affected tests ({})\n", tests.len()));
        for t in tests {
            let sym = first_str(t, &["symbol", "name"]);
            let file = str_field(t, "file");
            let reason = str_field(t, "reason");
            let dist = num_field(t, "distance");
            out.push_str(&format!("- **{sym}**"));
            if !file.is_empty() {
                out.push_str(&format!("  `{file}`"));
            }
            if !reason.is_empty() {
                out.push_str(&format!("  {reason}"));
            }
            if !dist.is_empty() {
                out.push_str(&format!("  d={dist}"));
            }
            out.push('\n');
        }
    }
    out
}

fn compact_traverse(v: &Value) -> String {
    let nodes = v
        .get("nodes")
        .and_then(|n| n.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = format!("# traverse ({} nodes)\n", nodes.len());
    if let Some(root) = v.get("root") {
        let name = first_str(root, &["symbol", "name"]);
        if !name.is_empty() {
            out.push_str(&format!("root: **{name}**\n"));
        }
    }
    for n in &nodes {
        let sym = first_str(n, &["symbol", "name"]);
        let file = str_field(n, "file");
        let line = any_field(n, &["line", "start_line"]);
        let depth = num_field(n, "depth");
        let kind = str_field(n, "kind");
        out.push_str(&format!("- **{sym}**"));
        if !kind.is_empty() {
            out.push_str(&format!("  [{kind}]"));
        }
        if !file.is_empty() {
            out.push_str(&format!("  `{file}`"));
            if !line.is_empty() {
                out.push_str(&format!(":{line}"));
            }
        }
        if !depth.is_empty() {
            out.push_str(&format!("  d={depth}"));
        }
        out.push('\n');
    }
    out
}

fn compact_repo_map(v: &Value) -> String {
    if let Some(text) = v.get("text").and_then(|t| t.as_str()) {
        return text.to_string();
    }
    compact_generic("repo_map", v)
}

fn compact_skeleton(v: &Value) -> String {
    if let Some(text) = v.get("text").and_then(|t| t.as_str()) {
        return text.to_string();
    }
    compact_generic("skeleton", v)
}

fn compact_compress(v: &Value) -> String {
    if let Some(text) = v.get("text").and_then(|t| t.as_str()) {
        return text.to_string();
    }
    compact_generic("compress", v)
}

fn compact_memories(tool: &str, v: &Value) -> String {
    let rows = v
        .get("memories")
        .or_else(|| v.get("results"))
        .and_then(|m| m.as_array())
        .cloned()
        .or_else(|| v.as_array().cloned())
        .unwrap_or_default();
    let mut out = format!("# {tool} ({} memories)\n", rows.len());
    for m in &rows {
        let title = first_str(m, &["title", "id"]);
        let kind = first_str(m, &["type", "memory_type"]);
        let scope = str_field(m, "scope");
        let score = m.get("score").and_then(|s| s.as_f64());
        out.push_str(&format!("- **{title}**"));
        if !kind.is_empty() {
            out.push_str(&format!("  [{kind}]"));
        }
        if !scope.is_empty() {
            out.push_str(&format!("  {scope}"));
        }
        if let Some(s) = score {
            out.push_str(&format!("  score={s:.3}"));
        }
        out.push('\n');
        let content = clip_snippet(str_field(m, "content"), 280);
        if !content.is_empty() {
            out.push_str("  ");
            out.push_str(&content.replace('\n', " "));
            out.push('\n');
        }
    }
    out
}

fn compact_routes(v: &Value) -> String {
    let rows = v
        .get("routes")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = format!("# routes ({})\n", rows.len());
    for r in &rows {
        let method = str_field(r, "method");
        let path = str_field(r, "path");
        let handler = str_field(r, "handler");
        let file = str_field(r, "file");
        let line = num_field(r, "line");
        out.push_str(&format!("- **{method}** `{path}`"));
        if !handler.is_empty() {
            out.push_str(&format!("  {handler}"));
        }
        if !file.is_empty() {
            out.push_str(&format!("  `{file}`"));
            if !line.is_empty() {
                out.push_str(&format!(":{line}"));
            }
        }
        out.push('\n');
    }
    out
}

fn compact_projects(v: &Value) -> String {
    let rows = v
        .get("projects")
        .and_then(|p| p.as_array())
        .cloned()
        .or_else(|| v.as_array().cloned())
        .unwrap_or_default();
    let mut out = format!("# list_projects ({})\n", rows.len());
    for p in &rows {
        let name = str_field(p, "name");
        let path = str_field(p, "path");
        out.push_str(&format!("- **{name}**  `{path}`"));
        if p.get("indexed").and_then(|i| i.as_bool()) == Some(true) {
            out.push_str("  indexed");
        }
        out.push('\n');
    }
    out
}

fn compact_index_status(v: &Value) -> String {
    let mut out = String::from("# index_status\n");
    for key in [
        "indexed",
        "up_to_date",
        "extractor_stale",
        "branch",
        "last_commit",
        "file_count",
        "chunk_count",
        "symbol_count",
    ] {
        if let Some(val) = v.get(key) {
            if !val.is_null() {
                out.push_str(&format!("- {key}: {}\n", scalar(val)));
            }
        }
    }
    out
}

fn compact_plan_status(v: &Value) -> String {
    if let Some(plans) = v.get("plans").and_then(|p| p.as_array()) {
        let mut out = format!("# plan_status ({} plans)\n", plans.len());
        for p in plans {
            let id = first_str(p, &["id", "plan"]);
            let title = str_field(p, "title");
            out.push_str(&format!("- **{id}**"));
            if !title.is_empty() {
                out.push_str(&format!("  {title}"));
            }
            out.push('\n');
        }
        return out;
    }
    compact_generic("plan_status", v)
}

fn compact_generic(tool: &str, v: &Value) -> String {
    let mut out = format!("# {tool}\n");
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if matches!(
                    k.as_str(),
                    "warning"
                        | "omitted"
                        | "omitted_for_budget"
                        | "branch_fallback"
                        | "resolved_project"
                ) {
                    continue;
                }
                match val {
                    Value::Array(items) => {
                        out.push_str(&format!("## {k} ({})\n", items.len()));
                        for item in items.iter().take(40) {
                            out.push_str("- ");
                            out.push_str(&brief(item));
                            out.push('\n');
                        }
                    }
                    Value::Object(_) => {
                        out.push_str(&format!("- {k}: {}\n", brief(val)));
                    }
                    _ => {
                        out.push_str(&format!("- {k}: {}\n", scalar(val)));
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                out.push_str("- ");
                out.push_str(&brief(item));
                out.push('\n');
            }
        }
        other => {
            out.push_str(&scalar(other));
            out.push('\n');
        }
    }
    out
}

fn append_notes(v: &Value, out: &mut String) {
    if let Some(p) = v.get("resolved_project").and_then(|x| x.as_str()) {
        out.push_str(&format!("[devctx] resolved_project: {p}\n"));
    }
    if let Some(w) = v.get("warning").and_then(|x| x.as_str()) {
        out.push_str(&format!("[devctx] warning: {w}\n"));
    }
    if let Some(f) = v.get("branch_fallback") {
        let why = f
            .get("why")
            .and_then(|w| w.as_str())
            .unwrap_or("answered from another branch");
        out.push_str(&format!("[devctx] branch_fallback: {why}\n"));
    }
    if let Some(o) = v.get("omitted") {
        let count = o.get("count").and_then(|c| c.as_u64()).unwrap_or(0);
        let reason = o.get("reason").and_then(|r| r.as_str()).unwrap_or("limit");
        if count > 0 {
            out.push_str(&format!("[devctx] omitted: {count} ({reason})\n"));
        }
    }
}

fn section_paths(out: &mut String, title: &str, rows: Option<&Value>, key: &str) {
    let Some(arr) = rows.and_then(|r| r.as_array()) else {
        return;
    };
    out.push_str(&format!("## {title} ({})\n", arr.len()));
    for r in arr {
        let path = first_str(r, &[key, "file"]);
        let status = str_field(r, "status");
        out.push_str(&format!("- `{path}`"));
        if !status.is_empty() {
            out.push_str(&format!("  {status}"));
        }
        out.push('\n');
    }
}

fn section_symbols(out: &mut String, title: &str, rows: Option<&Value>) {
    let Some(arr) = rows.and_then(|r| r.as_array()) else {
        return;
    };
    out.push_str(&format!("## {title} ({})\n", arr.len()));
    for r in arr {
        let sym = first_str(r, &["symbol", "name"]);
        let file = str_field(r, "file");
        let line = any_field(r, &["line", "start_line"]);
        let end = num_field(r, "end_line");
        out.push_str(&format!("- **{sym}**"));
        if !file.is_empty() {
            out.push_str(&format!("  `{file}`"));
            if !line.is_empty() {
                out.push_str(&format!(":{line}"));
                if !end.is_empty() && end != line {
                    out.push_str(&format!("-{end}"));
                }
            }
        }
        out.push('\n');
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("")
}

fn first_str<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return s;
            }
        }
    }
    ""
}

fn num_field(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn any_field(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        let n = num_field(v, k);
        if !n.is_empty() {
            return n;
        }
        let s = str_field(v, k);
        if !s.is_empty() {
            return s.to_string();
        }
    }
    String::new()
}

fn scalar(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => brief(other),
    }
}

fn brief(v: &Value) -> String {
    match v {
        Value::Object(_) => {
            let sym = first_str(v, &["symbol", "name", "title", "path", "file", "id"]);
            let file = str_field(v, "file");
            if !sym.is_empty() && !file.is_empty() && file != sym {
                format!("{sym}  `{file}`")
            } else if !sym.is_empty() {
                sym.to_string()
            } else {
                clip_snippet(&v.to_string(), 160)
            }
        }
        Value::String(s) => s.clone(),
        other => scalar(other),
    }
}

fn clip_snippet(s: &str, max: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_accepts_json_and_compact_aliases() {
        assert_eq!(OutputFormat::parse("json").unwrap(), OutputFormat::Json);
        assert_eq!(
            OutputFormat::parse("compact").unwrap(),
            OutputFormat::Compact
        );
        assert_eq!(
            OutputFormat::parse("markdown").unwrap(),
            OutputFormat::Compact
        );
        assert!(OutputFormat::parse("xml").is_err());
    }

    #[test]
    fn json_is_the_default_and_emit_leaves_it_alone() {
        let raw = r#"{"results":[]}"#.to_string();
        assert_eq!(emit("search", None, raw.clone()).unwrap(), raw);
        assert_eq!(emit("search", Some("json"), raw.clone()).unwrap(), raw);
    }

    #[test]
    fn compact_search_keeps_path_lines_symbol_score_and_is_smaller() {
        let json = json!({
            "results": [
                {
                    "score": 0.8123,
                    "file": "src/db.rs",
                    "start_line": 12,
                    "end_line": 40,
                    "symbol": "connect",
                    "kind": "code",
                    "text": "pub fn connect(url: &str) -> Result<Pool> {\n    Pool::open(url)\n}\n"
                },
                {
                    "score": 0.701,
                    "file": "src/pool.rs",
                    "start_line": 4,
                    "end_line": 9,
                    "symbol": "Pool::open",
                    "kind": "code",
                    "text": "impl Pool { pub fn open(url: &str) -> Result<Self> { todo!() } }"
                }
            ],
            "omitted": { "count": 2, "reason": "budget" }
        });
        let pretty = serde_json::to_string_pretty(&json).unwrap();
        let compact = compact("search", &pretty);
        assert!(compact.contains("src/db.rs`:12-40"), "{compact}");
        assert!(compact.contains("**connect**"), "{compact}");
        assert!(compact.contains("score=0.812"), "{compact}");
        assert!(compact.contains("pub fn connect"), "{compact}");
        assert!(
            compact.contains("[devctx] omitted: 2 (budget)"),
            "{compact}"
        );
        assert!(
            tokens(&compact) * 4 < tokens(&pretty) * 3,
            "compact {} vs json {}",
            tokens(&compact),
            tokens(&pretty)
        );
        assert!(compact.len() < pretty.len(), "{compact}\n---\n{pretty}");
    }

    #[test]
    fn compact_detect_changes_lists_risk_files_and_tests() {
        let json = json!({
            "summary": "1 changed file(s), 1 changed symbol(s), 1 impacted symbol(s), 1 affected test(s); risk medium",
            "risk": { "level": "medium", "reasons": ["public symbol changed"] },
            "changed_files": [{ "path": "src/lib.rs", "status": "modified" }],
            "changed_symbols": [{ "symbol": "helper", "file": "src/lib.rs", "line": 1, "end_line": 3 }],
            "impacted_symbols": [{ "symbol": "caller", "file": "src/lib.rs", "line": 5 }],
            "affected_tests": [{ "symbol": "helper_works", "file": "src/lib.rs", "reason": "direct", "distance": 0 }]
        });
        let compact = compact("detect_changes", &json.to_string());
        assert!(compact.contains("risk: **medium**"), "{compact}");
        assert!(compact.contains("`src/lib.rs`"), "{compact}");
        assert!(compact.contains("**helper**"), "{compact}");
        assert!(compact.contains("**helper_works**"), "{compact}");
        assert!(compact.contains("direct"), "{compact}");
    }

    #[test]
    fn compact_read_symbol_and_references_keep_locations() {
        let symbol = json!({
            "symbol": "charge",
            "definitions": [{
                "qualified": "Card.charge",
                "kind": "method",
                "file": "src/pay.rs",
                "start_line": 40,
                "end_line": 55,
                "code": "fn charge(&self) { self.capture() }"
            }]
        });
        let c = compact("read_symbol", &symbol.to_string());
        assert!(c.contains("Card.charge"), "{c}");
        assert!(c.contains("`src/pay.rs`:40-55"), "{c}");
        assert!(c.contains("fn charge"), "{c}");

        let refs = json!({
            "symbol": "charge",
            "references": [{ "file": "src/api.rs", "line": 18, "source": "checkout", "confidence": "high", "via": "calls" }]
        });
        let c = compact("get_references", &refs.to_string());
        assert!(c.contains("`src/api.rs`:18"), "{c}");
        assert!(c.contains("checkout"), "{c}");
    }

    #[test]
    fn compact_leaves_native_text_alone() {
        let map = "src/a.rs\n│ fn run()\n[devctx] repo map: 1 of 1 symbols in 1 files\n";
        assert_eq!(compact("repo_map", map), map);
        assert_eq!(
            emit("skeleton", Some("compact"), map.to_string()).unwrap(),
            map
        );
    }

    #[test]
    fn compact_repo_map_json_unwraps_text() {
        let v = json!({
            "text": "src/a.rs\n│ fn run()\n",
            "budget": { "max_tokens": 256, "used_tokens": 20, "truncated": false }
        });
        let c = compact("repo_map", &v.to_string());
        assert!(c.starts_with("src/a.rs"), "{c}");
        assert!(!c.contains("\"budget\""), "{c}");
    }

    #[test]
    fn compact_grep_keeps_path_line_and_snippet() {
        let json = json!({
            "results": [
                { "file": "src/auth.rs", "line": 12, "snippet": "pub fn verify_token()", "language": "rust" }
            ]
        });
        let compact = compact("grep", &json.to_string());
        assert!(compact.contains("src/auth.rs`:12"), "{compact}");
        assert!(compact.contains("verify_token"), "{compact}");
        assert!(!compact.contains("\"snippet\""), "{compact}");
    }

    #[test]
    fn unknown_format_is_an_error() {
        let err = emit("search", Some("xml"), "{}".into()).unwrap_err();
        assert!(err.contains("json") && err.contains("compact"), "{err}");
    }
}
