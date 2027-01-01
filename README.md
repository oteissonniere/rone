<p align="center">
  <img src="Charte/rone-wordmark.svg" alt="rone — console de décision" width="176">
</p>

# Rone

> **Make decisions readable.** A focused Rust CLI and local console for
> System One models.

Rone (*Rust One*) connects [System One](#background) decision models — Clef,
Laya, Jev and compatible endpoints — to command-line workflows. Send a state
and typed questions; get structured choices and probabilities back.

> **Project status:** the CLI, MCP server, deterministic mock server and
> embedded web console are implemented. The console manages profiles,
> presets and test requests (`rone serve`).

## Quick start

Install the latest release:

```bash
curl -fsSL https://raw.githubusercontent.com/oteissonniere/rone/main/scripts/install.sh | sh
```

Run a preset against a ticket, then start the local web console if you want to
manage profiles and presets in a browser:

```bash
rone ask --preset triage --text "I was billed twice, please refund the duplicate."
rone serve
```

See [Installation](#installation) for Homebrew, source builds, platform
support and version-pinning options.

## Why

System One models don't write prose. Give them a *state* and *typed questions*,
and they return probabilities for the allowed answers. That makes them useful
for routing, triage and guardrails, though their JSON requests can be verbose.

Rone handles that request shape. Define questions once in a preset, choose an
endpoint profile, then send the input you want to evaluate. The request stays
inspectable with `--dry-run`; the result is readable in a terminal or
available as JSON for scripts.

## Installation

### Supported platforms

Prebuilt binaries are published as GitHub release assets for four targets:

| Platform | Target triple | Notes |
|---|---|---|
| macOS, Apple Silicon (arm64) | `aarch64-apple-darwin` | verified end-to-end via the installer script and Homebrew |
| macOS, Intel (x86_64) | `x86_64-apple-darwin` | built and published by the release CI |
| Linux x86_64 (glibc) | `x86_64-unknown-linux-gnu` | any 64-bit glibc distro: Debian, Ubuntu, Fedora, RHEL, Arch, ... |
| Linux ARM 64-bit (aarch64/arm64, glibc) | `aarch64-unknown-linux-gnu` | needs a 64-bit OS — verified on Raspberry Pi with the standard 64-bit image |

Prebuilt binaries do not cover musl-based distros (Alpine), 32-bit systems
or Windows. Building from source works anywhere Rust and its dependencies
build; macOS and Linux are exercised in CI, other platforms are best-effort.

### From a GitHub release

The same command installs on every platform above — the script detects your
system (`uname -s` / `uname -m`), downloads the matching tarball from the
latest GitHub Release, verifies its SHA-256 checksum and installs it into
`~/.local/share/rone/<version>/` with a symlink in `~/.local/bin`. The six
bundled presets come along next to the binary. No root needed: everything
stays inside your home directory. Requirements are `sh`, `curl`, `tar` and a
SHA-256 tool (`sha256sum` on Linux, `shasum` on macOS), all present by
default. The repository must be public on GitHub for this to work (the
script reads it from raw.githubusercontent.com and downloads release assets
unauthenticated):

The quick install command is in [Quick start](#quick-start).

macOS: the download goes through `curl`, so the binary is not flagged with
Apple's "quarantine" attribute — no Gatekeeper approval step after
installing. If `~/.local/bin` is not on your PATH (the installer tells you),
add this to your shell rc:

```bash
export PATH="$HOME/.local/bin:$PATH"
```

Linux ARM: make sure the OS itself is 64-bit — `uname -m` must print
`aarch64`. On a Raspberry Pi that means the standard 64-bit Raspberry Pi
OS, not the legacy 32-bit one.

Options — pin an exact version instead of latest, or preview without
installing:

```bash
curl -fsSL https://raw.githubusercontent.com/oteissonniere/rone/main/scripts/install.sh | sh -s -- 0.6.1       # install v0.6.1 exactly
curl -fsSL https://raw.githubusercontent.com/oteissonniere/rone/main/scripts/install.sh | sh -s -- --dry-run   # show what would be done, then exit
```

A `--dry-run` with a pinned version works fully offline (no GitHub API
call); online it resolves which release it would install.

Re-running the installer upgrades in place: the new version lands in
`~/.local/share/rone/v<version>/`, the `~/.local/bin/rone` symlink is
repointed at it, and previously installed version directories are removed —
only one version is kept on disk.

### With Homebrew (macOS)

On macOS you can also install rone from the project's
[Homebrew tap](https://github.com/oteissonniere/homebrew-rone). The formula
packages the same prebuilt release binaries published on GitHub:

```bash
brew tap oteissonniere/rone
brew trust oteissonniere/rone   # first time only; Homebrew warns about external taps
brew install rone
```

Homebrew installs the binary into `<prefix>/Cellar/rone/<version>/bin/`
(`<prefix>` is `/opt/homebrew` on Apple Silicon, `/usr/local` on Intel) and
links it as `rone` in `<prefix>/bin`, which is already on your PATH. Your
config, API keys and personal presets in `~/.config/rone/` work exactly as
with the other installs.

### From source

Rone is a single binary built with Rust (requires a Rust toolchain, e.g. via
rustup). From a checkout of this repo:

```bash
cargo install --path .     # installs rone (and mock_server) into ~/.cargo/bin
```

or build it in place:

```bash
cargo build --release      # binary in target/release/rone
```

### With Docker

Run rone's web console and MCP endpoint in a single container — no Rust
toolchain on the host. You need Docker Engine and Docker Compose v2
(`docker compose`). From a checkout of this repo, the container binds
`0.0.0.0`, so a token is **mandatory**; Docker Compose reads a `.env` file
next to the compose file automatically:

```bash
cp .env.example .env       # then edit RONE_SERVE_TOKEN in .env
docker compose up -d --build
```

`RONE_SERVE_TOKEN` is required; `RONE_CONFIG_DIR` is optional and points at the
host directory mounted as the container's config site (defaults to
`~/.config/rone`). To skip `.env`, export the variable instead:
`export RONE_SERVE_TOKEN=change-me`.

- Dashboard: `http://localhost:8123`; MCP endpoint: `http://localhost:8123/mcp`
  (Streamable HTTP). `docker compose ps` shows the container as `healthy`.
- Config persists: the user config site is mounted from `~/.config/rone` (set
  `RONE_CONFIG_DIR` to use another directory), so profiles and presets you edit
  in the console survive restarts. The container runs as a non-root user with
  uid 1000; on Linux hosts give the directory to it:
  `sudo chown -R 1000:1000 ~/.config/rone`.
- Reaching your inference server: inside the container `localhost` is the
  container itself, not your host. Without a `rone.toml` rone falls back to its
  built-in default `http://localhost:1234/v1` (model `laya`), which will not
  reach an LM Studio (or any `/v1/systemone` server) running on the host. Point
  the mounted `rone.toml` at the host's real address — e.g.
  `base_url = "http://192.168.1.50:1234/v1"` — or, on Linux, use
  `host.docker.internal` and add to the service:
  `extra_hosts: ["host.docker.internal:host-gateway"]`.
- API keys: a profile's `api_key = "env:VAR"` resolves the variable inside the
  container, not in your host shell. Pass it through — with `docker run` use
  `-e RONE_API_KEY`; with compose add
  `environment: ["RONE_API_KEY=${RONE_API_KEY}"]` and define `RONE_API_KEY` in
  `.env` (compose reads `.env` only for `${VAR}` substitution in the compose
  file, it does not forward every host variable).

To run the published image instead of building — a multi-arch image
(`linux/amd64`, `linux/arm64`) is released at `ghcr.io/oteissonniere/rone:latest`
and `ghcr.io/oteissonniere/rone:<version>`. The image version tag carries **no
`v` prefix** — it is `0.6.1` where the git tag is `v0.6.1`:

```bash
docker run -d --name rone -p 8123:8123 \
  -e RONE_SERVE_TOKEN=change-me \
  -v "$HOME/.config/rone:/home/rone/.config/rone" \
  ghcr.io/oteissonniere/rone:latest
```

The image binds `0.0.0.0:8123` by default; `-e RONE_SERVE_PORT=<port>` moves
the server and its health check together (publish the same port with `-p`).

MCP clients connect to the container over Streamable HTTP, authenticated with
the same Bearer token:

```json
{
  "mcpServers": {
    "rone": {
      "type": "streamable-http",
      "url": "http://localhost:8123/mcp",
      "headers": { "Authorization": "Bearer change-me" }
    }
  }
}
```

### Upgrading

`rone upgrade` detects how rone itself was installed (it resolves the
executable's symlinks, so a linked binary still finds its real location) and
does the right thing:

- **installer script** — first checks the latest published release on GitHub:
  if rone is already up to date, it stops there with a "nothing to do"
  message. Otherwise it re-runs `scripts/install.sh`: the latest release lands
  in `~/.local/share/rone/v<version>/`, the symlink is repointed and older
  version directories are removed (if the check cannot be done without network,
  it proceeds with the installer anyway);
- **Homebrew** — rone does not touch brew's installs, it only prints the
  command to run:

  ```bash
  brew upgrade rone
  ```
- **Docker** — `rone upgrade` does not run inside the container; update the
  image instead. With the compose file in this repo (which builds from source),
  `git pull && docker compose up -d --build` rebuilds on the new code. When
  running the published image, `docker pull ghcr.io/oteissonniere/rone:latest`
  and recreate the container — or let Watchtower update it automatically.

Without the subcommand: re-run the one-liner from above (script install), run
`brew upgrade rone` (Homebrew), or update the image as above (Docker).

### Uninstall

An installer-based install touches exactly two things — the version directory
under `~/.local/share/rone/` and the symlink in `~/.local/bin`. Your config,
API keys and personal presets in `~/.config/rone/` are untouched:

```bash
rm ~/.local/bin/rone                 # remove the symlink
rm -rf ~/.local/share/rone/v0.6.1    # remove one version (adjust the name)
# or everything installed by rone:
rm -rf ~/.local/share/rone
```

Remove `~/.config/rone/` as well if you no longer want your local config and
personal presets. For a Homebrew install:

```bash
brew uninstall rone                  # remove rone (your ~/.config/rone stays)
brew untap oteissonniere/rone        # optional: drop the tap too
```

For a from-source install:

```bash
rm ~/.cargo/bin/rone ~/.cargo/bin/mock_server
```

## Background

System One models answer constrained questions in a single forward pass, with
no text generation. Questions come in three types:

- `choice`: pick exactly one option from a list
- `score`: rate something on an ordered scale of levels
- `noul`: a yes/no probability

Most implementations follow the request shape popularised by TypeSafe's Jev
(`POST /v1/systemone`): a model name, a `state`, and a map of `questions`,
answered with `answers` keyed by question id.

A raw request looks roughly like this:

```json
{
  "model": "laya",
  "state": "I was billed twice, please refund the duplicate.",
  "questions": {
    "department": {
      "type": "choice",
      "instructions": "Who should handle this?",
      "criteria": {
        "billing": "billing issues",
        "technical": "technical issues",
        "sales": "sales issues"
      }
    }
  }
}
```

> Note: `criteria` depends on the question type. A `choice` question sends an
> **object** (option → description); a `score` question sends an **ordered
> array** of level descriptions, from the low end to the high end of the scale
> (2 to 10 levels). This was verified against a live server.

The response is keyed by question id, with the shape below (verified against a
live endpoint):

```json
{
  "answers": {
    "department": {
      "type": "choice",
      "choice": "billing",
      "confidence": 0.954,
      "probabilities": {
        "billing": 0.970,
        "technical": 0.022,
        "sales": 0.008
      }
    },
    "needs_human": {
      "type": "noul",
      "noul": 0.344
    }
  }
}
```

## Goals

- Talk to any `/v1/systemone`-compatible endpoint (LM Studio or another local
  server, a self-hosted gateway, a hosted API), with a configurable base URL.
- Reusable **presets**: describe your questions once in a small config file,
  then reuse them by name.
- **Composable presets**: `--preset a,b` merges the question sets of several
  presets into a single request, so guardrails can be chained (triage +
  compliance, triage + severity, ...).
- **Parametrizable input**: text from an argument, a file or stdin, plus
  variables injected into the question text.
- **Readable output**: a table of options with their probabilities, and a
  `--json` mode for scripts.
- **Side-by-side comparison**: `--profile a,b` sends the same preset to
  several servers/models at once and renders their answers side by side.
- **Helpful validation**: catch common mistakes before sending (empty option
  lists, too many options in one `choice` question, low confidence), with clear
  messages instead of raw server errors.
- **Offline debugging**: `--dry-run` prints the exact request that would be
  sent, without any network call.

## Progress

- **Working CLI** (`src/main.rs`): `rone ask` built on `clap`, with `tokio` /
  `reqwest` for the HTTP call and `serde` / `serde_json` / `toml` for
  (de)serialization.
- **Library** (`src/lib.rs`): preset parsing, validation, request building,
  answer extraction and rendering are exposed as a public Rust API in the same
  `rone` crate; the binary is a thin CLI on top of it, with no HTTP in the
  library.
- **Presets**: reusable question sets loaded from `presets/<name>.toml`
  (see `presets/triage.toml`, `presets/severity.toml`,
  `presets/escalation.toml`, `presets/intent.toml`,
  `presets/sentiment.toml` and `presets/compliance.toml`);
  `rone list-presets` shows the available presets. Presets resolve from the
  `presets/` directory of the working directory, then from the user config
  directory (`~/.config/rone/presets`, honoring `XDG_CONFIG_HOME`), then from
  `presets/` next to the `rone` executable (so an installed binary finds its
  presets).
- **Composable presets**: `--preset a,b` (in `ask`, `batch`, `eval` and the
  MCP tools) merges the questions of
  several presets into one `/v1/systemone` request. A question id defined in
  several presets is accepted only when the definitions are identical (the
  same question, deduplicated); conflicting definitions are a clear error.
- **Option descriptions**: an optional `criteria` table in a preset
  describes each `choice` option; without one, the option name is its own
  description. A `score` question instead carries an ordered `levels` list
  (2 to 10 entries) describing the scale from low to high.
- **Parametrizable input**: text from `--text`, `--file`, or stdin.
- **Request building**: sends a `/v1/systemone` request with `criteria` shaped
  per question type — an object (option → description) for `choice`, an ordered
  array of levels for `score` — as the endpoint expects.
- **Readable output**: a probability table (`*` marks the chosen option) and a
  `--json` mode for scripts. A `score` answer shows the preset's level label
  (e.g. `score: Critical`) instead of the raw index — a raw float score shows
  the nearest level plus the value (`score: Serious (1.58)`) — and a
  probability distribution over the levels is labeled the same way; this applies to `ask`,
  `batch`, `eval`, the MCP tools and the web console. Every answer that
  carries a confidence — a `choice` pick, or a `noul`/probability value — is
  followed by a `confidence:` line in `ask`, `batch` and profile comparison,
  mirroring the console's confidence column; score answers carry no
  confidence. Text output is colored on a terminal (bold ids,
  green/yellow/red magnitudes); piping disables colors, `--no-color` forces
  them off, and the `NO_COLOR` environment variable is honored.
- **Request latency**: in text mode, the duration of each request is shown
  under the answer table (`elapsed: 842 ms`, seconds above 1 s); in batch
  mode one line per input plus a `total:` line for the whole run.
- **Validation**: rejects empty `choice` option lists and criteria entries
  for unknown options, requires 2 to 10 levels for a `score` question, and
  warns when a single `choice` question has many options.
- **Confidence threshold**: `--min-confidence` accepts answers only when the
  model is confident enough; below the threshold it warns and exits with
  code 3, so scripts can act conditionally.
- **Variables**: `--var NAME=VALUE` (repeatable) injects values into question
  instructions via `{{name}}` placeholders; an unknown placeholder is a
  clear error before anything is sent.
- **Dry run**: `--dry-run` prints the endpoint URL and the exact request
  body (after preset, variable and profile resolution) without sending
  it; in comparison mode one block is printed per profile.
- **Batch mode**: `rone batch` runs the same preset over many inputs (one
  state per line, from `--file` or stdin); `--json` emits an array of
  `{"input", "answers"}` objects for scripts. Fault tolerance is tunable:
  `--concurrency N` runs up to N requests at once (default 1, sequential),
  `--retries N` re-attempts retryable failures (connection errors, `429` and
  `5xx`, honouring `Retry-After`; a client error such as `400` is never
  retried), and `--continue-on-error` keeps going past a failed input and
  reports it as an error block instead of stopping the run. By default the
  first failure stops the run and the inputs behind it are not sent, but the
  answers already obtained are still printed before the error, and the command
  exits with code `1`. With `--continue-on-error` the run completes and exits
  with code `4` when any input failed (taking precedence over the `3` of a low
  confidence).
- **Eval mode**: `rone eval` runs a preset over a labeled dataset (a JSON
  array of `{"input", "expected"}` objects, from `--file` or stdin) and
  reports per-question accuracy, the confusion matrix of `choice` questions,
  the mean distance for `score` questions, and accuracy per confidence bucket
  (calibration, so you can pick `min_confidence` from numbers), plus the list
  of misses, so you can check how a preset/model pair behaves before relying
  on it; `--json` emits the same report as a JSON object for scripts.
  `--concurrency N` runs the cases in parallel and `--retries N` re-attempts
  retryable failures (the eval stops at the first failure, and a failed case
  exits with code `1`). `--profile a,b` compares profiles on the same
  dataset: one report block per profile, then a `summary:` line with each
  profile's accuracy; JSON mode emits an array of `{profile, model, report}`
  objects. A profile that fails does not stop the others: its error goes to
  stderr (and becomes a `{profile, model, error}` JSON entry), and the run
  exits with code `1`, ahead of the accuracy gate. `--min-accuracy RATIO`
  exits with code `5` when a profile's accuracy falls below the ratio (the
  report is printed first), so CI can fail when a preset or a model regresses;
  the gate also fails with code `5` when the dataset carries no expected
  answers at all, since such a run can never meet the ratio.
- **Profiles**: a config file (`rone.toml`) defines named server/model
  profiles (`base_url`, `model`, `min_confidence`, `api_key`, `timeout`);
  pick one with `--profile` (or the `RONE_PROFILE` environment variable) or
  set a `default_profile`. Command-line flags override the profile. `rone list-profiles` shows the profiles of the loaded
  config file (the default is marked with `*`; literal `api_key` values are
  hidden, `env:VAR` references are shown). Passing a comma-separated list
  (`--profile a,b`) sends the same preset to each listed profile and renders
  their answers side by side, one labeled block per profile; JSON mode emits
  an array of `{profile, model, answers}` objects. Comparison is an `ask`
  and `eval` feature: the other commands take a single profile and say so
  when given a list.
- **MCP server mode**: `rone mcp` serves the presets as MCP tools over stdio
  (`list_presets`, `list_profiles`, `ask`, `batch`), so AI agents can call
  them; tool calls accept the same profiles as the CLI commands (via a
  `profile` argument or the `RONE_PROFILE` environment variable).
- **Model listing**: `rone models` queries the `/models` endpoint of the
  selected profile (or `--base-url`) and lists the available models, one per
  line (the display name in bold — the model id when the server sends no
  name — followed by the description when there is one); the profile's
  `api_key` and `timeout` are honored.
- **Self-upgrade**: `rone upgrade` detects how rone itself was installed
  (installer script or Homebrew) by resolving the executable's symlinks; for a
  script install it re-runs `scripts/install.sh` from GitHub (unless the
  running version is already the latest release, or newer), for a brew
  install it prints `brew upgrade rone` without touching brew's installs.
- **Mock server** (`src/bin/mock_server.rs`): a local
  `/v1/systemone`-compatible endpoint with deterministic answers (a pure
  function of the input), so the CLI can be exercised end to end without an
  inference server; the integration tests in `tests/` run against it.
- **Examples**: sample tickets in `examples/tickets.txt` for batch mode,
  and a sample labeled dataset in `examples/evals/triage.json` for eval
  mode.
- **Verified** against a live `/v1/systemone` endpoint (LM Studio).

## Roadmap

- Publish on crates.io
- First-class example of a multi-question preset with `--var` variables

## Draft interface

Illustrative only; names and flags may change.

```toml
# presets/triage.toml
[questions.department]
type = "choice"
instructions = "Who should handle this?"
options = ["billing", "technical", "sales"]

[questions.department.criteria]
# optional: describe each option for the model
billing = "billing issues"
technical = "technical issues"
sales = "sales issues"

[questions.needs_human]
type = "noul"
instructions = "A human must handle this."
```

```toml
# presets/severity.toml — a `score` question carries an ordered scale
[questions.severity]
type = "score"
instructions = "Rate the severity from 1 (minor) to 5 (critical)."
# ordered levels, sent as the `criteria` array (2 to 10 levels)
levels = ["Minor", "Moderate", "Serious", "Severe", "Critical"]
```

```bash
# one-off question
rone ask --preset triage --text "I was billed twice, please refund"

# merge several presets into a single request (e.g. triage + compliance guardrail)
rone ask --preset triage,compliance --text "I was billed twice, please refund"

# list the presets available in presets/
rone list-presets

# list the models served by a profile
rone models --profile local

# from a file or stdin, against a specific endpoint
cat ticket.txt | rone ask --preset triage --base-url http://localhost:1234/v1

# machine-readable output
rone ask --preset triage --file ticket.txt --json

# plain output, no colors even on a terminal
rone ask --preset triage --text "I was billed twice" --no-color

# act only when the model is confident enough (exit code 3 otherwise)
rone ask --preset triage --text "I was billed twice" --min-confidence 0.9

# compare two profiles (two servers/models) side by side
rone ask --preset triage --text "I was billed twice" --profile local,production

# inject variables into question instructions ({{name}} placeholders in the preset)
rone ask --preset triage --text "I was billed twice" --var team=support --var lang=fr

# show the exact request that would be sent, without sending it
rone ask --preset triage --text "I was billed twice" --dry-run

# many inputs at once: one state per line, from a file or stdin
rone batch --preset triage --file examples/tickets.txt
cat examples/tickets.txt | rone batch --preset triage --json

# run the inputs concurrently, retry retryable failures, and keep going past
# a failed input (exit code 4 when at least one input failed)
rone batch --preset triage --file examples/tickets.txt \
  --concurrency 8 --retries 3 --continue-on-error

# evaluate a preset over a labeled dataset (a JSON array of {"input", "expected"})
rone eval --preset triage --file examples/evals/triage.json
rone eval --preset triage --file examples/evals/triage.json --json

# compare profiles on the same dataset (one report block per profile, then a
# summary), failing with exit code 5 when an accuracy falls below the ratio
rone eval --preset triage --file examples/evals/triage.json \
    --profile local,production --min-accuracy 0.6

# upgrade rone itself: re-runs the installer script when installed with it,
# prints `brew upgrade rone` for a Homebrew install
rone upgrade
```

### Configuration file

Rone reads an optional TOML config file to define named **profiles** — a
`base_url`, a `model`, and optional `min_confidence`, `api_key` and
`timeout` bundled together. The first existing file in this order is used:

1. `--config <path>` (explicit)
2. `$RONE_CONFIG`
3. `./rone.toml` (current directory)
4. `~/.config/rone/rone.toml` (or `$XDG_CONFIG_HOME/rone/rone.toml`)

A path you name yourself (`--config` or `$RONE_CONFIG`) must exist: a missing
file is an error, not a silent fallback to the next location. An empty
`api_key` counts as no key.

If none exists, rone uses its built-in defaults (`http://localhost:1234/v1`,
model `laya`).

```toml
# rone.toml
default_profile = "local"

[profiles.local]
base_url = "http://localhost:1234/v1"
model = "laya"
min_confidence = 0.8

[profiles.production]
base_url = "https://api.example.com/v1"
model = "laya-2"
# Bearer token; "env:VAR" reads it from the environment
api_key = "env:RONE_API_KEY"
# request timeout in seconds
timeout = 30
```

Pick a profile with `--profile`, or set the `RONE_PROFILE` environment
variable; without either, `default_profile` is used (and without that, the
built-in defaults). An explicit `--profile` flag wins over the environment
variable, and explicit flags always win over the profile. A comma-separated
list (`--profile a,b`) compares the listed profiles side by side:

```bash
# use the "production" profile
rone ask --preset triage --profile production --text "I was billed twice"

# the profile sets base_url/model, but a flag overrides it
rone ask --preset triage --profile local --model laya-2 --text "..."

# point at a specific config file
rone ask --preset triage --config ./ci.rone.toml --profile production --text "..."

# list the profiles of the loaded config file
rone list-profiles
```

`api_key` accepts a literal token or an `env:VAR` reference, resolved from
the environment when the profile is used, so the secret stays out of the
file. `timeout` is a number of seconds. Both can be overridden on the
command line with `--api-key` and `--timeout`.

See [`config.example.toml`](config.example.toml) for a full annotated example.

### MCP server

`rone mcp` runs rone as a Model Context Protocol (MCP) server over stdio, so
an AI agent that speaks MCP (Claude Desktop, Cursor, or any client able to
launch and talk to a local process) can use your System One decision models:
it discovers the available presets, asks one state through a preset, or
batch-processes many — without you writing JSON requests by hand.

How it works:

- Transport is JSON-RPC 2.0 with one message per line on stdin/stdout; all
  logging goes to stderr so it can never corrupt the protocol stream.
- Supported protocol versions: `2025-06-18`, `2025-03-26` and `2024-11-05`.
- A failed call does not crash the server: errors come back as a normal tool
  result flagged with `isError: true` plus a readable message, so an agent can
  react to them.

The same four tools are also served over Streamable HTTP by the web console:
`rone serve` exposes `POST /mcp` (stateless, one JSON-RPC message per request,
Bearer token when one is configured), so an agent can talk to a running rone
without launching a process per client — see [Web
console](#web-console) and [With Docker](#with-docker).

Four tools are exposed:

| Tool | Required arguments | Optional arguments |
|---|---|---|
| `list_presets` | — | — |
| `list_profiles` | — | — |
| `ask` | `preset`, `state` (the input text to analyze) | `vars`, `min_confidence`, `model`, `base_url`, `profile`, `json` |
| `batch` | `preset`, `states` (an array of strings, or one state per line in a single string) | same as `ask` |

Optional arguments:

- `vars`: an object of strings substituted for the preset's `{{name}}`
  placeholders.
- `min_confidence` (0..1): when any answer falls below it, the call is
  flagged `isError` and prefixed with a per-answer warning — the answers
  themselves are still returned, so the agent can decide what to do with them.
  With `json: true` the warnings come as a second text block, so the first
  block stays valid JSON.
- `model` / `base_url`: override the profile's model and base_url for that
  call only. The profile's `api_key` is **not** sent to an overridden
  `base_url`: a key only ever goes to its own profile's endpoint.
- `profile`: a profile name from `rone.toml`; it provides the call with
  `base_url`, `model`, `min_confidence`, `api_key` and `timeout`.
- `json: true`: machine-readable JSON instead of the rendered table.

**Structured output.** On protocol version `2025-06-18`, `ask` and `batch`
return machine-readable results in addition to the rendered text: `tools/list`
advertises an `outputSchema` for both tools, and their results carry a
`structuredContent` object. For `ask` that object is `{ "answers",
"below_threshold" }`; for `batch` it is an envelope `{ "results", "done",
"failed", "not_sent", "warnings" }` with one row per input, each row carrying
its own `below_threshold` list. Every field the schema declares is `required`
and no extra field is allowed, so a typed client can rely on the shape. Older
versions get the text blocks alone — `structuredContent` and `outputSchema` are
omitted; over stdio the version is settled during `initialize`.

Over Streamable HTTP the version comes from the `MCP-Protocol-Version` request
header. A client that omits it is served the `2025-03-26` baseline and receives
text only, with no `structuredContent`; send `MCP-Protocol-Version: 2025-06-18`
to get the structured fields. A version the server does not support is rejected
with a `400` and a `-32600` error rather than silently downgraded.

Endpoint resolution in MCP mode follows the same rules as the CLI commands.
For each call, the target is resolved from, in order: the `profile` argument,
then the `RONE_PROFILE` environment variable, then the config file's
`default_profile`, then the built-in defaults (model `laya` at
`http://localhost:1234/v1`). Per-call `model`, `base_url` and
`min_confidence` arguments override the profile's values for that call; only
the profile can carry an `api_key` and a request `timeout`. If your model
lives elsewhere, define a profile in `rone.toml` (or pass `RONE_PROFILE`)
and reference it per call:

```json
{
  "name": "ask",
  "arguments": {
    "preset": "triage",
    "state": "I was billed twice",
    "profile": "inference"
  }
}
```

An unknown profile name is a readable `isError` result telling you no
`rone.toml` was found — not a crash.

Client configuration (Claude Desktop, Cursor or any MCP client) — the server
is a local command, so `command` must resolve to your installed binary; use
the absolute path (`~/.local/bin/rone`) if it is not on the client's PATH:

```json
{
  "mcpServers": {
    "rone": {
      "command": "rone",
      "args": ["mcp"]
    }
  }
}
```

Presets resolve from the preset search chain: the `presets/` directory of
the working directory the server is started in, then the user config
directory (`~/.config/rone/presets`), then `presets/` next to the `rone`
executable (so an installed binary always finds its bundled presets). Desktop
clients usually start rone from an unknown working directory, so if you want
your own presets served through MCP, put them in `~/.config/rone/presets/` —
they will be found regardless of where the client launches the server.

### Mock server

A small `/v1/systemone`-compatible server (`src/bin/mock_server.rs`) answers
with deterministic, pseudo-random values generated from the input (FNV-1a),
so the full CLI path — request, network, rendering, exit codes — can be
exercised without an inference server:

```bash
cargo run --bin mock_server              # http://127.0.0.1:8123
RONE_MOCK_PORT=9000 cargo run --bin mock_server   # another port
```

The mock listens on `8123` by default — the same port `rone serve` uses. If you
run both at once, move one: `RONE_MOCK_PORT=9000` for the mock or
`RONE_SERVE_PORT=9000` for the console.

Then point the CLI at it:

```bash
rone ask --preset triage --text "I was billed twice" \
    --base-url http://127.0.0.1:8123/v1 --model mock

rone batch --preset triage --file examples/tickets.txt \
    --base-url http://127.0.0.1:8123/v1 --model mock

rone eval --preset triage --file examples/evals/triage.json \
    --base-url http://127.0.0.1:8123/v1 --model mock
```

Answers are a pure function of the input: the same state and questions always
produce the same answers. `choice` answers carry a confidence between 0.85
and 0.99, `noul` answers a probability between 0.10 and 0.899, and `score`
answers the index of one of the question's `criteria` levels (counted from 0) —
so both sides of a `--min-confidence` threshold are reachable. The integration tests in
`tests/mock_integration.rs` pin the exact values.

### Web console

`rone serve` starts an embedded web console (server in `src/serve.rs`, assets in `src/console/`) backing the
`/v1/systemone` API — a dashboard, a preset/profile editor and a test lab:

```bash
rone serve                              # http://127.0.0.1:8123
rone serve --host 0.0.0.0 --token t     # non-loopback (token required)
RONE_SERVE_HOST=0.0.0.0 RONE_SERVE_PORT=9000 rone serve   # same via environment
```

- Binds `127.0.0.1:8123` by default; `--host` and `--port` change the bind
  (`RONE_SERVE_HOST` and `RONE_SERVE_PORT` do the same from the environment).
- On a non-loopback address, `--token` (or `RONE_SERVE_TOKEN`) is required;
  without one rone refuses to start. On loopback, access is open.
- On API routes and the MCP endpoint, the token (if set) is required as
  `Authorization: Bearer` or, for the dashboard, via the HttpOnly `rone_token`
  cookie set by `POST /api/login`.
- Without a token (open loopback access), rone only answers requests whose
  `Host` is the loopback address and whose `Origin`, when present, is the
  console itself — another web page open in your browser cannot drive the
  server (`403`). `POST /mcp` requires `Content-Type: application/json`
  (`415` otherwise).
- The console also serves the MCP server over Streamable HTTP at `POST /mcp`
  (see [MCP server](#mcp-server) below): the same four tools, stateless, one
  JSON-RPC message per request. `GET /mcp` answers `405` and `DELETE /mcp` is
  a no-op `200` — no sessions are kept.

The console shows the active config and presets (`GET /api/state`), profiles
(`GET /api/profiles`) and presets (`GET /api/presets`, `GET /api/presets/{name}`),
edits profiles and presets (`POST /api/profiles`, `DELETE /api/profiles/{name}`,
`POST /api/presets`, `DELETE /api/presets/{name}`) and runs a test request
through the same chain as `rone ask` (`POST /api/test`, with `dry_run`,
`latency` and optional `vars` for `{{name}}` placeholders); results respect `min_confidence` with a `200` + warning body below
threshold, `404` for an unknown preset, and `400`/`502` for invalid input and
an unreachable endpoint. `POST /api/logout` clears the login cookie.

Writes go to the user config location only — `~/.config/rone/rone.toml` for
profiles and `~/.config/rone/presets/` for presets — never to the versioned
repository files. Presets bundled with rone are read-only in the editor (a
copy in the user directory shadows them). In `POST /api/profiles`, a field
left out keeps the profile's current value; `min_confidence` and `timeout`
are cleared with an explicit `null` (in the console: load the profile with ✎,
then empty the field). The editor always shows the file
the preset search chain resolves, i.e. the one `rone ask` and the Test Lab
load. The console refuses (`409`) a write that could not take effect: a
preset whose name already exists in the working directory's `presets/`
(which comes first in the chain), or a profile while another config file
(`--config`, `$RONE_CONFIG`, `./rone.toml`) takes precedence over the user
one. `rone --config <path> serve` shows the profiles of that file.

## Related projects

Rone is not the first tool around System One models. Related work:

- [Laya](https://github.com/NandhaKishorM/laya): the open non-autoregressive decision model
- [`laya-decision`](https://docs.rs/crate/laya-decision/latest): a pure-Rust port of Laya that runs inference on candle
- [`jigor-cli`](https://docs.rs/crate/jigor-cli/latest): a Rust CLI and HTTP gateway for several System One models
- [`opendecider`](https://pypi.org/project/opendecider-client/): Python server and client, Jev-compatible, including LM Studio setups
- [Cloudflare Clef](https://developers.cloudflare.com/workers-ai/models/clef/) and [TypeSafe Jev](https://docs.typesafe.ai/): the models and API this protocol comes from

Rone does not run models itself. It focuses on the client side: making the
request and the result easy for humans to work with.

## Known caveats of System One models

- Calibration varies by model and task; treat probabilities as signals, not guarantees.
- Questions with many options in a single `choice` can degrade results.
- Support for the `/v1/systemone` endpoint depends on your inference server and
  model format. Check your server's documentation.

## Releasing

`scripts/release.sh` builds the release binary and packages it with its
presets and docs into a self-contained tarball:

```bash
./scripts/release.sh                                  # for this machine's architecture
./scripts/release.sh x86_64-unknown-linux-gnu        # or an explicit target triple
```

It writes `dist/rone-v<version>-<target>.tar.gz` (extract to any directory,
run `rone/` — the presets bundled next to it are picked up automatically) and a
`.sha256` sidecar:

```bash
cd dist && shasum -a 256 -c rone-v0.1.0-aarch64-apple-darwin.tar.gz.sha256
# (or sha256sum -c on Linux)
```

On GitHub, pushing a tag matching the Cargo.toml version (`git push origin
v0.1.0`) triggers `.github/workflows/release.yml`, which builds every
supported target — macOS arm64/x86_64 and Linux x86_64/arm64 — and publishes
a GitHub Release with each tarball plus its `.sha256` sidecar as assets. The
same workflow builds the Docker image natively for linux/amd64 and
linux/arm64 and publishes the multi-arch manifest to
`ghcr.io/oteissonniere/rone`.

## Contributing

Ideas, issues and pull requests are welcome.

Development loop — the same checks CI runs on every push and pull request:

```bash
cargo fmt && cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

A few conventions:

- **Presets** live in `presets/<name>.toml`, one file per use case;
  `rone list-presets` picks them up from the working directory.
- **Profiles** belong in a local `rone.toml` (gitignored);
  `config.example.toml` is the annotated reference for the format.
- **Integration tests** in `tests/` run against the bundled mock server
  (`src/bin/mock_server.rs`), so no inference server is needed to verify a
  change.

## License

MIT. See [LICENSE](LICENSE).

Rone is an independent project and is not affiliated with TypeSafe,
Cloudflare, Convai or any model author mentioned above.

## Brand

Rone uses forest ink `#172A24`, mist ivory `#F3F4ED` and decision lime
`#D7F36B`. The [identity guide](Charte/Identite-Rone.md) documents the logo,
palette and usage; the [wordmark](Charte/rone-wordmark.svg) is available as SVG.
