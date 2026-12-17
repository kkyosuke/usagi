#!/usr/bin/env ruby
# frozen_string_literal: true

require "digest"
require "json"
require "open3"
require "tmpdir"

class ReleaseAssets
  PLATFORMS = %w[usagi-linux-amd64 usagi-macos-amd64 usagi-macos-arm64].freeze
  INSTALLER = File.expand_path("../install.sh", __dir__)

  def initialize(repo, tag, sha)
    # The installer downloads only from this repository.
    raise "unexpected repository" unless repo.casecmp?("KKyosuke/usagi")
    raise "invalid commit" unless sha.match?(/\A[0-9a-f]{40}\z/)
    raise "invalid tag" unless tag.start_with?("v") && system("#{__dir__}/release-version.sh", tag[1..])

    @repo = repo
    @tag = tag
    @sha = sha
    @draft_name = "usagi #{@tag} (pending #{@sha})"
  end

  def run(*args, **opts)
    out, status = Open3.capture2(*args, **opts)
    raise "command failed: #{File.basename(args.find { |arg| arg.is_a?(String) })}" unless status.success?

    out
  end

  def paths(root)
    PLATFORMS.flat_map do |platform|
      ["", ".sha256", ".version"].map do |suffix|
        name = "#{platform}.tar.gz#{suffix}"
        [name, File.join(root, "release-#{platform}", name)]
      end
    end.to_h
  end

  def validate(root)
    files = paths(root)
    raise "unexpected platforms" unless Dir.children(root).sort == PLATFORMS.map { |p| "release-#{p}" }

    PLATFORMS.each do |platform|
      name = "#{platform}.tar.gz"
      archive = files.fetch(name)
      dir = File.dirname(archive)
      raise "invalid artifact directory" unless File.lstat(dir).directory?
      expected = [name, "#{name}.sha256", "#{name}.version"]
      raise "unexpected files for #{platform}" unless Dir.children(dir).sort == expected
      expected.each { |file| raise "invalid file #{file}" unless File.lstat(files.fetch(file)).file? }
      raise "incorrect version for #{platform}" unless File.binread("#{archive}.version") == "#{@tag}\n"
      checksum = Digest::SHA256.file(archive).hexdigest
      raise "incorrect checksum for #{platform}" unless File.binread("#{archive}.sha256") == "#{checksum}  #{name}\n"
      # Inspect without unpacking or executing any build output in the privileged job.
      raise "invalid archive #{name}" unless run("tar", "-tzf", archive) == "usagi\n" &&
                                           run("tar", "-tvzf", archive).start_with?("-")
    end
    files.transform_values { |path| "sha256:#{Digest::SHA256.file(path).hexdigest}" }
  end

  def api(path, *args)
    JSON.parse(run("gh", "api", "repos/#{@repo}/#{path}", *args))
  end

  def existing_release
    # The release-by-tag endpoint omits drafts. Only pass validated SemVer into jq.
    ids = run("gh", "api", "repos/#{@repo}/releases?per_page=100", "--paginate",
              "--jq", %(.[] | select(.tag_name == "#{@tag}") | .id)).split
    return nil if ids.empty?
    raise "ambiguous release" unless ids.length == 1

    api("releases/#{Integer(ids.first)}")
  end

  def check_tag(create: false)
    ref = "refs/tags/#{@tag}"
    match = api("git/matching-refs/tags/#{@tag}").find { |item| item["ref"] == ref }
    match ||= api("git/refs", "-f", "ref=#{ref}", "-f", "sha=#{@sha}") if create
    raise "missing tag #{@tag}" unless match

    target = match.fetch("object")
    target = api("git/tags/#{target.fetch('sha')}").fetch("object") while target["type"] == "tag"
    raise "tag commit mismatch" unless target["type"] == "commit" && target["sha"] == @sha
  end

  def check_draft(release)
    return if release["draft"] == true && release["tag_name"] == @tag &&
              release["name"] == @draft_name && release["target_commitish"] == @sha

    raise "not the expected managed draft"
  end

  def digests(release)
    assets = release.fetch("assets")
    result = assets.to_h do |asset|
      raise "incomplete upload" unless asset["state"] == "uploaded" && asset["digest"]&.match?(/\Asha256:[0-9a-f]{64}\z/)

      [asset.fetch("name"), asset["digest"]]
    end
    raise "duplicate asset" unless result.size == assets.size

    result
  end

  def publish(root)
    expected = validate(root)
    release = existing_release
    if release && release["draft"] == false
      check_tag
      raise "unexpected release tag" unless release["tag_name"] == @tag
      puts "Already published #{@tag}. Leaving it unchanged."
      return digests(release)
    end

    check_draft(release) if release
    check_tag(create: release.nil? && ENV["GITHUB_REF"] == "refs/heads/main")
    release ||= api("releases", "-f", "tag_name=#{@tag}", "-f", "name=#{@draft_name}",
                    "-f", "target_commitish=#{@sha}", "-F", "draft=true", "-F", "generate_release_notes=true")
    check_draft(release)
    id = Integer(release.fetch("id"))
    # Retry only missing uploads. Never overwrite a published asset or a conflicting draft.
    uploaded = digests(release)
    raise "conflicting draft assets" unless uploaded <= expected

    missing = paths(root).except(*uploaded.keys).values
    run("gh", "release", "upload", @tag, "--repo", @repo, *missing) unless missing.empty?
    release = api("releases/#{id}")
    check_draft(release)
    raise "incomplete or corrupt release" unless digests(release) == expected

    check_tag
    published = api("releases/#{id}", "--method", "PATCH", "-F", "draft=false", "-f", "name=#{@tag}")
    raise "publication failed" unless published["draft"] == false && published["tag_name"] == @tag

    expected
  end

  def verify(expected)
    Dir.mktmpdir("usagi-release") do |root|
      paths(root).each do |name, path|
        dir = File.dirname(path)
        Dir.mkdir(dir) unless Dir.exist?(dir)
        run("curl", "--proto", "=https", "--proto-redir", "=https", "-fsSL", "--retry", "4",
            "--retry-all-errors", "--max-time", "120", "https://github.com/#{@repo}/releases/download/#{@tag}/#{name}", "-o", path)
      end
      raise "public assets differ from release" unless validate(root) == expected

      # Neither installer nor installed binary should see credentials or the runner's real home.
      home = File.join(root, ".usagi")
      isolated = { "HOME" => root, "PATH" => ENV.fetch("PATH"), "USAGI_HOME" => home, "USAGI_VERSION" => @tag }
      network = ENV.to_h.slice("HTTPS_PROXY", "https_proxy", "NO_PROXY", "no_proxy", "SSL_CERT_FILE", "CURL_CA_BUNDLE")
      run(isolated.merge(network), "bash", INSTALLER, unsetenv_others: true, chdir: root)
      installed = File.join(home, "bin/usagi")
      archive = paths(root).fetch("usagi-linux-amd64.tar.gz")
      binary = run("tar", "-xOzf", archive, "usagi")
      raise "installed bytes differ from verified archive" unless File.binread(installed) == binary.b
      version = run(isolated, installed, "--version", unsetenv_others: true, chdir: root)
      raise "unexpected installed version" unless version == "usagi #{@tag[1..]}\n"
      puts "Verified #{@tag} downloads and Linux installation."
    end
  end
end

if $PROGRAM_NAME == __FILE__
  assets = ReleaseAssets.new(ENV.fetch("GITHUB_REPOSITORY"), ENV.fetch("RELEASE_TAG"), ENV.fetch("GITHUB_SHA"))
  case ARGV.fetch(0)
  when "publish"
    raise "unexpected checkout" unless assets.run("git", "rev-parse", "HEAD").chomp == ENV.fetch("GITHUB_SHA")
    digests = assets.publish(ARGV.fetch(1))
    File.open(ENV.fetch("GITHUB_OUTPUT"), "a") { |f| f.puts "digests=#{JSON.generate(digests)}" }
  when "verify"
    assets.verify(JSON.parse(ENV.fetch("RELEASE_DIGESTS")))
  else
    abort "expected publish or verify"
  end
end
