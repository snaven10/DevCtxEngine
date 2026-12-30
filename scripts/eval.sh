#!/usr/bin/env bash
# Public evaluation suite: retrieval quality + session payload.
# Builds `devctx` and `eval` if needed, then writes eval-out/report.{md,json}.
#
#   ./scripts/eval.sh
#   ./scripts/eval.sh --skip-session
#   ./scripts/eval.sh --dataset cosqa-test --fetch
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

DEVCTX="${DEVCTX:-$ROOT/target/release/devctx}"
EVAL="${EVAL:-$ROOT/target/release/eval}"

if [[ ! -x "$DEVCTX" ]]; then
  echo "building devctx (release)…" >&2
  cargo build --release -p devctx-cli --locked
fi
if [[ ! -x "$EVAL" ]]; then
  echo "building eval (release)…" >&2
  cargo build --release -p devctx-eval --locked
fi

exec "$EVAL" --devctx "$DEVCTX" "$@"
