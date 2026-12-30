//! Quick benchmark: trigram grep vs a naive scan of the same files, and vs
//! ripgrep when `rg` is on PATH.
//!
//! ```bash
//! cargo run -p devctx-search --example grep_bench --release
//! ```
//!
//! Builds a synthetic corpus (default 4000 files of ~2 KiB), indexes it into
//! an in-memory store, then times a rare identifier lookup.
//!
//! Comparisons:
//! - `trigram`: posting intersection, then match the candidate files
//! - `naive-store`: load every indexed file from DuckDB, then scan
//! - `naive-ram`: scan the same files already held in memory
//! - `naive-disk`: read every corpus file from disk, then scan
//! - `ripgrep`: `rg` over the corpus directory

use std::process::Command;
use std::time::Instant;

use devctx_search::grep::{grep, naive_scan, GrepQuery};
use devctx_store::Store;

fn main() {
    let files_n: usize = std::env::var("GREP_BENCH_FILES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4000);
    let dir = std::env::temp_dir().join(format!("devctx_grep_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let store = Store::open_in_memory(3).unwrap();
    let needle = "rare_trigram_bench_token_zz";
    let t_index = Instant::now();
    for i in 0..files_n {
        let rel = format!("src/mod_{i:04}.rs");
        let body = if i == files_n / 2 {
            format!("pub fn {needle}() {{}}\n// padding {}\n", "x".repeat(1800))
        } else {
            format!(
                "pub fn common_fn_{i}() {{ let value = {i}; }}\n// padding {}\n",
                "abcdefghij".repeat(180)
            )
        };
        store
            .replace_trigram_file("bench", "main", &rel, "rust", &format!("h{i}"), &body)
            .unwrap();
        let path = dir.join(&rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let index_ms = t_index.elapsed().as_secs_f64() * 1000.0;

    let query = GrepQuery {
        pattern: needle.into(),
        limit: 50,
        ..Default::default()
    };

    // Warm the store so the timed lookup is not the first DuckDB query.
    let _ = grep(&store, "bench", "main", &query).unwrap();

    let t0 = Instant::now();
    let indexed = grep(&store, "bench", "main", &query).unwrap();
    let trigram_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t_load = Instant::now();
    let files = store.list_trigram_files("bench", "main").unwrap();
    let naive_store = naive_scan(&files, &query).unwrap();
    let naive_store_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    let t1 = Instant::now();
    let scanned = naive_scan(&files, &query).unwrap();
    let naive_ram_ms = t1.elapsed().as_secs_f64() * 1000.0;

    let t_disk = Instant::now();
    let disk_hits = disk_scan(&dir, needle);
    let naive_disk_ms = t_disk.elapsed().as_secs_f64() * 1000.0;

    println!("corpus: {files_n} files");
    println!("index:  {index_ms:.0} ms");
    println!(
        "trigram:     {trigram_ms:.2} ms  hits={} candidates={} scanned={}",
        indexed.hits.len(),
        indexed.candidates,
        indexed.scanned
    );
    println!(
        "naive-store: {naive_store_ms:.2} ms  hits={}",
        naive_store.len()
    );
    println!("naive-ram:   {naive_ram_ms:.2} ms  hits={}", scanned.len());
    println!("naive-disk:  {naive_disk_ms:.2} ms  hits={disk_hits}");
    if naive_store_ms > 0.0 {
        println!(
            "speedup vs naive-store: {:.1}x",
            naive_store_ms / trigram_ms.max(0.001)
        );
    }
    if naive_disk_ms > 0.0 {
        println!(
            "speedup vs naive-disk:  {:.1}x",
            naive_disk_ms / trigram_ms.max(0.001)
        );
    }

    match Command::new("rg")
        .args(["--line-number", needle, dir.to_str().unwrap()])
        .output()
    {
        Ok(_) => {
            let t2 = Instant::now();
            let out = Command::new("rg")
                .args(["--line-number", needle, dir.to_str().unwrap()])
                .output()
                .unwrap();
            let rg_ms = t2.elapsed().as_secs_f64() * 1000.0;
            let rg_hits = String::from_utf8_lossy(&out.stdout).lines().count();
            println!("ripgrep:     {rg_ms:.2} ms  hits={rg_hits}");
        }
        Err(_) => println!("ripgrep: not on PATH, skipped"),
    }

    assert_eq!(indexed.hits.len(), 1);
    assert_eq!(scanned.len(), 1);
    assert_eq!(naive_store.len(), 1);
    assert_eq!(disk_hits, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

fn disk_scan(dir: &std::path::Path, needle: &str) -> usize {
    let mut hits = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else {
                continue;
            };
            for line in text.lines() {
                if line.contains(needle) {
                    hits += 1;
                }
            }
        }
    }
    hits
}
