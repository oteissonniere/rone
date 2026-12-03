#!/usr/bin/env ruby
# frozen_string_literal: true

# Downloads the bottle artifacts of this workflow run from the GitHub artifact
# API into bottles/<tag>/, using stdlib Ruby only (the brew container has no
# Python and no unzip). Files are pulled one by one via their per-file URLs.
#
# Usage: GITHUB_TOKEN=... ruby scripts/download_bottles.rb
require "json"
require "net/http"

run_id = ENV.fetch("GITHUB_RUN_ID")
repo = ENV.fetch("GITHUB_REPOSITORY")
token = ENV.fetch("GITHUB_TOKEN")

def api(path)
  req = Net::HTTP.get_response(
    "api.github.com", path,
    "Authorization" => "Bearer #{token}",
    "Accept" => "application/vnd.github+json",
  )
  raise "GitHub API returned #{req.code} for #{path}" unless req.is_success?
  JSON.parse(req.body)
end

%w[bottle-arm64_tahoe bottle-sequoia].each do |name|
  artifacts = api(
    "/repos/#{repo}/actions/runs/#{run_id}/artifacts?name=#{name}&per_page=100"
  )["artifacts"] || []
  abort("No artifact named #{name}") if artifacts.empty?
  artifact = artifacts.max_by { |a| [a["updated_at"], a["id"].to_i] }

  files = api("/repos/#{repo}/actions/artifacts/#{artifact["id"]}")[ "files"] || []
  abort("Artifact #{name} has no files") if files.empty?

  dest = File.join("bottles", name.delete_prefix("bottle-"))
  Dir.mkdir(dest) unless File.directory?(dest)
  files.each do |f|
    req = Net::HTTP.get_response(
      URI("https://api.github.com" + f["url"]),
      "Authorization" => "Bearer #{token}",
    )
    raise "Download failed (#{req.code}) for #{f["name"]}" unless req.is_success?
    File.binwrite(File.join(dest, f["name"]), req.body)
  end
  puts "Downloaded #{name} to bottles/#{File.basename(dest)}"
end
