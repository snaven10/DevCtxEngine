//! Timeout and error fallback around any [`Reranker`].
//!
//! A search that cannot rerank is still a useful search: the retriever already
//! ordered the hits. Timing out or failing the cross-encoder therefore returns
//! that order instead of failing the call. The work may still finish on a
//! background thread; the next search waits on the model as usual.

use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use crate::error::Result;
use crate::provider::{Ranked, Reranker};

/// Retriever order, truncated to `top_k`. Scores descend so a later sort by
/// score cannot reverse it.
pub fn identity(candidates_len: usize, top_k: usize) -> Vec<Ranked> {
    let n = candidates_len.min(top_k);
    (0..n)
        .map(|i| Ranked {
            index: i,
            score: (candidates_len - i) as f32,
        })
        .collect()
}

/// Wraps a reranker so a timeout or a backend error keeps retriever order.
pub struct FallbackReranker {
    inner: Arc<dyn Reranker>,
    timeout: Duration,
}

impl FallbackReranker {
    /// `timeout_ms == 0` disables the timeout; errors still fall back.
    pub fn new(inner: Box<dyn Reranker>, timeout_ms: u64) -> Self {
        Self {
            inner: Arc::from(inner),
            timeout: Duration::from_millis(timeout_ms),
        }
    }
}

impl Reranker for FallbackReranker {
    fn rerank(&self, query: &str, candidates: &[String], top_k: usize) -> Result<Vec<Ranked>> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        if self.timeout.is_zero() {
            return match self.inner.rerank(query, candidates, top_k) {
                Ok(ranked) => Ok(ranked),
                Err(e) => {
                    eprintln!("devctx: warning: rerank failed ({e}); keeping retriever order");
                    Ok(identity(candidates.len(), top_k))
                }
            };
        }

        let inner = Arc::clone(&self.inner);
        let query = query.to_string();
        let docs = candidates.to_vec();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = tx.send(inner.rerank(&query, &docs, top_k));
        });
        match rx.recv_timeout(self.timeout) {
            Ok(Ok(ranked)) => Ok(ranked),
            Ok(Err(e)) => {
                eprintln!("devctx: warning: rerank failed ({e}); keeping retriever order");
                Ok(identity(candidates.len(), top_k))
            }
            Err(_) => {
                eprintln!(
                    "devctx: warning: rerank exceeded {} ms; keeping retriever order",
                    self.timeout.as_millis()
                );
                Ok(identity(candidates.len(), top_k))
            }
        }
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn pool(&self) -> usize {
        self.inner.pool()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::RerankError;
    use std::thread;
    use std::time::Instant;

    struct Slow;
    impl Reranker for Slow {
        fn rerank(&self, _q: &str, candidates: &[String], top_k: usize) -> Result<Vec<Ranked>> {
            thread::sleep(Duration::from_millis(400));
            // Reverse order, so a successful rerank is distinguishable from identity.
            let n = candidates.len();
            Ok((0..n.min(top_k))
                .map(|i| Ranked {
                    index: n - 1 - i,
                    score: (i + 1) as f32,
                })
                .collect())
        }
        fn name(&self) -> &str {
            "slow"
        }
        fn pool(&self) -> usize {
            10
        }
    }

    struct Boom;
    impl Reranker for Boom {
        fn rerank(&self, _q: &str, _c: &[String], _k: usize) -> Result<Vec<Ranked>> {
            Err(RerankError::Backend("boom".into()))
        }
        fn name(&self) -> &str {
            "boom"
        }
    }

    #[test]
    fn timeout_falls_back_to_retriever_order() {
        let r = FallbackReranker::new(Box::new(Slow), 80);
        let cands: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let started = Instant::now();
        let out = r.rerank("q", &cands, 3).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(220),
            "timeout should not wait for the slow model"
        );
        assert_eq!(out[0].index, 0);
        assert_eq!(out[1].index, 1);
        assert_eq!(r.pool(), 10);
        assert_eq!(r.name(), "slow");
    }

    #[test]
    fn backend_error_falls_back_to_retriever_order() {
        let r = FallbackReranker::new(Box::new(Boom), 1_000);
        let cands: Vec<String> = ["a", "b"].iter().map(|s| s.to_string()).collect();
        let out = r.rerank("q", &cands, 2).unwrap();
        assert_eq!(out[0].index, 0);
        assert_eq!(out[1].index, 1);
    }

    #[test]
    fn a_fast_reranker_is_kept() {
        struct Fast;
        impl Reranker for Fast {
            fn rerank(&self, _q: &str, candidates: &[String], top_k: usize) -> Result<Vec<Ranked>> {
                let n = candidates.len();
                Ok((0..n.min(top_k))
                    .map(|i| Ranked {
                        index: n - 1 - i,
                        score: 1.0,
                    })
                    .collect())
            }
            fn name(&self) -> &str {
                "fast"
            }
        }
        let r = FallbackReranker::new(Box::new(Fast), 1_000);
        let cands: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let out = r.rerank("q", &cands, 2).unwrap();
        assert_eq!(out[0].index, 2);
        assert_eq!(out.len(), 2);
    }
}
