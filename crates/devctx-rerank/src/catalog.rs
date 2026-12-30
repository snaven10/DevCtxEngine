//! Known reranker keys: fastembed built-ins and the lightweight ONNX models
//! this crate downloads itself.
//!
//! fastembed 4 ships no MiniLM-class cross-encoder, which is why the historical
//! built-ins are all over a gigabyte. The lightweight keys close that gap:
//! they are ordinary HuggingFace ONNX exports, fetched into the shared model
//! cache on first use, then loaded through the same user-defined path as
//! `model_dir`.

/// How a catalogued key is obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A fastembed built-in, downloaded by fastembed on first use.
    Builtin,
    /// An ONNX export we fetch into `model_cache_dir()/rerank-<key>/`.
    Hub {
        /// HuggingFace repository id.
        repo: &'static str,
        /// ONNX files to try, first hit wins. Quantized CPU builds come first.
        onnx: &'static [&'static str],
    },
}

/// One selectable reranker.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    /// Config / CLI key.
    pub key: &'static str,
    /// Languages the model was trained for.
    pub languages: &'static str,
    /// Approximate download size of the preferred ONNX file.
    pub size: &'static str,
    /// One-line note for `devctx models` and the init wizard.
    pub note: &'static str,
    /// Where the weights come from.
    pub source: Source,
}

/// Preferred quantized ONNX names for the official cross-encoder exports.
/// `quint8_avx2` is the portable x86 build; `qint8_arm64` is the ARM one.
const MINILM_ONNX: &[&str] = &[
    #[cfg(target_arch = "aarch64")]
    "onnx/model_qint8_arm64.onnx",
    "onnx/model_quint8_avx2.onnx",
    "onnx/model_qint8_arm64.onnx",
    "onnx/model_quantized.onnx",
    "onnx/model.onnx",
    "model.onnx",
];

/// Jina publishes `model_quantized.onnx` rather than the avx2 name.
const JINA_TINY_ONNX: &[&str] = &[
    "onnx/model_quantized.onnx",
    "onnx/model_int8.onnx",
    "onnx/model.onnx",
    "model.onnx",
];

/// Every key `reranking.model` accepts, besides `custom`.
pub const MODELS: &[Spec] = &[
    Spec {
        key: "ms-marco",
        languages: "English",
        size: "~23 MB",
        note: "MiniLM-L6 cross-encoder; default, fastest on CPU",
        source: Source::Hub {
            repo: "cross-encoder/ms-marco-MiniLM-L6-v2",
            onnx: MINILM_ONNX,
        },
    },
    Spec {
        key: "mmarco-ml",
        languages: "15 languages",
        size: "~119 MB",
        note: "multilingual MiniLM; pick this when code or queries are not English",
        source: Source::Hub {
            repo: "cross-encoder/mmarco-mMiniLMv2-L12-H384-v1",
            onnx: MINILM_ONNX,
        },
    },
    Spec {
        key: "jina-tiny",
        languages: "English",
        size: "~33 MB",
        note: "jina-reranker-v1-tiny; long context, English only",
        source: Source::Hub {
            repo: "jinaai/jina-reranker-v1-tiny-en",
            onnx: JINA_TINY_ONNX,
        },
    },
    Spec {
        key: "jina-turbo",
        languages: "English",
        size: "~150 MB",
        note: "fastembed built-in; faster than the BGE models, English only",
        source: Source::Builtin,
    },
    Spec {
        key: "bge-base",
        languages: "English/Chinese",
        size: "~1.1 GB",
        note: "historical default; accurate, slow on CPU",
        source: Source::Builtin,
    },
    Spec {
        key: "bge-v2-m3",
        languages: "multilingual",
        size: "~2.2 GB",
        note: "largest built-in; ~180 s per search at pool 100 on CPU",
        source: Source::Builtin,
    },
    Spec {
        key: "jina-v2",
        languages: "multilingual",
        size: "~1.1 GB",
        note: "fastembed built-in; CC-BY-NC, kept so existing configs still load",
        source: Source::Builtin,
    },
];

/// Look up a catalogued key. Empty means the default (`ms-marco`).
pub fn find(key: &str) -> Option<&'static Spec> {
    let key = if key.is_empty() { "ms-marco" } else { key };
    MODELS.iter().find(|s| s.key == key)
}

/// Tokenizer / config files stored next to a downloaded ONNX export.
pub const TOKENIZER_FILES: &[(&str, bool)] = &[
    ("tokenizer.json", true),
    ("config.json", true),
    ("special_tokens_map.json", false),
    ("tokenizer_config.json", false),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_lightweight_keys_are_catalogued() {
        assert_eq!(find("").unwrap().key, "ms-marco");
        for k in [
            "ms-marco",
            "mmarco-ml",
            "jina-tiny",
            "bge-base",
            "bge-v2-m3",
        ] {
            assert!(find(k).is_some(), "missing {k}");
        }
        assert!(find("nope").is_none());
        assert!(matches!(
            find("ms-marco").unwrap().source,
            Source::Hub { .. }
        ));
        assert_eq!(find("bge-base").unwrap().source, Source::Builtin);
    }
}
