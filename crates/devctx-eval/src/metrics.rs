//! Standard IR metrics over a ranked list of document ids.
//!
//! Relevance is binary and document-level: a query has one gold snippet, and
//! several chunks of the same file count as one hit at the first rank that
//! file appears.

/// Rank (1-based) of the first gold document, if it is in `ranked`.
pub fn gold_rank(ranked: &[String], gold: &str) -> Option<usize> {
    ranked.iter().position(|id| id == gold).map(|i| i + 1)
}

/// 1 if the gold document is in the top `k`, else 0.
pub fn recall_at(ranked: &[String], gold: &str, k: usize) -> f64 {
    match gold_rank(ranked, gold) {
        Some(r) if r <= k => 1.0,
        _ => 0.0,
    }
}

/// Reciprocal rank: `1/rank`, or 0 if the gold is missing.
pub fn mrr(ranked: &[String], gold: &str) -> f64 {
    match gold_rank(ranked, gold) {
        Some(r) => 1.0 / r as f64,
        None => 0.0,
    }
}

/// nDCG@k with binary relevance and a single relevant document.
///
/// IDCG is 1 (the gold at rank 1), so nDCG@k = DCG@k = `1/log2(rank+1)` when
/// `rank <= k`, else 0.
pub fn ndcg_at(ranked: &[String], gold: &str, k: usize) -> f64 {
    match gold_rank(ranked, gold) {
        Some(r) if r <= k => 1.0 / ((r as f64) + 1.0).log2(),
        _ => 0.0,
    }
}

/// Mean of a slice; 0 when empty.
pub fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

/// Characters / 4, rounded up — the same estimate the rest of the codebase uses.
pub fn tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// Estimated input-token cost in USD at `usd_per_million` dollars per million tokens.
pub fn cost_usd(tokens: usize, usd_per_million: f64) -> f64 {
    (tokens as f64) * usd_per_million / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn recall_mrr_ndcg_on_a_known_ranking() {
        let ranked = ids(&["a", "b", "gold", "c"]);
        assert_eq!(gold_rank(&ranked, "gold"), Some(3));
        assert_eq!(recall_at(&ranked, "gold", 1), 0.0);
        assert_eq!(recall_at(&ranked, "gold", 5), 1.0);
        assert!((mrr(&ranked, "gold") - 1.0 / 3.0).abs() < 1e-12);
        let ndcg = ndcg_at(&ranked, "gold", 10);
        assert!((ndcg - 1.0 / 4.0_f64.log2()).abs() < 1e-12);
        assert_eq!(ndcg_at(&ranked, "missing", 10), 0.0);
        assert_eq!(mrr(&ranked, "missing"), 0.0);
    }

    #[test]
    fn first_rank_is_perfect() {
        let ranked = ids(&["gold", "a"]);
        assert_eq!(recall_at(&ranked, "gold", 1), 1.0);
        assert_eq!(mrr(&ranked, "gold"), 1.0);
        assert_eq!(ndcg_at(&ranked, "gold", 10), 1.0);
    }

    #[test]
    fn tokens_match_the_codebase_heuristic() {
        assert_eq!(tokens(""), 0);
        assert_eq!(tokens("abcd"), 1);
        assert_eq!(tokens("abcde"), 2);
    }
}
