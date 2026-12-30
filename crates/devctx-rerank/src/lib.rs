//! `devctx-rerank` — cross-encoder reranking for DevCtxEngine.
//!
//! A [`Reranker`] reorders search candidates by relevance to the query. The
//! local backend (default `local` feature) loads a fastembed built-in or a
//! lightweight ONNX MiniLM-class model; when disabled or turned off it falls
//! back to [`NoopReranker`] (identity order). A timeout or a backend error
//! keeps retriever order rather than failing the search. See
//! `docs/architecture-spec.md` §6.

pub mod catalog;
pub mod error;
pub mod fallback;
pub mod provider;

use devctx_core::config::Device;

#[cfg(feature = "local")]
pub mod download;
#[cfg(feature = "local")]
pub mod local;

pub use error::{RerankError, Result};
pub use fallback::{identity, FallbackReranker};
pub use provider::{NoopReranker, Ranked, Reranker};

/// Settings for constructing a reranker.
#[derive(Debug, Clone)]
pub struct RerankSettings {
    /// Whether reranking is enabled (else a no-op reranker is used).
    pub enabled: bool,
    /// Model key (`ms-marco` default, `mmarco-ml`, `jina-tiny`, `bge-base`,
    /// `bge-v2-m3`, `jina-turbo`, `jina-v2`), or `custom` to load `model_dir`.
    pub model: String,
    /// How many candidates to show the cross-encoder (the pool it reorders).
    pub pool: usize,
    /// Directory of a user-supplied cross-encoder (ONNX + tokenizer files).
    pub model_dir: Option<std::path::PathBuf>,
    /// Where the cross-encoder runs (`cpu` | `cuda`).
    pub device: Device,
    /// Refuse network downloads when the files are not already cached.
    /// Mirrors `embeddings.offline: true`.
    pub offline: bool,
    /// Wall-clock budget for one rerank call, in milliseconds. `0` = none.
    pub timeout_ms: u64,
    /// Pairs scored per forward pass.
    pub batch_size: usize,
}

impl Default for RerankSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            pool: 40,
            model: default_model().to_string(),
            model_dir: None,
            device: Device::Cpu,
            offline: false,
            timeout_ms: 30_000,
            batch_size: 16,
        }
    }
}

impl RerankSettings {
    /// Build settings from the project reranking section.
    ///
    /// `offline` comes from `embeddings.offline: true`: the reranker has no
    /// offline key of its own, and a machine that must not download embeddings
    /// must not download a cross-encoder either.
    pub fn from_config(cfg: &devctx_core::config::Reranking, offline: bool) -> Self {
        Self {
            enabled: cfg.enabled,
            pool: cfg.pool,
            model: cfg.model.clone(),
            model_dir: (!cfg.model_dir.is_empty()).then(|| cfg.model_dir.clone().into()),
            device: cfg.device.with_env_override(),
            offline,
            timeout_ms: cfg.timeout_ms,
            batch_size: cfg.effective_batch_size(),
        }
    }
}

#[cfg(feature = "local")]
fn default_model() -> &'static str {
    local::DEFAULT_MODEL
}

#[cfg(not(feature = "local"))]
fn default_model() -> &'static str {
    "noop"
}

/// Construct a reranker from settings. Disabled settings, or a build without the
/// `local` feature, yield a [`NoopReranker`]. A live reranker is wrapped so a
/// timeout or a backend error keeps retriever order.
pub fn create_reranker(settings: &RerankSettings) -> Result<Box<dyn Reranker>> {
    if !settings.enabled {
        return Ok(Box::new(NoopReranker));
    }
    let inner = create_local(settings)?;
    Ok(Box::new(FallbackReranker::new(inner, settings.timeout_ms)))
}

#[cfg(feature = "local")]
fn create_local(settings: &RerankSettings) -> Result<Box<dyn Reranker>> {
    Ok(Box::new(
        local::LocalReranker::load(
            &settings.model,
            settings.model_dir.as_deref(),
            settings.device,
            settings.offline,
            settings.batch_size,
        )?
        .with_pool(settings.pool),
    ))
}

#[cfg(not(feature = "local"))]
fn create_local(_settings: &RerankSettings) -> Result<Box<dyn Reranker>> {
    Ok(Box::new(NoopReranker))
}

/// Whether a downloadable reranker's files are already in the shared cache.
pub fn download_ready(key: &str) -> bool {
    #[cfg(feature = "local")]
    {
        download::cache_dir(key)
            .ok()
            .is_some_and(|dir| download::is_ready(&dir))
    }
    #[cfg(not(feature = "local"))]
    {
        let _ = key;
        false
    }
}

/// Fetch a downloadable reranker into the shared cache. Built-ins are a no-op
/// here: fastembed fetches those on first load.
pub fn download_model(key: &str) -> Result<std::path::PathBuf> {
    #[cfg(feature = "local")]
    {
        download::ensure(key, false)
    }
    #[cfg(not(feature = "local"))]
    {
        let _ = key;
        Err(RerankError::Backend(
            "this build has no local reranker".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_yields_noop() {
        let r = create_reranker(&RerankSettings {
            pool: 40,
            model_dir: None,
            enabled: false,
            model: "ms-marco".into(),
            device: Device::Cpu,
            offline: false,
            timeout_ms: 30_000,
            batch_size: 16,
        })
        .unwrap();
        assert_eq!(r.name(), "noop");
    }
}
