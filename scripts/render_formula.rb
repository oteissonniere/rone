#!/usr/bin/env ruby
# frozen_string_literal: true

# Renders homebrew/rone.rb.tpl into a formula.
#
# Usage: render_formula.rb <version> <arm_sha256> <x86_sha256> [bottle.json ...]
#
# Without bottle JSONs the formula has no bottle block. With them it gets a top-level
# `bottle do` block (root_url + one aligned `sha256 <tag>: "<digest>"` line per
# bottle tag) matching the images pushed to ghcr.io/oteissonniere/rone.
require "json"

version, arm_sha, x86_sha = ARGV[0], ARGV[1], ARGV[2]
template = File.read("homebrew/rone.rb.tpl", encoding: "utf-8")

tags = []
ARGV[3..].each do |path|
  formula = JSON.parse(File.read(path, encoding: "utf-8")).values.first
  tags.concat(formula["bottle"]["tags"].map { |tag, t| [tag, t["sha256"]] })
end

if tags.empty?
  block = nil
else
  tags.sort!
  max_tag = tags.map { |tag, _| tag.length }.max
  lines = ["  bottle do", '    root_url "https://ghcr.io/v2/oteissonniere/rone"']
  lines += tags.map do |tag, sha|
    "    sha256 #{tag}:#{' ' * (max_tag - tag.length + 1)}\"#{sha}\""
  end
  lines << "  end"
  block = lines.join("\n") + "\n"
end

template = template
  .gsub("__VERSION__", version)
  .gsub("__SHA256_ARM__", arm_sha)
  .gsub("__SHA256_X86__", x86_sha)

if block.nil?
  puts template.sub(/^__BOTTLE_BLOCK__\n/m, "")
else
  puts template.gsub("__BOTTLE_BLOCK__", block)
end
