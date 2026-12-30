//! Markdown and JSON reports.

use std::fs;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::session::{PolicySummary, TaskRun};

/// Retrieval metrics for one search mode.
#[derive(Debug, Clone, Serialize)]
pub struct ModeMetrics {
    pub mode: String,
    pub queries: usize,
    pub recall_at_1: f64,
    pub recall_at_5: f64,
    pub recall_at_10: f64,
    pub mrr: f64,
    pub ndcg_at_10: f64,
}

/// Per-query retrieval detail.
#[derive(Debug, Clone, Serialize)]
pub struct QueryScore {
    pub id: String,
    pub query: String,
    pub gold: String,
    pub mode: String,
    pub rank: Option<usize>,
}

/// Full evaluation report.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub generated_at: String,
    pub devctx_version: String,
    pub model: String,
    pub dataset: String,
    pub dataset_source: String,
    pub corpus_size: usize,
    pub query_count: usize,
    pub retrieval: Vec<ModeMetrics>,
    pub retrieval_queries: Vec<QueryScore>,
    pub session_repo: Option<String>,
    pub session: Vec<PolicySummary>,
    pub session_tasks: Vec<TaskRun>,
    pub usd_per_million_tokens: f64,
    pub notes: Vec<String>,
}

/// Write `report.json` and `report.md` under `out_dir`.
pub fn write(report: &Report, out_dir: &Path) -> Result<()> {
    fs::create_dir_all(out_dir)?;
    fs::write(
        out_dir.join("report.json"),
        serde_json::to_string_pretty(report)? + "\n",
    )?;
    fs::write(out_dir.join("report.md"), markdown(report))?;
    Ok(())
}

fn markdown(r: &Report) -> String {
    let mut o = String::new();
    o.push_str("# DevCtxEngine public evaluation\n\n");
    o.push_str(&format!("- Generated: `{}`\n", r.generated_at));
    o.push_str(&format!("- Binary: `{}`\n", r.devctx_version));
    o.push_str(&format!("- Embedding model: `{}`\n", r.model));
    o.push_str(&format!(
        "- Retrieval dataset: `{}` ({} queries, {} snippets)\n",
        r.dataset, r.query_count, r.corpus_size
    ));
    o.push_str(&format!("- Source: {}\n", r.dataset_source));
    o.push_str(&format!(
        "- Cost assumption: ${:.2} per million input tokens; tokens = characters / 4\n\n",
        r.usd_per_million_tokens
    ));

    if !r.retrieval.is_empty() {
        o.push_str("## Retrieval quality\n\n");
        o.push_str("| Mode | Recall@1 | Recall@5 | Recall@10 | MRR | nDCG@10 |\n");
        o.push_str("|---|---:|---:|---:|---:|---:|\n");
        for m in &r.retrieval {
            o.push_str(&format!(
                "| {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} |\n",
                m.mode, m.recall_at_1, m.recall_at_5, m.recall_at_10, m.mrr, m.ndcg_at_10
            ));
        }
        o.push('\n');
    }

    if !r.session.is_empty() {
        o.push_str("## Session payload\n\n");
        if let Some(repo) = &r.session_repo {
            o.push_str(&format!("Corpus: `{repo}`.\n\n"));
        }
        o.push_str(
            "| Policy | Success | Tool calls | Search tokens | Total tokens | Mean tokens/task | Est. cost (USD) |\n",
        );
        o.push_str("|---|---:|---:|---:|---:|---:|---:|\n");
        for s in &r.session {
            o.push_str(&format!(
                "| {} | {}/{} | {} | {} | {} | {:.0} | {:.4} |\n",
                s.policy,
                s.successes,
                s.tasks,
                s.tool_calls,
                s.search_tokens,
                s.tokens,
                s.mean_tokens,
                s.cost_usd
            ));
        }
        o.push('\n');
    }

    if !r.notes.is_empty() {
        o.push_str("## Notes\n\n");
        for n in &r.notes {
            o.push_str(&format!("- {n}\n"));
        }
        o.push('\n');
    }
    o
}
