# Evaluation data

## CoSQA sample (`cosqa-sample.json`)

A deterministic subset of the **CoSQA** retrieval test split, used as the
default retrieval corpus so the suite can run without downloading the full
dataset.

| | |
|---|---|
| Source | [CoSQA](https://github.com/Jun-jie-Huang/CoCLR) retrieval test (`cosqa-retrieval-test-500.json`) and codebase (`code_idx_map.txt`) |
| Paper | Huang et al., *CoSQA: 20,000+ Web Queries for Code Search and Question Answering*, ACL 2021 |
| Queries | The first 80 published test queries, in file order |
| Corpus | The gold snippet of each of those queries, plus 240 distractors drawn from the 6 267-function CoSQA codebase with a fixed SHA-256 shuffle (`cosqa-sample-v1`) |
| License | CoSQA annotations: Computational Use of Data Agreement (CUDA). Code snippets originate from public GitHub repositories collected by CodeSearchNet |

The sample is committed so a clone can run retrieval offline after the
embedding model is on disk. `--dataset cosqa-test --fetch` downloads the full
500-query test split and the 6 267-function codebase into `.devctx-eval/`.

## Session tasks (`session-tasks.json`)

Twelve questions about this repository. Gold files were written before any
measurement, following the same rule as `scripts/graph-eval`.
