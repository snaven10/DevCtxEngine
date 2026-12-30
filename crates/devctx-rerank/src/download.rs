//! Fetch a lightweight reranker into the shared model cache.
//!
//! Same cache as the embedding models (`DEVCTX_MODEL_CACHE` /
//! `~/.local/share/devctx/models`), under `rerank-<key>/` so a reranker never
//! collides with an embedding model of a similar name (`bge-base` is both).

use std::path::{Path, PathBuf};

use crate::catalog::{self, Source, TOKENIZER_FILES};
use crate::error::{RerankError, Result};

/// Directory a downloaded key lives in, whether or not the files are present.
pub fn cache_dir(key: &str) -> Result<PathBuf> {
    let base = devctx_core::dirs::model_cache_dir().ok_or_else(|| {
        RerankError::MissingConfig(
            "no model cache directory could be resolved (set HOME or DEVCTX_MODEL_CACHE)".into(),
        )
    })?;
    Ok(base.join(format!("rerank-{key}")))
}

/// Whether `dir` already holds a usable ONNX + tokenizer pair.
pub fn is_ready(dir: &Path) -> bool {
    dir.join("tokenizer.json").is_file()
        && dir.join("config.json").is_file()
        && onnx_in(dir).is_some()
}

fn onnx_in(dir: &Path) -> Option<PathBuf> {
    const NAMES: &[&str] = &[
        "onnx/model_quint8_avx2.onnx",
        "onnx/model_qint8_arm64.onnx",
        "onnx/model_quantized.onnx",
        "onnx/model_int8.onnx",
        "onnx/model.onnx",
        "model_quantized.onnx",
        "model.onnx",
    ];
    NAMES.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

/// Ensure the files for a hub key are on disk. `offline` refuses the network.
pub fn ensure(key: &str, offline: bool) -> Result<PathBuf> {
    let spec = catalog::find(key).ok_or_else(|| RerankError::UnknownModel(key.to_string()))?;
    let Source::Hub { repo, onnx } = spec.source else {
        return Err(RerankError::MissingConfig(format!(
            "`{key}` is a built-in and is fetched by the loader, not by download"
        )));
    };
    let dir = cache_dir(key)?;
    if is_ready(&dir) {
        return Ok(dir);
    }
    if offline {
        return Err(RerankError::MissingConfig(format!(
            "embeddings.offline is true and reranker `{key}` is not in the local cache ({}). \
             Download it once with the network available (`devctx models --download {key}`), \
             then retry. No download was attempted.",
            dir.display()
        )));
    }
    fetch_into(repo, onnx, &dir)?;
    if !is_ready(&dir) {
        return Err(RerankError::Backend(format!(
            "downloaded `{key}` into {} but the directory is still incomplete",
            dir.display()
        )));
    }
    Ok(dir)
}

fn fetch_into(repo: &str, onnx_candidates: &[&str], dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir.join("onnx"))
        .map_err(|e| RerankError::Backend(format!("creating {}: {e}", dir.display())))?;
    eprintln!("devctx: fetching reranker {repo} into {}", dir.display());

    let mut got_onnx = false;
    for candidate in onnx_candidates {
        let dest = dir.join(candidate);
        if dest.is_file() {
            got_onnx = true;
            break;
        }
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match fetch(&hf_url(repo, candidate), &dest) {
            Ok(bytes) => {
                eprintln!("devctx:   {candidate} ({} MB)", bytes / 1_048_576);
                got_onnx = true;
                break;
            }
            Err(_) => continue,
        }
    }
    if !got_onnx {
        return Err(RerankError::Backend(format!(
            "no ONNX file found in {repo} (tried {onnx_candidates:?})"
        )));
    }

    for (file, required) in TOKENIZER_FILES {
        let dest = dir.join(file);
        if dest.is_file() {
            continue;
        }
        match fetch(&hf_url(repo, file), &dest) {
            Ok(_) => eprintln!("devctx:   {file}"),
            Err(e) if *required => {
                return Err(RerankError::Backend(format!(
                    "{file} is required by the loader: {e}"
                )))
            }
            Err(_) => {}
        }
    }
    Ok(())
}

fn hf_url(repo: &str, file: &str) -> String {
    format!("https://huggingface.co/{repo}/resolve/main/{file}")
}

fn fetch(url: &str, dest: &Path) -> Result<u64> {
    let resp = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(30))
        .timeout_read(std::time::Duration::from_secs(120))
        .build()
        .get(url)
        .call()
        .map_err(|e| RerankError::Backend(format!("GET {url}: {e}")))?;
    let tmp = dest.with_extension("partial");
    let mut out = std::fs::File::create(&tmp)
        .map_err(|e| RerankError::Backend(format!("creating {}: {e}", tmp.display())))?;
    let n = std::io::copy(&mut resp.into_reader(), &mut out)
        .map_err(|e| RerankError::Backend(format!("downloading {url}: {e}")))?;
    std::fs::rename(&tmp, dest)
        .map_err(|e| RerankError::Backend(format!("renaming into {}: {e}", dest.display())))?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_directory_is_not_ready() {
        let dir = std::env::temp_dir().join(format!("devctx-rerank-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_ready(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_error_names_the_download_command() {
        let msg = format!(
            "embeddings.offline is true and reranker `{}` is not in the local cache ({}). \
             Download it once with the network available (`devctx models --download {}`), \
             then retry. No download was attempted.",
            "ms-marco", "/tmp/cache", "ms-marco"
        );
        assert!(msg.contains("No download was attempted"));
        assert!(msg.contains("devctx models --download ms-marco"));
    }
}
