#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
export LANG=C

root=$(cd "$(dirname "$0")/../.." && pwd)
lint="$root/scripts/coverage-off-lint.rb"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

run_case() {
  local name=$1 expected=$2 pattern=$3
  local case_root="$tmp/$name"
  shift 3
  mkdir -p "$case_root/src"
  "$@" "$case_root"
  set +e
  output=$(ruby "$lint" --root "$case_root" --manifest allowlist.json --budget none --today 2026-07-21 2>&1)
  status=$?
  set -e
  if [[ $status -ne $expected ]]; then
    echo "FAIL: $name returned $status, expected $expected" >&2
    echo "$output" >&2
    exit 1
  fi
  if grep -Fq 'coverage-off-lint.rb:' <<<"$output"; then
    echo "FAIL: $name emitted a Ruby stack trace" >&2
    echo "$output" >&2
    exit 1
  fi
  if [[ -n $pattern ]] && ! grep -Fq "$pattern" <<<"$output"; then
    echo "FAIL: $name did not contain: $pattern" >&2
    echo "$output" >&2
    exit 1
  fi
}

run_budget_case() {
  local name=$1 expected=$2 pattern=$3
  local case_root="$tmp/$name"
  shift 3
  mkdir -p "$case_root/src"
  "$@" "$case_root"
  set +e
  output=$(ruby "$lint" --root "$case_root" --manifest allowlist.json --budget budget.json --today 2026-07-21 2>&1)
  status=$?
  set -e
  if [[ $status -ne $expected ]]; then
    echo "FAIL: $name returned $status, expected $expected" >&2
    echo "$output" >&2
    exit 1
  fi
  if [[ -n $pattern ]] && ! grep -Fq "$pattern" <<<"$output"; then
    echo "FAIL: $name did not contain: $pattern" >&2
    echo "$output" >&2
    exit 1
  fi
}

allowed_io() {
  local dir=$1
  printf '%s\n' '#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=pty_integration' 'fn read_pty() {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

allowed_test_instance() {
  local dir=$1
  printf '%s\n' '#![cfg_attr(test, coverage(off))]' '// coverage: reason=generic_monomorphization owner=root-cli expires=2027-01-31 tests=shipping_e2e' 'fn route() {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

forbidden_reducer() {
  local dir=$1
  printf '%s\n' '#[coverage(off)] // coverage: reason=reducer owner=core expires=2027-01-31 tests=reducer_test' 'fn reduce() {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

missing_reason() {
  local dir=$1
  printf '%s\n' '#[coverage(off)] // coverage: owner=root expires=2027-01-31 tests=composition_test' 'fn compose() {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

stale_symbol() {
  local dir=$1
  printf '%s\n' 'fn renamed() {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[{"path":"src/lib.rs","symbol":"fn:old","reason":"migration_debt","owner":"core","expires":"2027-01-31","tracking":"#485"}]}' > "$dir/allowlist.json"
}

added_symbol() {
  local dir=$1
  printf '%s\n' '#[coverage(off)]' 'fn existing() {}' '#[coverage(off)]' 'fn added() {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[{"path":"src/lib.rs","symbol":"fn:existing","reason":"migration_debt","owner":"core","expires":"2027-01-31","tracking":"#485"}]}' > "$dir/allowlist.json"
}

deleted_symbol() {
  local dir=$1
  printf '%s\n' '#[coverage(off)]' 'fn remaining() {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[{"path":"src/lib.rs","symbol":"fn:remaining","reason":"migration_debt","owner":"core","expires":"2027-01-31","tracking":"#485"},{"path":"src/lib.rs","symbol":"fn:deleted","reason":"migration_debt","owner":"core","expires":"2027-01-31","tracking":"#485"}]}' > "$dir/allowlist.json"
}

expired() {
  local dir=$1
  printf '%s\n' '#[coverage(off)] // coverage: reason=composition owner=root expires=2026-07-20 tests=cli_integration' 'fn main() {}' > "$dir/src/main.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

utf8_source() {
  local dir=$1
  printf '%s\n' '// 日本語のコメント' '#[coverage(off)]' 'fn read_pty() {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[{"path":"src/lib.rs","symbol":"fn:read_pty","reason":"real_io","owner":"デーモン","expires":"2027-01-31","tests":"pty_integration"}]}' > "$dir/allowlist.json"
}

invalid_utf8_source() {
  local dir=$1
  printf '\xff invalid source\n' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

invalid_utf8_manifest() {
  local dir=$1
  printf '%s\n' 'fn main() {}' > "$dir/src/lib.rs"
  printf '{"version":1,"entries":[],' > "$dir/allowlist.json"
  printf '\xff}\n' >> "$dir/allowlist.json"
}

exact_budget() {
  local dir=$1
  allowed_io "$dir"
  printf '%s\n' '{"version":1,"total":1,"owners":{"daemon":1},"paths":{"src/lib.rs":1}}' > "$dir/budget.json"
}

increased_budget() {
  local dir=$1
  allowed_io "$dir"
  printf '%s\n' '{"version":1,"total":0,"owners":{},"paths":{}}' > "$dir/budget.json"
}

ignored_artifacts() {
  local dir=$1
  allowed_io "$dir"
  mkdir -p "$dir/artifacts/dependencies/src" "$dir/target/debug"
  printf '%s\n' '#[coverage(off)]' 'fn generated() {}' > "$dir/artifacts/dependencies/src/lib.rs"
  cp "$dir/artifacts/dependencies/src/lib.rs" "$dir/target/debug/generated.rs"
}

untracked_workspace_source() {
  local dir=$1
  allowed_io "$dir"
  mkdir -p "$dir/crates/new/src"
  printf '%s\n' '#[coverage(off)]' 'fn uncovered() {}' > "$dir/crates/new/src/new.rs"
}

untracked_root_example() {
  local dir=$1
  allowed_io "$dir"
  mkdir -p "$dir/examples"
  printf '%s\n' '#[coverage(off)]' 'fn uncovered() {}' > "$dir/examples/new.rs"
}

non_generic_monomorphization() {
  local dir=$1
  printf '%s\n' '#[coverage(off)] // coverage: reason=generic_monomorphization owner=core expires=2027-01-31 tests=unit' 'fn plain(x: u32) {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

lifetime_only_monomorphization() {
  local dir=$1
  printf '%s\n' "#[coverage(off)] // coverage: reason=generic_monomorphization owner=core expires=2027-01-31 tests=unit" "fn borrow<'a>(s: &'a str) {}" > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

generic_fn_monomorphization() {
  local dir=$1
  printf '%s\n' '#[coverage(off)] // coverage: reason=generic_monomorphization owner=core expires=2027-01-31 tests=unit' 'fn helper<T>(x: T) {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

impl_trait_monomorphization() {
  local dir=$1
  printf '%s\n' '#[coverage(off)] // coverage: reason=generic_monomorphization owner=core expires=2027-01-31 tests=unit' 'fn helper(f: impl FnOnce()) {}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

generic_impl_method_monomorphization() {
  local dir=$1
  printf '%s\n' 'struct Wrap<T>(T);' 'impl<T> Wrap<T> {' '    #[coverage(off)] // coverage: reason=generic_monomorphization owner=core expires=2027-01-31 tests=unit' '    fn inner(&self) {}' '}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

concrete_impl_trait_monomorphization() {
  local dir=$1
  printf '%s\n' 'struct Foo(u32);' 'impl From<u32> for Foo {' '    #[coverage(off)] // coverage: reason=generic_monomorphization owner=core expires=2027-01-31 tests=unit' '    fn from(v: u32) -> Self { Self(v) }' '}' > "$dir/src/lib.rs"
  printf '%s\n' '{"version":1,"entries":[]}' > "$dir/allowlist.json"
}

run_case ignored-artifacts 0 'ok (1 exclusions)' ignored_artifacts
run_case untracked-workspace-source 1 'unregistered coverage(off) for fn:uncovered' untracked_workspace_source
run_case untracked-root-example 1 'unregistered coverage(off) for fn:uncovered' untracked_root_example
run_case allowed-io 0 'ok (1 exclusions)' allowed_io
run_case allowed-test-instance 0 'ok (1 exclusions)' allowed_test_instance
run_case non-generic-monomorphization 1 'generic_monomorphization requires a generic item or method in a generic impl' non_generic_monomorphization
run_case lifetime-only-monomorphization 1 'generic_monomorphization requires a generic item or method in a generic impl' lifetime_only_monomorphization
run_case concrete-impl-trait-monomorphization 1 'generic_monomorphization requires a generic item or method in a generic impl' concrete_impl_trait_monomorphization
run_case generic-fn-monomorphization 0 'ok (1 exclusions)' generic_fn_monomorphization
run_case impl-trait-monomorphization 0 'ok (1 exclusions)' impl_trait_monomorphization
run_case generic-impl-method-monomorphization 0 'ok (1 exclusions)' generic_impl_method_monomorphization
run_case forbidden-reducer 1 'forbidden reason "reducer"' forbidden_reducer
run_case missing-reason 1 'missing reason' missing_reason
run_case stale-symbol 1 'stale symbol src/lib.rs:fn:old:1' stale_symbol
run_case added-symbol 1 'unregistered coverage(off) for fn:added' added_symbol
run_case deleted-symbol 1 'stale symbol src/lib.rs:fn:deleted:1' deleted_symbol
run_case expired 1 'expired on 2026-07-20' expired
run_case utf8-source 0 'ok (1 exclusions)' utf8_source
run_case invalid-utf8-source 1 'src/lib.rs:1: invalid UTF-8' invalid_utf8_source
run_case invalid-utf8-manifest 1 'allowlist.json:1: invalid UTF-8' invalid_utf8_manifest
run_budget_case exact-budget 0 'ok (1 exclusions)' exact_budget
run_budget_case increased-budget 1 'coverage budget: total expected 0, scanned 1' increased_budget

summary_root="$tmp/summary"
mkdir -p "$summary_root/src"
exact_budget "$summary_root"
summary=$(ruby "$lint" --root "$summary_root" --manifest allowlist.json --budget budget.json --today 2026-07-21 --summary-markdown)
grep -Fq 'Coverage measurement excludes **1** reviewed annotations.' <<<"$summary"
grep -Fq '| `daemon` | 1 |' <<<"$summary"
grep -Fq -- '- `src/lib.rs`: 1' <<<"$summary"

coverage_bin="$tmp/coverage-bin"
mkdir -p "$coverage_bin"
printf '%s\n' '#!/usr/bin/env bash' 'exit 0' > "$coverage_bin/cargo-llvm-cov"
chmod +x "$coverage_bin/cargo-llvm-cov"

coverage_command() (
  PATH="$coverage_bin:$PATH"
  # shellcheck source=../../scripts/coverage.sh
  . "$root/scripts/coverage.sh"
  coverage_off_lint() { :; }
  cargo() { printf '%s\n' "$*"; }
  coverage_enforce "$@"
)

default_coverage=$(coverage_command)
if [[ $default_coverage == *"--no-clean"* ]]; then
  echo "FAIL: default coverage gate reused stale profiles" >&2
  exit 1
fi
reused_coverage=$(coverage_command --no-clean)
if [[ $reused_coverage != *"--workspace --no-clean"* ]]; then
  echo "FAIL: explicit coverage reuse was not forwarded" >&2
  exit 1
fi
set +e
unknown_output=$(coverage_command --unknown 2>&1)
unknown_status=$?
set -e
if [[ $unknown_status -ne 2 || $unknown_output != *"usage: coverage_enforce [--no-clean]"* ]]; then
  echo "FAIL: unknown coverage option was not rejected" >&2
  exit 1
fi

echo "coverage-off-lint: fixtures ok"
