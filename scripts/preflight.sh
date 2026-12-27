#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

MODE="${1:-full}" # quick | full

if [[ "$MODE" == "quick" ]]; then
  echo "==> [quick] clippy (warnings only, no block)"
  cargo clippy --bins -- \
    -W clippy::string_slice \
    -W clippy::await_holding_lock
  exit 0
fi

echo "==> [1/4] cargo fmt --check"
cargo fmt --all -- --check

echo "==> [2/4] cargo clippy (strict)"
cargo clippy --all-targets -- \
  -D clippy::string_slice \
  -D clippy::await_holding_lock \
  -W clippy::indexing_slicing \
  -W clippy::todo \
  -W clippy::unimplemented \
  -W clippy::panic

echo "==> [3/4] tests"
if command -v cargo-nextest >/dev/null 2>&1; then
  cargo nextest run
else
  cargo test
fi

echo "==> [4/4] supply-chain & licenses"
if command -v cargo-deny >/dev/null 2>&1; then
  cargo deny check
elif command -v cargo-audit >/dev/null 2>&1; then
  cargo audit
fi

