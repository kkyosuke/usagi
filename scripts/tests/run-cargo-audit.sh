#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
runner="$script_dir/../ci/run-cargo-audit.sh"
fixture=$(mktemp -d "${TMPDIR:-/tmp}/usagi-run-cargo-audit.XXXXXX")
trap 'rm -rf "$fixture"' EXIT

lockfile="$fixture/Cargo.lock"
: > "$lockfile"

fake_audit="$fixture/fake-cargo-audit"
args_log="$fixture/args.log"
cat > "$fake_audit" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$@" > "$ARGS_LOG"
exit "${FAKE_EXIT:-0}"
SH
chmod +x "$fake_audit"

# Empty ignore list passes only audit and --file.
ARGS_LOG="$args_log" CARGO_AUDIT_BIN="$fake_audit" SECURITY_AUDIT_IGNORE="" \
  bash "$runner" "$lockfile"
expected=$(printf '%s\n' audit "--file=$lockfile")
test "$(cat "$args_log")" = "$expected"

# Single and multiple advisories expand to repeated --ignore flags.
ARGS_LOG="$args_log" CARGO_AUDIT_BIN="$fake_audit" \
  SECURITY_AUDIT_IGNORE="RUSTSEC-2029-0001,RUSTSEC-2029-0002" \
  bash "$runner" "$lockfile"
expected=$(printf '%s\n' audit "--file=$lockfile" --ignore RUSTSEC-2029-0001 --ignore RUSTSEC-2029-0002)
test "$(cat "$args_log")" = "$expected"

# Non-zero exit from cargo-audit (vulnerability found) is propagated.
if ARGS_LOG="$args_log" CARGO_AUDIT_BIN="$fake_audit" FAKE_EXIT=1 SECURITY_AUDIT_IGNORE="" \
  bash "$runner" "$lockfile" >/dev/null 2>&1; then
  echo "expected non-zero cargo-audit exit to fail" >&2
  exit 1
fi

# Malformed ignore entries and flag injection are rejected before invoking cargo-audit.
for bad in \
  "RUSTSEC-2029-0001," \
  ",RUSTSEC-2029-0001" \
  "RUSTSEC-2029-0001,,RUSTSEC-2029-0002" \
  "CVE-2029-0001" \
  "--deny=warnings" \
  "RUSTSEC-2029-0001 --no-fetch"; do
  rm -f "$args_log"
  if ARGS_LOG="$args_log" CARGO_AUDIT_BIN="$fake_audit" SECURITY_AUDIT_IGNORE="$bad" \
    bash "$runner" "$lockfile" >/dev/null 2>&1; then
    echo "invalid SECURITY_AUDIT_IGNORE was accepted: $bad" >&2
    exit 1
  fi
  if [[ -e "$args_log" ]]; then
    echo "cargo-audit was invoked for invalid SECURITY_AUDIT_IGNORE: $bad" >&2
    exit 1
  fi
done

# Missing lockfile fails before invoking cargo-audit.
rm -f "$args_log"
if ARGS_LOG="$args_log" CARGO_AUDIT_BIN="$fake_audit" SECURITY_AUDIT_IGNORE="" \
  bash "$runner" "$fixture/missing.lock" >/dev/null 2>&1; then
  echo "missing lockfile was accepted" >&2
  exit 1
fi
test ! -e "$args_log"

# Missing binary exits 127.
set +e
CARGO_AUDIT_BIN="$fixture/no-such-binary" SECURITY_AUDIT_IGNORE="" \
  bash "$runner" "$lockfile" >/dev/null 2>&1
status=$?
set -e
test "$status" -eq 127

echo "cargo-audit runner fixtures passed"
