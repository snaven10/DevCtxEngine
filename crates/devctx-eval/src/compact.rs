//! Compact rendering of a search JSON payload.
//!
//! Mirrors `devctx_mcp::format` for the `search` tool so the session benchmark
//! measures the same markdown an MCP client would receive with
//! `format: "compact"`. The eval crate does not depend on `devctx-mcp` (that
//! would pull DuckDB into a binary whose job is to shell out to `devctx`).

use serde_json::Value;

/// Compact markdown for a `search` JSON object (`{"results":[...]}`).
pub fn compact_search(json: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return json.to_string();
    };
    let results = value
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
    append_notes(&value, &mut out);
    out
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("")
}

fn num_field(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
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

fn append_notes(v: &Value, out: &mut String) {
    if let Some(w) = v.get("warning").and_then(|x| x.as_str()) {
        out.push_str(&format!("[devctx] warning: {w}\n"));
    }
    if let Some(o) = v.get("omitted") {
        let count = o.get("count").and_then(|c| c.as_u64()).unwrap_or(0);
        let reason = o.get("reason").and_then(|r| r.as_str()).unwrap_or("limit");
        if count > 0 {
            out.push_str(&format!("[devctx] omitted: {count} ({reason})\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compact_search_is_smaller_than_pretty_json() {
        let json = json!({
            "results": [
                {
                    "score": 0.8123,
                    "file": "src/db.rs",
                    "start_line": 12,
                    "end_line": 40,
                    "symbol": "connect",
                    "kind": "code",
                    "text": "pub fn connect(url: &str) -> Result<Pool> {\n    Pool::open(url)\n}\n",
                    "anchored": true
                }
            ]
        });
        let pretty = serde_json::to_string_pretty(&json).unwrap();
        let compact = compact_search(&pretty);
        assert!(compact.contains("src/db.rs`:12-40"), "{compact}");
        assert!(compact.contains("**connect**"), "{compact}");
        assert!(compact.contains("anchored"), "{compact}");
        assert!(compact.len() < pretty.len(), "{compact}\n---\n{pretty}");
    }
}
