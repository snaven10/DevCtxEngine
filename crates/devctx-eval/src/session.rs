//! Scripted agent sessions: tool calls, payload tokens, estimated cost.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::compact::compact_search;
use crate::metrics::{cost_usd, tokens};

const SESSION_JSON: &str = include_str!("../data/session-tasks.json");

/// One realistic question about a pinned repository.
#[derive(Debug, Clone, Deserialize)]
pub struct Task {
    pub id: String,
    pub question: String,
    pub gold_file: String,
    pub grep: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TaskFile {
    repo: String,
    tasks: Vec<Task>,
}

/// How the scripted agent looks things up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Policy {
    /// `rg` for the task keywords, then read matching files.
    GrepRead,
    /// Hybrid search, JSON payload, then read the top hit.
    DevctxJson,
    /// Hybrid search, compact payload, then read the top hit.
    DevctxCompact,
}

impl Policy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GrepRead => "grep-read",
            Self::DevctxJson => "devctx-json",
            Self::DevctxCompact => "devctx-compact",
        }
    }
}

/// Measurements for one task under one policy.
#[derive(Debug, Clone, Serialize)]
pub struct TaskRun {
    pub task: String,
    pub policy: String,
    pub tool_calls: usize,
    pub tokens: usize,
    /// Tokens of the search (or grep) payload alone, without the file read.
    pub search_tokens: usize,
    pub cost_usd: f64,
    pub success: bool,
    pub gold_file: String,
}

/// Aggregate of [`TaskRun`]s for one policy.
#[derive(Debug, Clone, Serialize)]
pub struct PolicySummary {
    pub policy: String,
    pub tasks: usize,
    pub successes: usize,
    pub tool_calls: usize,
    pub tokens: usize,
    pub search_tokens: usize,
    pub mean_tool_calls: f64,
    pub mean_tokens: f64,
    pub cost_usd: f64,
}

/// Load the committed session tasks.
pub fn load_tasks() -> Result<(String, Vec<Task>)> {
    let file: TaskFile =
        serde_json::from_str(SESSION_JSON).context("parsing session-tasks.json")?;
    Ok((file.repo, file.tasks))
}

/// Run every policy on every task against an indexed checkout.
pub fn run_session(
    repo: &Path,
    search_json: impl Fn(&str) -> Result<String>,
    usd_per_million: f64,
) -> Result<(Vec<TaskRun>, Vec<PolicySummary>)> {
    let (_repo_name, tasks) = load_tasks()?;
    let mut runs = Vec::new();
    for task in &tasks {
        runs.push(run_grep(repo, task, usd_per_million)?);
        let json = search_json(&task.question)?;
        runs.push(run_devctx(
            repo,
            task,
            Policy::DevctxJson,
            &json,
            usd_per_million,
        )?);
        runs.push(run_devctx(
            repo,
            task,
            Policy::DevctxCompact,
            &json,
            usd_per_million,
        )?);
    }
    let summaries = summarize(&runs);
    Ok((runs, summaries))
}

fn run_grep(repo: &Path, task: &Task, usd_per_million: f64) -> Result<TaskRun> {
    let mut payload = String::new();
    let mut tool_calls = 0usize;
    let mut files = Vec::new();

    for kw in &task.grep {
        tool_calls += 1;
        let out = grep(repo, kw)?;
        payload.push_str(&out);
        for line in out.lines() {
            if let Some(path) = line.split(':').next() {
                if !path.is_empty() && !files.iter().any(|f| f == path) {
                    files.push(path.to_string());
                }
            }
        }
    }

    let search_tok = tokens(&payload);

    // A realistic agent opens a few matching files, not every hit.
    let mut success = false;
    for path in files.iter().take(3) {
        tool_calls += 1;
        let full = repo.join(path);
        let text = fs::read_to_string(&full).unwrap_or_default();
        payload.push_str(&text);
        if path_matches(path, &task.gold_file) {
            success = true;
            break;
        }
    }
    if files.iter().any(|p| path_matches(p, &task.gold_file)) {
        success = true;
    }

    let tok = tokens(&payload);
    Ok(TaskRun {
        task: task.id.clone(),
        policy: Policy::GrepRead.as_str().into(),
        tool_calls,
        tokens: tok,
        search_tokens: search_tok,
        cost_usd: cost_usd(tok, usd_per_million),
        success,
        gold_file: task.gold_file.clone(),
    })
}

fn run_devctx(
    repo: &Path,
    task: &Task,
    policy: Policy,
    json: &str,
    usd_per_million: f64,
) -> Result<TaskRun> {
    let payload_search = match policy {
        Policy::DevctxCompact => compact_search(json),
        _ => json.to_string(),
    };
    let search_tok = tokens(&payload_search);
    let mut payload = payload_search;
    let mut tool_calls = 1usize;
    let hits = parse_hit_files(json);
    let success_search = hits.iter().any(|f| path_matches(f, &task.gold_file));

    if let Some(top) = hits.first() {
        tool_calls += 1;
        let full = repo.join(top);
        if let Ok(text) = fs::read_to_string(&full) {
            payload.push_str(&text);
        }
    }

    let tok = tokens(&payload);
    Ok(TaskRun {
        task: task.id.clone(),
        policy: policy.as_str().into(),
        tool_calls,
        tokens: tok,
        search_tokens: search_tok,
        cost_usd: cost_usd(tok, usd_per_million),
        success: success_search,
        gold_file: task.gold_file.clone(),
    })
}

fn parse_hit_files(json: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(arr) = v.get("results").and_then(|r| r.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for hit in arr {
        if let Some(f) = hit.get("file").and_then(|x| x.as_str()) {
            if !out.iter().any(|x| x == f) {
                out.push(f.to_string());
            }
        }
    }
    out
}

fn path_matches(got: &str, gold: &str) -> bool {
    got == gold || got.ends_with(gold) || gold.ends_with(got)
}

fn grep(repo: &Path, keyword: &str) -> Result<String> {
    let rg = Command::new("rg")
        .args(["-n", "--no-heading", "-S", "-g", "!target/**", keyword])
        .current_dir(repo)
        .output();
    match rg {
        Ok(out) if out.status.success() || out.status.code() == Some(1) => {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        _ => {
            let out = Command::new("grep")
                .args(["-R", "-n", "-I", keyword, "."])
                .current_dir(repo)
                .output()
                .context("running grep")?;
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        }
    }
}

fn summarize(runs: &[TaskRun]) -> Vec<PolicySummary> {
    let policies = [
        Policy::GrepRead.as_str(),
        Policy::DevctxJson.as_str(),
        Policy::DevctxCompact.as_str(),
    ];
    policies
        .iter()
        .map(|p| {
            let subset: Vec<_> = runs.iter().filter(|r| r.policy == *p).collect();
            let tasks = subset.len();
            let successes = subset.iter().filter(|r| r.success).count();
            let tool_calls: usize = subset.iter().map(|r| r.tool_calls).sum();
            let tokens: usize = subset.iter().map(|r| r.tokens).sum();
            let search_tokens: usize = subset.iter().map(|r| r.search_tokens).sum();
            let cost: f64 = subset.iter().map(|r| r.cost_usd).sum();
            PolicySummary {
                policy: (*p).to_string(),
                tasks,
                successes,
                tool_calls,
                tokens,
                search_tokens,
                mean_tool_calls: if tasks == 0 {
                    0.0
                } else {
                    tool_calls as f64 / tasks as f64
                },
                mean_tokens: if tasks == 0 {
                    0.0
                } else {
                    tokens as f64 / tasks as f64
                },
                cost_usd: cost,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_tasks_load_and_gold_files_exist_in_this_repo() {
        let (_repo, tasks) = load_tasks().unwrap();
        assert!(tasks.len() >= 10);
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for t in &tasks {
            let p = root.join(&t.gold_file);
            assert!(p.is_file(), "gold file missing: {}", t.gold_file);
            assert!(!t.question.is_empty());
            assert!(!t.grep.is_empty());
        }
    }
}
