//! `eval` — public retrieval-quality and session-payload benchmark.

mod compact;
mod dataset;
mod engine;
mod metrics;
mod report;
mod session;

use std::path::PathBuf;
use std::process::Command;

use anyhow::Result;
use clap::Parser;

use crate::dataset::DatasetKind;
use crate::engine::Sandbox;
use crate::metrics::{mean, mrr, ndcg_at, recall_at};
use crate::report::{ModeMetrics, QueryScore, Report};

/// Run the public evaluation suite and write Markdown/JSON reports.
#[derive(Debug, Parser)]
#[command(name = "eval", version, about)]
struct Cli {
    /// Directory for reports (`report.md`, `report.json`).
    #[arg(long, default_value = "eval-out")]
    out: PathBuf,
    /// Sandbox and download cache. Default: `.devctx-eval` in the workspace.
    #[arg(long)]
    workdir: Option<PathBuf>,
    /// Path to the `devctx` binary.
    #[arg(long)]
    devctx: Option<PathBuf>,
    /// Embedding model key (`minilm-l6`, `bge-small`, …).
    #[arg(long, default_value = "minilm-l6")]
    model: String,
    /// Retrieval set: `sample` (committed) or `cosqa-test` (full, needs --fetch once).
    #[arg(long, default_value = "sample")]
    dataset: String,
    /// Download CoSQA files when using `--dataset cosqa-test`.
    #[arg(long)]
    fetch: bool,
    /// Hits requested per query.
    #[arg(long, default_value_t = 10)]
    limit: usize,
    /// Skip retrieval quality.
    #[arg(long)]
    skip_retrieval: bool,
    /// Skip the session payload benchmark.
    #[arg(long)]
    skip_session: bool,
    /// Reuse an existing sandbox index instead of wiping `.devctx-eval`.
    #[arg(long)]
    reuse: bool,
    /// Session corpus (defaults to this workspace).
    #[arg(long)]
    session_repo: Option<PathBuf>,
    /// USD per million input tokens, for the session cost column.
    #[arg(long, default_value_t = 3.0)]
    usd_per_million: f64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let workspace = workspace_root();
    let workdir = cli
        .workdir
        .clone()
        .unwrap_or_else(|| workspace.join(".devctx-eval"));
    let workdir = if workdir.is_absolute() {
        workdir
    } else {
        std::env::current_dir()?.join(workdir)
    };
    std::fs::create_dir_all(&workdir)?;
    let out = if cli.out.is_absolute() {
        cli.out.clone()
    } else {
        std::env::current_dir()?.join(&cli.out)
    };

    let devctx = engine::find_devctx(cli.devctx.as_deref())?;
    let version = devctx_version(&devctx);
    eprintln!("using {} ({version})", devctx.display());

    let model_cache = std::env::var_os("DEVCTX_MODEL_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.join(".devctx-test-models"));

    let mut notes = vec![
        "Retrieval is document-level: chunks of the same snippet count as one hit at the first rank that snippet appears.".into(),
        "Reranking is off (`rerank: false`), matching the default project config.".into(),
        "Session policies are scripted, not a live LLM: they measure tool calls and payload, not answer quality of a model.".into(),
        "The grep-read baseline runs `rg` for each keyword, then reads up to three matching files.".into(),
        "DevCtxEngine session policies issue one hybrid search (limit 5) and read the top hit.".into(),
        "Search tokens count only the search (or grep) payload; total tokens also include the file read.".into(),
    ];

    let mut report = Report {
        generated_at: utc_now(),
        devctx_version: version,
        model: cli.model.clone(),
        dataset: String::new(),
        dataset_source: String::new(),
        corpus_size: 0,
        query_count: 0,
        retrieval: Vec::new(),
        retrieval_queries: Vec::new(),
        session_repo: None,
        session: Vec::new(),
        session_tasks: Vec::new(),
        usd_per_million_tokens: cli.usd_per_million,
        notes: Vec::new(),
    };

    if !cli.skip_retrieval {
        let kind = DatasetKind::parse(&cli.dataset)?;
        let ds = match kind {
            DatasetKind::Sample => dataset::load_sample()?,
            DatasetKind::CosqaTest => {
                dataset::load_cosqa_test(&dataset::cache_dir(&workdir), cli.fetch)?
            }
        };
        report.dataset = ds.name.clone();
        report.dataset_source = ds.source.clone();
        report.corpus_size = ds.corpus.len();
        report.query_count = ds.queries.len();

        let sandbox = Sandbox::open(workdir.join("retrieval"), model_cache.clone(), cli.reuse)?;
        let repo = engine::prepare_retrieval_repo(&devctx, &sandbox, &ds, &cli.model)?;
        let server = engine::start_server(&devctx, &sandbox, &repo)?;
        for mode in ["keyword", "vector", "hybrid"] {
            eprintln!("retrieval {mode}: {} queries", ds.queries.len());
            let mut r1 = Vec::new();
            let mut r5 = Vec::new();
            let mut r10 = Vec::new();
            let mut rr = Vec::new();
            let mut nd = Vec::new();
            for q in &ds.queries {
                let json = engine::search(&server.addr, &q.query, mode, cli.limit)?;
                let files = engine::hit_files(&json)?;
                let ranked = dataset::ranked_ids(&files);
                let rank = metrics::gold_rank(&ranked, &q.gold);
                r1.push(recall_at(&ranked, &q.gold, 1));
                r5.push(recall_at(&ranked, &q.gold, 5));
                r10.push(recall_at(&ranked, &q.gold, 10));
                rr.push(mrr(&ranked, &q.gold));
                nd.push(ndcg_at(&ranked, &q.gold, 10));
                report.retrieval_queries.push(QueryScore {
                    id: q.id.clone(),
                    query: q.query.clone(),
                    gold: q.gold.clone(),
                    mode: mode.into(),
                    rank,
                });
            }
            report.retrieval.push(ModeMetrics {
                mode: mode.into(),
                queries: ds.queries.len(),
                recall_at_1: mean(&r1),
                recall_at_5: mean(&r5),
                recall_at_10: mean(&r10),
                mrr: mean(&rr),
                ndcg_at_10: mean(&nd),
            });
        }
        engine::stop_server(&devctx, &sandbox, &repo);
        drop(server);
    } else {
        notes.push("Retrieval was skipped (`--skip-retrieval`).".into());
    }

    if !cli.skip_session {
        let source = cli
            .session_repo
            .clone()
            .unwrap_or_else(|| workspace.clone());
        let sandbox = Sandbox::open(workdir.join("session"), model_cache, cli.reuse)?;
        let repo = engine::prepare_session_repo(&devctx, &sandbox, &source, &cli.model)?;
        let server = engine::start_server(&devctx, &sandbox, &repo)?;
        let addr = server.addr.clone();
        let (runs, summaries) = session::run_session(
            &repo,
            |q| engine::search(&addr, q, "hybrid", 5),
            cli.usd_per_million,
        )?;
        report.session_repo = Some(
            source
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session-repo")
                .to_string(),
        );
        report.session = summaries;
        report.session_tasks = runs;
        engine::stop_server(&devctx, &sandbox, &repo);
        drop(server);
    } else {
        notes.push("Session benchmark was skipped (`--skip-session`).".into());
    }

    report.notes = notes;
    report::write(&report, &out)?;
    println!("{}", std::fs::read_to_string(out.join("report.md"))?);
    eprintln!("wrote {}", out.join("report.md").display());
    Ok(())
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn devctx_version(bin: &std::path::Path) -> String {
    Command::new(bin)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn utc_now() -> String {
    Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}
