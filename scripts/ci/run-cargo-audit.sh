#!/usr/bin/env bash
set -euo pipefail

# Run cargo-audit directly against Cargo.lock using validated RustSec
# exceptions from SECURITY_AUDIT_IGNORE (comma-separated RUSTSEC-YYYY-NNNN).
# Invoking cargo-audit directly avoids rustup downloading the pinned nightly
# toolchain in lightweight policy jobs and avoids GitHub API write permissions.

if [[ $# -gt 1 ]]; then
  echo "usage: $0 [LOCKFILE]" >&2
  exit 2
fi

if [[ $# -eq 1 ]]; then
  lockfile=$1
else
  lockfile=Cargo.lock
fi
if [[ ! -f "$lockfile" ]]; then
  echo "run-cargo-audit: lockfile not found: $lockfile" >&2
  exit 1
fi

audit_bin=${CARGO_AUDIT_BIN:-cargo-audit}
if ! command -v "$audit_bin" >/dev/null 2>&1; then
  echo "run-cargo-audit: '$audit_bin' is required" >&2
  exit 127
fi

args=(audit "--file=$lockfile")
ignore_list=${SECURITY_AUDIT_IGNORE:-}
if [[ -n "$ignore_list" ]]; then
  # read stops at newlines and strips a single trailing empty field after a
  # trailing delimiter.
  if [[ "$ignore_list" == *$'\n'* ]]; then
    echo "run-cargo-audit: newline in SECURITY_AUDIT_IGNORE" >&2
    exit 1
  fi
  if [[ "$ignore_list" == *, ]]; then
    echo "run-cargo-audit: trailing comma in SECURITY_AUDIT_IGNORE" >&2
    exit 1
  fi
  IFS=',' read -r -a advisories <<< "$ignore_list"
  for advisory in "${advisories[@]}"; do
    if [[ ! "$advisory" =~ ^RUSTSEC-[0-9]{4}-[0-9]{4}$ ]]; then
      echo "run-cargo-audit: invalid advisory id: '$advisory'" >&2
      exit 1
    fi
    args+=(--ignore "$advisory")
  done
fi

exec "$audit_bin" "${args[@]}"
