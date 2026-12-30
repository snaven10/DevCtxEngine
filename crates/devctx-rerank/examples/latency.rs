//! Warm-latency microbench for a loaded reranker.
//!
//! ```text
//! cargo run --release -p devctx-rerank --example latency -- ms-marco 40 8 1800
//! ```
//!
//! The optional fourth argument pads each candidate to that many characters,
//! so the figure is closer to a real 512-token chunk than to a one-liner.
//!
//! Ignored by `cargo test`. Needs the model on disk (or the network to fetch it).

use std::time::Instant;

use devctx_core::config::Device;
use devctx_rerank::local::LocalReranker;
use devctx_rerank::Reranker;

fn main() {
    let mut args = std::env::args().skip(1);
    let model = args.next().unwrap_or_else(|| "ms-marco".into());
    let pool: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(40);
    let rounds: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(8);
    let chars: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let batch: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(16);

    let load_started = Instant::now();
    let reranker = LocalReranker::load(&model, None, Device::Cpu, false, batch).expect("load");
    let load_ms = load_started.elapsed().as_millis();

    let query = "where do we run the indexing pipeline";
    let candidates: Vec<String> = if let Ok(dir) = std::env::var("LATENCY_DIR") {
        real_candidates(&dir, pool, chars.max(1800))
    } else {
        (0..pool)
            .map(|i| {
                let mut text = format!(
                    "fn pipeline_step_{i}() {{\n    \
                     // candidate {i}: indexing walks git, parses, chunks and embeds\n    \
                     let changed = git_diff();\n    \
                     for path in changed {{ store.upsert(embed(chunk(path))); }}\n\
                     }}\n"
                );
                if chars > text.len() {
                    text.push_str(&" let step = parse_and_embed(path); ".repeat(chars));
                    text.truncate(chars);
                }
                text
            })
            .collect()
    };

    // Warm the session; the first call pays graph setup.
    let _ = reranker.rerank(query, &candidates, pool).expect("warmup");

    let mut samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t = Instant::now();
        let out = reranker.rerank(query, &candidates, pool).expect("rerank");
        samples.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(out.len(), pool);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = samples[samples.len() / 2];
    let p95 = samples[((samples.len() as f64 * 0.95) as usize).min(samples.len() - 1)];
    println!(
        "model={model} pool={pool} chars={} batch={batch} load_ms={load_ms} p50_ms={p50:.1} p95_ms={p95:.1} rounds={rounds}",
        candidates.iter().map(|c| c.len()).sum::<usize>() / candidates.len().max(1)
    );
}

fn real_candidates(dir: &str, pool: usize, chars: usize) -> Vec<String> {
    let mut files: Vec<_> = walk(std::path::Path::new(dir));
    files.sort();
    files
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "rs" || e == "md"))
        .take(pool)
        .map(|p| {
            let mut text = std::fs::read_to_string(&p).unwrap_or_default();
            if text.len() > chars {
                text.truncate(chars);
            }
            text
        })
        .collect()
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
