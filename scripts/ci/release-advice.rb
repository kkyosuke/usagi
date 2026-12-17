#!/usr/bin/env ruby
# frozen_string_literal: true

require "open3"

def output(*args)
  text, status = Open3.capture2(*args)
  abort "#{args.first} failed" unless status.success?
  text.chomp
end

def previous_release
  # Ignore tags on side branches and peel annotated tags to their commits.
  tags = Hash.new { |h, sha| h[sha] = [] }
  output("git", "for-each-ref", "--format=%(refname:strip=2) %(objectname) %(*objectname)", "refs/tags/v*").each_line do |line|
    tag, oid, peeled = line.split
    tags[peeled || oid] << tag
  end
  output("git", "rev-list", "--first-parent", "HEAD").each_line(chomp: true) do |sha|
    tags.fetch(sha, []).each do |tag|
      return tag if system("#{__dir__}/release-version.sh", tag.delete_prefix("v"), err: File::NULL)
    end
  end
  nil
end

current, selected = ARGV
next_version = "#{__dir__}/next-release-version.sh"
chosen = output(next_version, current, selected)
tag = previous_release
# Only controlled values are written to Actions outputs, never commit messages.
messages = output("git", "log", "-z", "--format=%B", tag ? "refs/tags/#{tag}..HEAD" : "HEAD").b.split("\0")
prefix = tag ? "Since #{tag}" : "Initial release"
advice = if messages.empty?
           "No new commits since #{tag}."
         else
           bump = if messages.any? { |m| m.match?(/\A\w+(\([^\n]*\))?!: |^BREAKING[ -]CHANGE: /i) }
                    "major"
                  elsif messages.any? { |m| m.match?(/\Afeat(\([^\n]*\))?: /i) }
                    "minor"
                  else
                    "patch"
                  end
           "#{prefix} (#{messages.size} #{messages.size == 1 ? "commit" : "commits"}), suggested #{bump} v#{output(next_version, current, bump)}."
         end
advice += " Selected #{selected} v#{chosen}."
warn "::warning::#{advice}" if messages.empty?
puts "advice=#{advice}"
File.open(ENV["GITHUB_STEP_SUMMARY"], "a") { |f| f.puts advice } if ENV["GITHUB_STEP_SUMMARY"]
