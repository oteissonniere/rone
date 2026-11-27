# frozen_string_literal: true
# Pushes the Homebrew bottles found as *.bottle.json in the current directory to
# GitHub Packages. Run from a directory containing one bottle JSON per macOS
# architecture (as produced by `brew bottle --json`).

require "json"

bottles = {}
Dir["*.bottle.json"].sort.each do |file|
  name, data = JSON.parse(File.read(file)).first
  bottles[name] ||= data
  bottles[name]["bottle"]["tags"].merge!(data["bottle"]["tags"])
end

GitHubPackages.upload_bottles(
  bottles, keep_old: false, dry_run: false, warn_on_error: false
)
