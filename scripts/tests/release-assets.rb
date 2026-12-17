#!/usr/bin/env ruby
# frozen_string_literal: true

require "fileutils"
require_relative "../ci/release-assets"

TAG = "v1.2.3"
COMMIT = "a" * 40
REPO = "KKyosuke/usagi"

def rejected(message)
  yield
  abort "unexpected success: #{message}"
rescue RuntimeError => e
  raise unless e.message.include?(message)
end

# Fail closed on unrecognized gh commands. No fixture contacts GitHub.
class Fixture < ReleaseAssets
  attr_accessor :release, :ref, :interrupt, :corrupt
  attr_reader :writes

  def initialize
    super(REPO, TAG, COMMIT)
    @writes = []
  end

  def run(*args, **opts)
    return super unless args.first == "gh"

    _, command, path, *params = args
    case [command, path]
    when ["api", "repos/#{REPO}/releases?per_page=100"]
      raise "missing draft lookup" unless params.include?("--paginate") && params.last.include?(TAG)

      release ? "123\n" : ""
    when ["api", "repos/#{REPO}/git/matching-refs/tags/#{TAG}"]
      JSON.generate(ref ? [ref] : [])
    when ["api", "repos/#{REPO}/git/refs"]
      raise "incorrect tag" unless params.include?("ref=refs/tags/#{TAG}") && params.include?("sha=#{COMMIT}")

      writes << :create_tag
      @ref = { "ref" => "refs/tags/#{TAG}", "object" => { "type" => "commit", "sha" => COMMIT } }
      JSON.generate(ref)
    when ["api", "repos/#{REPO}/releases"]
      raise "incorrect metadata" unless params.include?("draft=true") && params.include?("tag_name=#{TAG}") &&
                                        params.include?("target_commitish=#{COMMIT}") &&
                                        params.include?("generate_release_notes=true") && params.none? { |p| p.start_with?("body=") }

      writes << :create_draft
      @release = { "id" => 123, "tag_name" => TAG, "target_commitish" => COMMIT, "draft" => true,
                   "name" => params.find { |p| p.start_with?("name=") }.delete_prefix("name="), "assets" => [] }
      JSON.generate(release)
    when ["api", "repos/#{REPO}/releases/123"]
      unless params.empty?
        raise "incorrect publication" unless params.include?("PATCH") && params.include?("draft=false") &&
                                             release["draft"] && release["assets"].length == 9

        writes << :publish
        release["draft"] = false
      end
      JSON.generate(release)
    when ["release", "upload"]
      raise "unsafe upload" unless params.shift(3) == [TAG, "--repo", REPO] && release["draft"]

      params.each do |file|
        name = File.basename(file)
        writes << name
        digest = corrupt ? ("0" * 64) : Digest::SHA256.file(file).hexdigest
        release["assets"] << { "name" => name, "digest" => "sha256:#{digest}", "state" => "uploaded" }
        raise "interrupted transfer" if interrupt
      end
      ""
    else
      raise "unexpected GitHub command"
    end
  end
end

ENV["GITHUB_REF"] = "refs/heads/main"
Dir.mktmpdir do |dir|
  root = File.join(dir, "artifacts")
  binary = File.join(dir, "usagi")
  File.write(binary, <<~SH)
    #!/bin/sh
    test "$1" = --version && test "$USAGI_HOME" = "$HOME/.usagi" && test -z "$GH_TOKEN" || exit 1
    echo "usagi 1.2.3"
  SH
  fixture = Fixture.new
  files = fixture.paths(root)
  files.each do |name, archive|
    next unless name.end_with?(".tar.gz")

    FileUtils.mkdir_p(File.dirname(archive))
    fixture.run("tar", "-czf", archive, "-C", dir, "usagi")
    File.write("#{archive}.sha256", "#{Digest::SHA256.file(archive).hexdigest}  #{name}\n")
    File.write("#{archive}.version", "#{TAG}\n")
  end

  version = files.values.last
  File.unlink(version)
  rejected("unexpected files") { fixture.publish(root) }
  File.write(version, "v1.2.4\n")
  rejected("incorrect version") { fixture.publish(root) }
  File.write(version, "#{TAG}\n")
  archive = files.values.first
  checksum = File.read("#{archive}.sha256")
  File.write("#{archive}.sha256", "incorrect")
  rejected("incorrect checksum") { fixture.publish(root) }
  File.write("#{archive}.sha256", checksum)
  original = File.binread(archive)
  fixture.run("tar", "-czf", archive, "-C", dir, "usagi", "usagi")
  File.write("#{archive}.sha256", "#{Digest::SHA256.file(archive).hexdigest}  #{File.basename(archive)}\n")
  rejected("invalid archive") { fixture.publish(root) }
  File.binwrite(archive, original)
  File.write("#{archive}.sha256", checksum)
  abort "published invalid assets" unless fixture.writes.empty?

  fixture.interrupt = true
  rejected("interrupted transfer") { fixture.publish(root) }
  abort "premature publication" unless fixture.release["draft"] && fixture.writes.size == 3
  fixture.interrupt = false
  fixture.release["target_commitish"] = "main"
  rejected("not the expected managed draft") { fixture.publish(root) }
  fixture.release["target_commitish"] = COMMIT
  expected = fixture.publish(root)
  abort "unexpected publication order" unless fixture.writes == [:create_tag, :create_draft, *files.keys, :publish]
  fixture.writes.clear
  abort "replaced published assets" unless fixture.publish(root) == expected && fixture.writes.empty?
  fixture.ref["object"]["sha"] = "b" * 40
  rejected("tag commit mismatch") { fixture.publish(root) }
  abort "changed mismatched tag" unless fixture.writes.empty?

  broken = Fixture.new
  broken.corrupt = true
  rejected("incomplete or corrupt release") { broken.publish(root) }
  rejected("conflicting draft assets") { broken.publish(root) }
  abort "published corrupt assets" unless broken.release["draft"]

  # Run the real installer with only the public download endpoint stubbed.
  curl = File.join(dir, "curl")
  File.write(curl, <<~'BASH')
    #!/usr/bin/env bash
    set -euo pipefail
    while [[ "$1" != https:* ]]; do shift; done
    [[ "$1" == https://github.com/KKyosuke/usagi/releases/download/v1.2.3/* && "$2" == -o ]]
    name="$(basename "$1")"
    cp "$(dirname "$0")/artifacts/release-${name%%.tar.gz*}/$name" "$3"
  BASH
  File.chmod(0o755, curl)
  ENV["PATH"] = "#{dir}:#{ENV.fetch('PATH')}"
  ENV["GH_TOKEN"] = "fixture-secret"
  rejected("public assets differ") { fixture.verify({}) }
  fixture.verify(expected)
end
