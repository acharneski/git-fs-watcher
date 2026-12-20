#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT_DIR"

for arg in "$@"; do
  case "$arg" in
    --no-recurse) ;; # leaf repo; accepted for uniform invocation
    -h|--help)
      echo "Usage: ./validate.sh [--no-recurse]"
      exit 0
      ;;
    *)
      echo "Unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace

if command -v cargo-llvm-cov >/dev/null 2>&1; then
  cargo llvm-cov --workspace
else
  cargo test --workspace
fi
