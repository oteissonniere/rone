# Changelog

## [0.8.0] - 2027-01-02

This release makes `batch` and `eval` production-grade: `batch` now runs concurrently with retries and keeps going past failures, and `eval` reports metrics, compares profiles and gates on accuracy. Secrets are hardened too — the config file is written owner-only, API keys and URL credentials are never echoed back — and MCP clients get structured tool results.

### Added

- **Concurrent, fault-tolerant `batch`**: `--concurrency N` runs up to N requests at once, `--retries N` re-attempts retryable failures (connection errors, `429` and `5xx`, honouring `Retry-After`; a client error such as `400` is never retried), and `--continue-on-error` keeps going past a failed input and reports it as an error block instead of stopping the run. The MCP `batch` tool accepts the same options.
- **Eval metrics**: `rone eval` now reports the confusion matrix of `choice` questions, the mean distance for `score` questions, and accuracy per confidence bucket (calibration, so you can pick `min_confidence` from numbers), alongside the per-question accuracy and the list of misses.
- **Eval profile comparison and gate**: `--profile a,b` runs the same dataset against several profiles (one report block each, then a `summary:` line with each accuracy), and `--min-accuracy RATIO` exits `5` when a profile's accuracy falls below the ratio, so CI can fail when a preset or a model regresses.
- **MCP structured tool results**: on protocol `2025-06-18`, the `ask` and `batch` tools return an `outputSchema` with matching `structuredContent` (including a per-entry `below_threshold` flag in `batch`) next to the text blocks, so typed clients can consume results without parsing text. Older protocol versions keep the text-only output.
- **Owner-only config file**: `rone.toml` is written with `0600` permissions on Unix, and the console's profile form steers toward `api_key = "env:VAR"` so the key stays out of the file.

### Changed

- **`batch` exit codes**: without `--continue-on-error` the first failure stops the run and exits `1` (the answers already obtained are still printed); with `--continue-on-error` the run completes and exits `4` when any input failed, taking precedence over the `3` of a low confidence.
- **`eval` exit codes**: a failed case or profile exits `1`; `--min-accuracy` not met — or a dataset carrying no expected answers at all — exits `5`.
- The console's JavaScript is embedded from `src/console/` and linted with Biome in CI, so a console syntax error can no longer ship.

### Security

- The API key an inference endpoint echoes back in an error is redacted (`***`) in the CLI, the MCP tools and the console, covering raw, JSON-escaped (`\/`, `\"`) and unicode-escape (`\u002F`) forms.
- URL credentials (`user:password@`) are masked everywhere `base_url` is shown or reported — connection errors, `list-profiles`, `/api/state`, `/api/profiles` and `ask --dry-run` — including malformed or scheme-less URLs.
- A profile's stored `api_key` is erased when its `base_url` moves to a different server, and the console says so; the console's "default" button no longer erases the key.
- A malformed `env:VAR` reference is rejected without echoing the secret.

## [0.7.1] - 2026-12-24

Patch release: a console error introduced in 0.7.0 could quote a line of the user config file, possibly an API key. It now reports the line number only.

### Security

- When the user config file has a TOML syntax error, a profile write from the console reports it by line number only (`the user config file … is not valid TOML (line 2)`). In 0.7.0 the response carried the parser's full message, which quotes the offending source line — an `api_key` line included. Validation errors keep their reason, and the TOML detail is still shown for a preset submitted by the caller.

## [0.7.0] - 2026-12-24

Full code review and audit: the whole code base — CLI, MCP server, web console, Docker image and documentation — was read end to end, and every finding was reproduced against a local mock before being fixed. This release closes the security holes found in the console and the MCP endpoint, fixes the functional bugs, makes error messages say what actually went wrong, and removes the inconsistencies between commands.

### Security

- A console started without a token (loopback bind) now rejects requests whose `Host` is not a loopback address or whose `Origin` is another site (403), and `POST /mcp` requires `Content-Type: application/json` (415). A web page open in the same browser could previously call the API and the MCP endpoint, including through DNS rebinding.
- Only the exact name `localhost` and real loopback IP addresses count as loopback. A name such as `127.evil.com` no longer does, so it cannot pass the guard above, and `--host` with such a name requires a token.
- The MCP `ask` and `batch` tools no longer send a profile's `api_key` to a `base_url` overridden in the call. Define a dedicated profile for another endpoint.
- Preset names are validated everywhere (CLI, MCP, console): a name with a path separator or a leading dot is refused instead of reading a file outside the preset directories.
- The console escapes quotes and no longer builds inline handlers from profile or preset names, closing a script injection through a crafted name.

### Fixed

- `--api-key env:VAR` is resolved from the environment instead of being sent literally.
- A `score` answer given as a float is labelled with its nearest level by `ask` (`Serious (1.58)`) and matched by `eval`; a score answer carrying `probabilities` marks the retained level and shows its `score:` line.
- The console's preset editor shows the file that `ask` and the Test Lab actually load (it follows the preset search chain).
- Profile writes from the console start from the user config file on disk, under one lock, instead of the snapshot taken at startup: concurrent or external edits are no longer lost.
- `rone --config <path> serve` honours the given file.
- `rone serve --host localhost`, `::1` and `[::1]` start.
- MCP `json: true` output stays valid JSON: warnings go to a second content block.
- `rone upgrade` and `rone list-presets` work with a broken config file.
- An HTTP error whose body is not JSON reports its status (`server returned 401 Unauthorized: …`) instead of `invalid JSON response`, in the CLI, the MCP tools and the console.
- Console errors carry their cause: a rejected preset shows the TOML line and reason, an unreachable endpoint the connection error.
- A profile value that fails validation returns 400 with the reason instead of 500, and nothing is written.
- `eval` accepts `true`/`false` as the expected value of a `noul` question; an unusable expected value is shown as written instead of an empty word.
- An empty `api_key` counts as no key: no empty `Bearer` header is sent.
- `rone upgrade` compares versions numerically and never downgrades a build newer than the latest release.
- The score colour follows the question's own scale (2 to 10 levels) instead of a fixed 5-point one.
- The Docker health check follows `RONE_SERVE_PORT`.

### Added

- `--preset a,b` merges presets in `batch`, `eval` and the MCP tools, as it already did in `ask`.
- The console's profile table has an edit button that loads a profile into the form; emptying `min_confidence` or `timeout` then clears it (`POST /api/profiles` accepts an explicit `null` for both).
- The Test Lab takes variables for `{{name}}` placeholders (`POST /api/test` accepts a `vars` object).

### Changed

- The console refuses (409) a write that would have no effect: saving a preset whose name already exists in `./presets`, or editing a profile while another config file (`--config`, `$RONE_CONFIG`, `./rone.toml`) is in effect.
- A `$RONE_CONFIG` pointing to a missing file is an error, like `--config`, instead of being silently ignored.
- `batch` prints the answers already obtained before reporting a failed request (exit code 1); the MCP `batch` tool returns them with `isError: true`.
- A comma-separated profile list outside `ask` (`batch`, `eval`, `models`, MCP) is reported as an `ask`-only comparison instead of an unknown profile.
- In the Docker image, the bundled presets live next to the binary (`/usr/local/bin/presets`) so that user copies made in the console take effect, and the bind address and port come from `RONE_SERVE_HOST` / `RONE_SERVE_PORT`.
- `rone serve` startup messages are in English.
- README and AGENTS.md match the actual behaviour (config search order, `rone models` output, console and MCP rules).

## [0.6.9] - 2026-12-24

Patch release: noul answers now state their verdict instead of a raw yes probability, the console labels non-integer score values, and the Test Lab explains each question under its id.

### Fixed

- The CLI and the web console render `noul` answers as a yes/no verdict with its confidence — `max(p, 1 - p)` — instead of the raw yes probability, so a confident "no" (p = 0.03) reads as 97% confident rather than 3% (issue #24). `answer_confidence` returns the same verdict confidence, keeping `min_confidence` thresholds consistent.
- The console's score mapping recognises non-integer values: a raw model float (e.g. 1.5807) renders the rounded level label plus the raw value ("Serious (1.58)") instead of the bare number (issue #25).
- The console's QUESTION column shows each question's instructions under its id instead of a bare id; `/api/test` now returns an `instructions` map (issue #26).

## [0.6.8] - 2026-12-24

Patch release: the web console works again — a stray quote in the delete-profile button markup broke the entire embedded script, leaving the dashboard without login, profiles, presets or language toggle. CI now lints the console script so this class of breakage cannot ship again.

### Fixed

- The web console loads and works again (issue #23). A stray quote in the delete-profile button string (`src/serve.rs`) caused a JavaScript SyntaxError that killed the whole embedded script: the dashboard rendered without the login prompt, with empty profiles/presets and a dead EN/FR toggle. Broken since 0.6.4 (introduced by the i18n pass, issue #16), affecting 0.6.4 through 0.6.7.

### Added

- A CI job extracts the console `<script>` block from `src/serve.rs` and runs `node --check` on it, so any future syntax error in the embedded console JavaScript fails CI instead of shipping.

## [0.6.7] - 2026-12-23

Patch release: the Docker image now carries standard OCI labels (version, source repository), so container update tools like Arcane can resolve and display the release changelog instead of reporting a bare digest diff.

### Changed

- The Docker image embeds the standard OCI label set (`org.opencontainers.image.version`, `.source`, `.url`, `.title`, `.description`, `.licenses`, `.revision`) baked at build time. Update tooling that reads these labels — notably Arcane, which fetches the matching GitHub release notes — now shows what changed between two image versions (issue #20).

## [0.6.6] - 2026-12-22

Patch release: the web console's answer column now reads `noul` and `prob` answers instead of showing a dash, so the Test Lab is as readable as the CLI.

### Fixed

- The Test Lab answer column renders `noul` answers as the translated yes label plus their probability (`yes: X %` in English, `oui: X %` in French) and `prob` answers as their percentage, mirroring the CLI output instead of falling through to `—` (issue #18).

## [0.6.5] - 2026-12-22

Patch release: text answers from the CLI now carry a confidence line, so every rendered decision shows how solid it is at a glance — no need to switch to JSON to see the number behind a label.

### Added

- `ask`, `batch` and `eval` text answers render a `confidence: XX.XX%` line under each answer. For `choice` answers it is the chosen option's confidence, for `noul`/`prob` answers it falls back to the displayed value, and `score` answers carry no confidence so no line is shown. The line is plain text, so it appears identically on TTY and non-TTY output regardless of colour settings (issue #17).

## [0.6.4] - 2026-12-21

Patch release: the web console is now fully bilingual. The last hardcoded user-visible strings — example test text, score level labels, the elapsed-time unit, profile badges, HTTP error fallbacks and button labels — all go through the EN/FR catalogs, so the interface reads consistently in both languages.

### Changed

- The web console's remaining hardcoded user-visible strings now go through the i18n catalogs (issue #16). The example test text has English and French variants switched with the language — the textarea is only refilled when empty or still holding an example, never overwriting what was typed; the score label, the elapsed `ms` unit, the `user` preset badge, the HTTP error fallback and the delete-profile button label are translated, and the language switch group gets a translated `aria-label`. Config field identifiers (`base_url`, `model`, `min_confidence`, `api_key`, `timeout`) stay untranslated because they map to `rone.toml` keys.

## [0.6.3] - 2026-12-20

### Added

- Score answers are now rendered with the preset's criteria level label instead of the raw level index. A single `score` answer displays the level name (e.g. `score: Critical`), and a probability distribution over the levels keys each probability with its level name; both fall back to the raw value when no label is available. This applies to `ask`, `batch`, `eval`, the MCP `ask` and `batch` tools and the web console test lab (issue #15).
- `rone::score_levels` and `rone::level_label` are new public helpers: the first returns a preset's ordered score levels keyed by question id, the second the display label of a level (the text before the first `:`).

## [0.6.2] - 2026-12-20

### Fixed

- `score` questions now send their scale, fixing the `422 Unprocessable Entity ... needs 1 to 10 criteria levels` error returned by a real `/v1/systemone` server. A preset `score` question can declare an ordered `levels` list (2 to 10 entries), sent as the `criteria` array the endpoint expects; previously no criteria was sent for `score`. The bundled `severity` preset ships 5 ordered levels, and `validate` rejects a `score` question outside the 2–10 level bound before anything is sent.

### Changed

- The mock server answers a `score` question with the index of a `criteria` level, counted from 0, matching the System One contract; the integration-test pins are updated accordingly.

## [0.6.1] - 2026-12-20

### Added

- Docker installation procedure in the README (`## Installation` → `### With Docker`): prerequisites, `.env` setup from the new `.env.example` template, `docker compose up -d --build`, the no-build GHCR `docker run` path, verification, the uid-1000 `chown` for the mounted config volume, and the MCP-client streamable-http configuration. A `.env.example` template (`RONE_SERVE_TOKEN`, optional `RONE_CONFIG_DIR`) is now shipped and `.env` is git-ignored (issue #11).

## [0.6.0] - 2026-12-20

### Added

- `rone serve`: the MCP server is now reachable over Streamable HTTP at `POST /mcp`, alongside the existing stdio transport. It handles `initialize`, `tools/list`, `tools/call`, `ping`, notifications and JSON batches; it is stateless (no `Mcp-Session-Id`) and protected by the same Bearer token as the rest of the API. `GET /mcp` returns `405` (`Allow: POST, DELETE`) and `DELETE /mcp` is a no-op. Stdio MCP behaviour is unchanged (issue #8).
- Docker deployment: a multi-stage, non-root container image (serving the web console and the HTTP MCP endpoint on port 8123, with a curl-based healthcheck) plus a `docker-compose.yml` that mounts the user config directory and requires `RONE_SERVE_TOKEN`. Releases now also publish a multi-arch image (`linux/amd64` + `linux/arm64`) to `ghcr.io/oteissonniere/rone`, tagged `vX.Y.Z` and `latest` (issue #8).

## [0.5.0] - 2026-12-18

### Added

- `rone serve`: the web console is bilingual — English is the default language, French is available via an EN | FR switcher in the topbar. Every user-visible string (headings, buttons, labels, placeholders, help texts and dynamically rendered results) goes through an en/fr catalog; the choice is persisted in `localStorage` (`rone_lang`) and `<html lang>` follows the active language. The JSON API, token protection and write targets are unchanged (issue #7).

## [0.4.3] - 2026-12-08

### Fixed

- Bottles are built with `--no-rebuild`, so the GHCR tag matches the formula version (`0.4.3` instead of `0.4.3-1`): `brew upgrade` no longer reports `✘ Bottle Manifest` while falling back to the tarball.

## [0.4.2] - 2026-12-02

### Fixed

- Severity answers now render the score (`score: N`) instead of `—`, and score answers are ignored by `below_threshold`.
- Bottles are built on macOS 15 (Sequoia) instead of the deprecated macos-14 image.

## [0.4.1] - 2026-12-01

### Fixed

- Web console preset editor now reads the user-directory copy of a preset (marked with a `user_copy` flag in `GET /api/presets/{name}`) instead of the bundled file: bundled presets remain read-only, and the editor shows the copy the console actually writes.
- Homebrew tap bump step in the release workflow now points at the sidecar checksums downloaded into `dist/<artifact-name>/` and is idempotent against an already-existing release, so a new tag can publish (release + tap bump + bottles) instead of failing at the tap update.

## [0.4.0] - 2026-12-01

### Added

- `rone serve`: embedded web console serving a single page (profiles, presets and Test Lab dashboard) and a JSON API — `GET /api/state`, `GET /api/profiles`, `GET /api/presets`, `GET /api/presets/{name}`, `POST /api/presets`, `DELETE /api/presets/{name}`, `POST /api/profiles`, `DELETE /api/profiles/{name}`, `POST /api/test` (same chain as `ask`, with dry-run and latency), `POST /api/login` (HttpOnly cookie) and `POST /api/logout`.
- Profiles and presets editable directly from the interface: the write API targets the user directory (`~/.config/rone`), never the versioned files; bundled presets stay read-only (a local copy masks them).
- Console visual identity (`Charte/`, wordmark and mark SVG, CSS theme) and Test Lab results as percentages.

### Changed

- Security: binding to a non-loopback address requires a token (`--token` or `RONE_SERVE_TOKEN`); all `/api/*` routes require the `Authorization: Bearer <token>` header (localhost without token).


## [0.3.0] - 2026-11-17

### Added

- `rone mcp` now supports the profiles defined in `rone.toml`: a new `list_profiles` MCP tool lists them, and `ask` and `batch` accept a `profile` argument (with the `RONE_PROFILE` environment variable as fallback). Per-call target resolution follows the same rules as the CLI commands — `profile` argument, then `RONE_PROFILE`, then the config file's `default_profile`, then the built-in defaults.
- Per-call `model`, `base_url` and `min_confidence` arguments override the profile's values for that call; a profile is also the only way to carry an `api_key` (sent as a bearer token) and a request `timeout` to the MCP server — endpoints requiring authentication are now reachable from it.

### Fixed

- Unknown profile names in MCP mode are reported as a readable tool error ("no rone.toml found") instead of silently falling back to the built-in defaults.

## [0.2.2] - 2026-11-10

### Fixed

- `rone upgrade` (script installs): the latest-release check now sends a `User-Agent` header with its GitHub request, as required by the GitHub API (requests without one are rejected with HTTP 403). Without it, the up-to-date check silently failed and the installer was re-run every time.

## [0.2.1] - 2026-11-10

### Added

- `rone upgrade` (script installs): before re-running the installer, it now checks the latest published release on GitHub and stops with a "nothing to do" message when rone is already up to date; if the check cannot be done without network, it proceeds with the installer anyway.

## [0.2.0] - 2026-11-10

### Added

- `rone upgrade` subcommand: detects how rone is installed (installer script vs Homebrew) and self-upgrades accordingly — re-runs the installer script from GitHub for script installs, and prints the one-liner to run (`brew upgrade rone`) for Homebrew installs instead of executing it.

### Changed

- README: added a dedicated section for installing with Homebrew on macOS (tap, `brew trust`, install), an "Upgrading" section documenting `rone upgrade` and `brew upgrade rone`, brew uninstall steps in the uninstall section, and a self-upgrade item in the progress list.

## [0.1.3] - 2026-11-09

### Fixed

- `scripts/install.sh`: re-running the installer no longer accumulates versions — every previously installed `~/.local/share/rone/vX.Y.Z` directory is removed, so only the newest one remains on disk (the old version stays untouched if a run fails).
- Homebrew formula (`oteissonniere/homebrew-rone` tap): bundled presets were being extracted nested in `bin/presets/presets/`, where rone could not find them at runtime; they now land directly in `bin/presets`.

### Changed

- README: expanded coverage of the supported platforms, per-platform install and uninstall steps, and details on the MCP server.

## [0.1.2] - 2026-11-05

### Fixed

- `ask --profile <name>` (single profile, no comparison) is now actually used; it was silently ignored and the configured default profile — or the built-in localhost endpoint when there is no config file — was contacted instead.
- Requesting a profile that no `rone.toml` defines now fails with a clear error naming the profile and explaining where to create it, instead of silently falling back to the built-in default endpoint.

## [0.1.1] - 2026-11-04

### Added

- `scripts/install.sh`: one-liner end-user installer (`curl -fsSL ... | sh`) that detects the platform, verifies the release tarball's SHA-256 checksum and installs into `~/.local/share/rone/<version>/` with a symlink in `~/.local/bin`; supports pinned versions, and a `--dry-run` preview that resolves the latest release online (fully offline with a pinned version).

### Fixed

- Presets bundled next to the binary are found again when `rone` is run through a symlink (e.g. the installer's `~/.local/bin/rone`): the executable path is now resolved before looking for `presets/`.

## [0.1.0] - 2026-07-14

### Added

- `rone ask`: ask a System One decision model using a reusable preset
- `rone batch`: ask a model over many inputs (one state per line)
- `rone eval`: evaluate a preset over a labeled dataset and report accuracy
- `rone models`: list the models available on the configured endpoint
- `rone list-presets` and `rone list-profiles`
- `rone mcp`: run rone as an MCP (Model Context Protocol) server over stdio
- Six built-in presets: compliance, escalation, intent, sentiment, severity, triage
- Profile-based configuration (`rone.toml`): host, model and API key per profile
- Colored, human-friendly output; disable with `--no-color` or `NO_COLOR`
- JSON output on every command with `--json`
- `mock_server`: a deterministic mock of the `/v1/systemone` endpoint for offline tests
- Sample eval dataset in `examples/evals/triage.json`
- `scripts/release.sh`: builds and packages a distributable tarball in
  `dist/` (binary + presets + README/LICENSE/CHANGELOG) with a SHA-256
  sidecar for download verification
- GitHub Actions workflow that, on a `v*` tag matching the Cargo.toml
  version, builds macOS arm64/x86_64 and Linux x86_64/arm64 and publishes a
  GitHub Release with each tarball and `.sha256` sidecar as assets
