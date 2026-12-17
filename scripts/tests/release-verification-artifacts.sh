#!/usr/bin/env bash

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
WORKFLOW="$ROOT/.github/workflows/release.yml"

grep -F 'printf '\''%s  %s\n'\'' "$SHA256" "$ASSET_FILENAME" > "$ASSET_FILENAME.sha256"' "$WORKFLOW" >/dev/null
grep -F 'printf '\''%s\n'\'' "$RELEASE_TAG" > "$ASSET_FILENAME.version"' "$WORKFLOW" >/dev/null
if grep -F 'cp scripts/install.sh dist/' "$WORKFLOW" >/dev/null; then
    echo "release archive must contain only the expected binary" >&2
    exit 1
fi

ruby -ryaml -e '
  release = YAML.load_file(ARGV[0])
  auto = YAML.load_file(ARGV[1])
  jobs = release.fetch("jobs")
  abort "unexpected release dependency" unless jobs.keys == %w[build publish verify]
  build, publish, verify = jobs.values
  abort "release must not wait for notes" if build.key?("needs")
  abort "publication must wait for the entire matrix" unless publish["needs"] == "build" && verify["needs"] == "publish"
  abort "missing concurrency protection" unless release.dig("concurrency", "cancel-in-progress") == false
  abort "write permission outside publish" unless release["permissions"] == {"contents" => "read"} &&
    [build, verify].none? { |job| job.key?("permissions") } && publish["permissions"] == {"contents" => "write"}
  abort "unnecessary release secrets" if auto.dig("jobs", "release", "secrets")
  jobs.each_value do |job|
    checkout = job.fetch("steps").first.fetch("with")
    abort "must check out the exact commit" unless checkout["ref"] == "${{ github.sha }}" &&
      checkout["persist-credentials"] == false
  end
  verify_tag = build.fetch("steps").find { |step| step["name"] == "Verify release tag matches Cargo.toml version" }
  abort "release must verify tag matches Cargo.toml version" unless verify_tag && verify_tag.fetch("run", "").include?("PACKAGE_VERSION")
  abort "incorrect platforms" unless build.dig("strategy", "matrix", "include").map { |p| p["asset_name"] }.sort ==
    %w[usagi-linux-amd64 usagi-macos-amd64 usagi-macos-arm64]
  abort "all three files must be staged" unless build["steps"].last.dig("with", "path") == "${{ matrix.asset_name }}.tar.gz*"
  abort "unexpected artifact collection" unless publish["steps"].any? { |s| s.dig("with", "pattern") == "release-usagi-*" }
  abort "missing publication" unless publish["steps"].last["run"].include?("release-assets.rb publish")
  abort "missing verification" unless verify["steps"].last["run"].include?("release-assets.rb verify")
  [release, auto].each do |workflow|
    workflow.fetch("jobs").each_value do |job|
      abort "Models permission is unnecessary" if job.fetch("permissions", {}).key?("models")
    end
  end
' "$WORKFLOW" "$ROOT/.github/workflows/auto-release.yml"

ruby "$ROOT/scripts/tests/release-assets.rb"
echo "release verification artifact checks passed"
