# Public evaluation

> 🇪🇸 [Leer en español](es/14-evaluacion-publica.md)

A reproducible suite that measures two things competitors publish: **retrieval
quality** on a public code-search set, and **session payload** (tool calls,
tokens returned to the agent, estimated cost) on a pinned checkout of this
repository.

The suite is **not** part of `cargo test`. It needs the embedding model, an
index, and — for the full CoSQA split — a download. Default tests, clippy and
fmt stay independent of it.

---

## What it measures

### Retrieval quality

Queries from [CoSQA](https://github.com/Jun-jie-Huang/CoCLR) (ACL 2021): real
web questions such as *"python check if a variable is iterable"*, each with one
gold Python function. The corpus is materialized as a git repository of
`snippets/{id}.py` files, indexed with DevCtxEngine, and searched in three
modes:

| Mode | CLI equivalent |
|---|---|
| `keyword` | `devctx search --keyword` |
| `vector` | `devctx search` (default) |
| `hybrid` | `devctx search --hybrid` |

Reranking is off. Hits are scored at **document** level: several chunks of the
same snippet count as one hit, at the first rank that snippet appears.

| Metric | Meaning |
|---|---|
| Recall@k | Fraction of queries whose gold snippet is in the top *k* |
| MRR | Mean of `1/rank` (0 if the gold is missing) |
| nDCG@10 | Binary relevance, one gold document: `1/log2(rank+1)` when `rank ≤ 10` |

The default set is a **committed sample**: the first 80 published test queries,
their gold snippets, and 240 distractors from the 6 267-function CoSQA
codebase (fixed shuffle, seed name `cosqa-sample-v1`). See
[`crates/devctx-eval/data/DATA.md`](../crates/devctx-eval/data/DATA.md).

`--dataset cosqa-test --fetch` downloads the full 500-query test split and the
full codebase.

### Session payload

Twelve questions about this repository (`session-tasks.json`). Gold files were
written before measuring. Three scripted policies, not a live LLM:

| Policy | What the agent does |
|---|---|
| `grep-read` | `rg` for each keyword, then read up to three matching files |
| `devctx-json` | One hybrid `search` (limit 5) as JSON, then read the top hit |
| `devctx-compact` | The same search rendered as compact markdown, then read the top hit |

For each policy the report sums **tool calls**, **tokens** (characters / 4, the
same heuristic as the rest of the codebase) and **estimated cost** at a
documented rate (default **$3.00 per million input tokens**). Success is
whether the gold file appeared in the search hits or the grep listing.

This is payload, not end-to-end model spend: a real agent may take more turns.
The ratios between policies are what transfer.

---

## Run it

```bash
cargo build --release -p devctx-cli -p devctx-eval
./target/release/eval --devctx ./target/release/devctx
```

Or:

```bash
./scripts/eval.sh
```

Reports land in `eval-out/report.md` and `eval-out/report.json`. The sandbox
and any downloaded files live in `.devctx-eval/` (git-ignored).

Useful flags:

```bash
# retrieval only (faster)
./target/release/eval --devctx ./target/release/devctx --skip-session

# reuse a sandbox that is already indexed
./target/release/eval --devctx ./target/release/devctx --reuse

# full CoSQA test split
./target/release/eval --devctx ./target/release/devctx --dataset cosqa-test --fetch --skip-session

# another embedding model (re-indexes the sandbox)
./target/release/eval --devctx ./target/release/devctx --model bge-small
```

The first run downloads `minilm-l6` (~90 MB) into `DEVCTX_MODEL_CACHE` (under
cargo, `.devctx-test-models`). Later runs reuse it.

Equivalent cargo invocation:

```bash
cargo run --release -p devctx-eval --bin eval -- --devctx target/release/devctx
```

`devctx` itself is a separate binary: build it first. The eval crate shells out
to it and does not link DuckDB.

---

## First results

Measured on 2026-12-30, Linux x86_64, CPU, `minilm-l6`, committed CoSQA sample
(80 queries, 318 snippets) and the session tasks on this repository
(`devctx 0.11.0`). Reproduce with `./scripts/eval.sh`.

### Retrieval (CoSQA sample)

| Mode | Recall@1 | Recall@5 | Recall@10 | MRR | nDCG@10 |
|---|---:|---:|---:|---:|---:|
| keyword | 0.625 | 0.838 | 0.900 | 0.725 | 0.768 |
| vector | 0.875 | 0.975 | 0.975 | 0.923 | 0.936 |
| hybrid | 0.738 | 0.950 | 0.988 | 0.830 | 0.868 |

On this sample, vector search leads MRR and Recall@1; hybrid leads Recall@10
(79/80). Keyword is the weakest of the three, as expected on web queries that
often do not share identifiers with the gold function.

### Session payload (12 tasks, this repository)

| Policy | Success | Tool calls | Search tokens | Total tokens | Mean tokens/task | Est. cost (USD) |
|---|---:|---:|---:|---:|---:|---:|
| grep-read | 12/12 | 67 | 298741 | 727145 | 60595 | 2.1814 |
| devctx-json | 10/12 | 24 | 18580 | 367606 | 30634 | 1.1028 |
| devctx-compact | 10/12 | 24 | 5070 | 354097 | 29508 | 1.0623 |

Search tokens are the payload of `search` (or `rg`) alone. Compact search is
about 3.7× smaller than JSON on these tasks (5 070 vs 18 580 tokens). Total
tokens include reading the top hit, which dominates both DevCtxEngine columns
and is why the compact saving shrinks once a file is opened. Grep-read finds
every gold file here because the keywords were chosen from those files; it
pays for that with more tool calls and a larger payload.

The two DevCtxEngine misses (`rrf-fusion`, `index-pipeline`) are queries whose
gold file was not in the top 5 hybrid hits. Gold files were written before
measuring and were not edited afterwards.

These figures are one machine and one sample. Re-run the command above to
reproduce them; `--dataset cosqa-test` is the larger public split. Hybrid
ranking can move by about one query between runs.

---

## Design notes

- The eval binary is `crates/devctx-eval`. It talks to `devctx serve` over
  HTTP so the embedding model stays loaded across queries.
- Each run uses an isolated `HOME` / `DEVCTX_HOME` under `.devctx-eval/`, so
  it does not touch a real project index or the central registry.
- Compact search rendering matches the MCP `format: "compact"` search payload
  (path, lines, symbol, score, short snippet).
- `--reuse` keeps an already indexed sandbox so a re-run does not pay for
  indexing again.
- Internal harnesses (`scripts/bench-retrieval.sh`, `scripts/graph-eval/`)
  stay as they are: they score this repository's own questions, not a public
  set.
