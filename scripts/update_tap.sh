#!/usr/bin/env bash
# Updates Formula/rone.rb on the homebrew-rone tap via the GitHub Contents API.
#
# Usage: TAP_TOKEN=<token> ./update_tap.sh <rendered-formula-file> [commit-message]
set -euo pipefail

: "${TAP_TOKEN:?TAP_GITHUB_TOKEN is required}"
formula_file="$1"
message="${2:-Update rone formula}"

existing_sha="$(curl -sfH "Authorization: Bearer $TAP_TOKEN" \
  -H "Accept: application/vnd.github+json" \
  https://api.github.com/repos/oteissonniere/homebrew-rone/contents/Formula%2Frone.rb \
  | ruby -rjson -e 'puts JSON.parse(STDIN.read)["sha"]')"

content_b64="$(base64 < "$formula_file" | tr -d '\n')"
FORMULA_B64="$content_b64" SHA="$existing_sha" MSG="$message" \
  ruby -rjson - > payload.json <<'RUBY'
puts JSON.dump({ "message" => ENV["MSG"], "content" => ENV["FORMULA_B64"], "sha" => ENV["SHA"] })
RUBY

curl -sf -X PUT \
  -H "Authorization: Bearer $TAP_TOKEN" \
  -H "Accept: application/vnd.github+json" \
  -d @payload.json \
  https://api.github.com/repos/oteissonniere/homebrew-rone/contents/Formula%2Frone.rb

rm -f payload.json
echo "homebrew tap formula updated"
