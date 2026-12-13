#!/usr/bin/env bash
set -euo pipefail

# Run targeted mutation testing using `cargo-mutants` with `.cargo/mutants.toml`.
# Usage:
#   bash scripts/mutants.sh                         # run against git diff origin/main...HEAD
#   bash scripts/mutants.sh -f crates/core/src/usecase/workspace_guard.rs
#   bash scripts/mutants.sh --in-diff /tmp/pr.diff -- --package usagi-daemon

if ! command -v cargo-mutants >/dev/null 2>&1; then
  cat >&2 <<'EOF'
cargo-mutants is not installed.
Install it with:
  cargo install --locked cargo-mutants
EOF
  exit 2
fi

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

if [[ $# -eq 0 ]]; then
  diff_file=$(mktemp)
  trap 'rm -f "$diff_file"' EXIT
  git diff origin/main...HEAD > "$diff_file"
  cargo mutants --in-diff "$diff_file" --no-shuffle
else
  exec cargo mutants --no-shuffle "$@"
fi
