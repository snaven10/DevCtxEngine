//! Retrieval datasets: the committed CoSQA sample, or the full test split.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

const SAMPLE_JSON: &str = include_str!("../data/cosqa-sample.json");

const COSQA_TEST_URL: &str =
    "https://raw.githubusercontent.com/Jun-jie-Huang/CoCLR/main/data/search/cosqa-retrieval-test-500.json";
const COSQA_MAP_URL: &str =
    "https://raw.githubusercontent.com/Jun-jie-Huang/CoCLR/main/data/search/code_idx_map.txt";

/// One retrieval query and the corpus id of its gold snippet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub id: String,
    pub query: String,
    pub gold: String,
}

/// One snippet in the retrieval corpus.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snippet {
    pub id: String,
    pub code: String,
}

/// A retrieval dataset ready to materialize as a git repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dataset {
    pub name: String,
    pub source: String,
    pub license: String,
    pub queries: Vec<Query>,
    pub corpus: Vec<Snippet>,
}

/// Which public retrieval set to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatasetKind {
    /// Committed 80-query / 318-snippet CoSQA sample.
    Sample,
    /// Full CoSQA retrieval test: 500 queries, 6 267-function codebase.
    CosqaTest,
}

impl DatasetKind {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "sample" | "cosqa-sample" => Ok(Self::Sample),
            "cosqa-test" | "cosqa" => Ok(Self::CosqaTest),
            other => bail!("unknown dataset {other:?}: use sample or cosqa-test"),
        }
    }
}

/// Load the committed sample.
pub fn load_sample() -> Result<Dataset> {
    serde_json::from_str(SAMPLE_JSON).context("parsing committed cosqa-sample.json")
}

/// Download (or reuse) the full CoSQA retrieval test split and build a dataset.
pub fn load_cosqa_test(cache_dir: &Path, fetch: bool) -> Result<Dataset> {
    fs::create_dir_all(cache_dir)?;
    let test_path = cache_dir.join("cosqa-retrieval-test-500.json");
    let map_path = cache_dir.join("code_idx_map.txt");
    if fetch || !test_path.exists() || !map_path.exists() {
        download(COSQA_TEST_URL, &test_path)?;
        download(COSQA_MAP_URL, &map_path)?;
    }
    if !test_path.exists() || !map_path.exists() {
        bail!(
            "CoSQA test files missing in {}; re-run with --fetch",
            cache_dir.display()
        );
    }
    cosqa_from_files(&test_path, &map_path)
}

fn download(url: &str, dest: &Path) -> Result<()> {
    eprintln!("fetching {url}");
    let resp = ureq::get(url)
        .call()
        .with_context(|| format!("GET {url}"))?;
    let mut reader = resp.into_reader();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes)?;
    fs::write(dest, bytes).with_context(|| format!("writing {}", dest.display()))?;
    Ok(())
}

#[derive(Debug, Deserialize)]
struct CosqaRow {
    idx: String,
    doc: String,
    retrieval_idx: i64,
}

fn cosqa_from_files(test_path: &Path, map_path: &Path) -> Result<Dataset> {
    let rows: Vec<CosqaRow> = serde_json::from_str(&fs::read_to_string(test_path)?)
        .with_context(|| format!("parsing {}", test_path.display()))?;
    let code_map: BTreeMap<String, i64> = serde_json::from_str(&fs::read_to_string(map_path)?)
        .with_context(|| format!("parsing {}", map_path.display()))?;

    let mut corpus: Vec<Snippet> = code_map
        .into_iter()
        .map(|(code, idx)| Snippet {
            id: idx.to_string(),
            code,
        })
        .collect();
    corpus.sort_by(|a, b| a.id.cmp(&b.id));

    let queries = rows
        .into_iter()
        .map(|r| Query {
            id: r.idx,
            query: r.doc,
            gold: r.retrieval_idx.to_string(),
        })
        .collect();

    Ok(Dataset {
        name: "cosqa-retrieval-test".into(),
        source: "CoSQA retrieval test split (Jun-jie-Huang/CoCLR)".into(),
        license: "CoSQA: Computational Use of Data Agreement (CUDA)".into(),
        queries,
        corpus,
    })
}

/// Write each snippet as `snippets/{id}.py` under `root`.
pub fn materialize_corpus(dataset: &Dataset, root: &Path) -> Result<()> {
    let dir = root.join("snippets");
    fs::create_dir_all(&dir)?;
    for snip in &dataset.corpus {
        let path = dir.join(format!("{}.py", snip.id));
        let mut body = snip.code.clone();
        if !body.ends_with('\n') {
            body.push('\n');
        }
        fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

/// Corpus id encoded in a search hit path (`snippets/123.py` → `123`).
pub fn snippet_id_from_path(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    let stem = name.strip_suffix(".py")?;
    if stem.chars().all(|c| c.is_ascii_digit()) {
        Some(stem.to_string())
    } else {
        None
    }
}

/// Ranked unique snippet ids from search hits, first occurrence wins.
pub fn ranked_ids(files: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for f in files {
        if let Some(id) = snippet_id_from_path(f) {
            if !out.iter().any(|x| x == &id) {
                out.push(id);
            }
        }
    }
    out
}

/// Cache directory for downloaded datasets, under the evaluation workdir.
pub fn cache_dir(workdir: &Path) -> PathBuf {
    workdir.join("cache")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_sample_loads_and_golds_are_in_the_corpus() {
        let ds = load_sample().unwrap();
        assert_eq!(ds.queries.len(), 80);
        assert!(ds.corpus.len() >= 80);
        let ids: std::collections::HashSet<_> = ds.corpus.iter().map(|s| s.id.as_str()).collect();
        for q in &ds.queries {
            assert!(ids.contains(q.gold.as_str()), "missing gold {}", q.gold);
            assert!(!q.query.trim().is_empty());
        }
    }

    #[test]
    fn snippet_id_from_search_paths() {
        assert_eq!(
            snippet_id_from_path("snippets/1640.py").as_deref(),
            Some("1640")
        );
        assert_eq!(
            snippet_id_from_path("/tmp/corpus/snippets/7.py").as_deref(),
            Some("7")
        );
        assert_eq!(snippet_id_from_path("src/lib.rs"), None);
    }

    #[test]
    fn ranked_ids_dedup_chunks_of_the_same_file() {
        let files = vec![
            "snippets/1.py".into(),
            "snippets/1.py".into(),
            "snippets/2.py".into(),
        ];
        assert_eq!(ranked_ids(&files), vec!["1".to_string(), "2".to_string()]);
    }
}
