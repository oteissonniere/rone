//! Rone library: build and interpret `/v1/systemone` requests.
//!
//! No HTTP, no CLI: just presets, validation, request building, answer
//! extraction and rendering. The `rone` binary (`src/main.rs`) adds the
//! command line and the network call on top.

/// `GET /v1/models` response envelope (OpenAI-compatible, e.g. LM Studio).
#[derive(Deserialize, Debug, PartialEq)]
pub struct ModelList {
    #[serde(default)]
    pub data: Vec<ModelInfo>,
}

/// One model entry inside `GET /v1/models`.
#[derive(Deserialize, Debug, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use color::ColorMode;

pub mod color;
pub mod config;
pub mod mock;

/// Mask the credentials of a URL with `***`, so a `base_url` like
/// `http://user:password@host/…` can be shown without leaking the password.
///
/// Everything up to the **last** `@` of the whole string is replaced, so a
/// password that contains `@`, `/`, `#` or `?` — written unencoded, which
/// makes the URL malformed — is masked too. The scheme (`http://`) is kept so
/// the masked string still reads like a URL; a string without a `://` is
/// masked from its start. A string with no `@` is returned unchanged.
///
/// This is display-only: a URL whose path happens to contain `@` is
/// over-masked, which is harmless here.
///
/// ```
/// assert_eq!(rone::mask_url_credentials("http://user:pw@a.example/v1"), "http://***@a.example/v1");
/// assert_eq!(rone::mask_url_credentials("http://a.example/v1"), "http://a.example/v1");
/// assert_eq!(rone::mask_url_credentials("http://user:pw/x@host/v1"), "http://***@host/v1");
/// ```
pub fn mask_url_credentials(url: &str) -> String {
    // Mask up to the last '@' of the whole string, so an unencoded '/', '#'
    // or '?' inside a malformed password does not hide the credentials from
    // this function (the authority stops at the first '/', but the '@' may be
    // past it).
    let Some(at_pos) = url.rfind('@') else {
        return url.to_string();
    };
    // Keep the scheme so the masked string still reads like a URL. When there
    // is no '://', or the scheme would start after the '@', mask from the
    // start of the string.
    let prefix_end = match url.find("://") {
        Some(pos) if pos + 3 <= at_pos => pos + 3,
        _ => 0,
    };
    format!("{}***{}", &url[..prefix_end], &url[at_pos..])
}

/// A preset file: `presets/<name>.toml`.
#[derive(Deserialize, Serialize, Debug, PartialEq)]
pub struct Preset {
    pub questions: BTreeMap<String, QuestionDef>,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
pub struct QuestionDef {
    #[serde(rename = "type")]
    pub kind: QuestionType,
    pub instructions: String,
    #[serde(default)]
    pub options: Vec<String>,
    /// Optional option → description, sent as `criteria` for `choice`
    /// questions. Options without a description use their own name.
    #[serde(default)]
    pub criteria: BTreeMap<String, String>,
    /// Ordered scale levels for `score` questions, from the low end to the
    /// high end. Sent as the `criteria` array; the endpoint accepts 2 to 10
    /// levels, which [`validate`] enforces before sending.
    #[serde(default)]
    pub levels: Vec<String>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum QuestionType {
    Choice,
    Score,
    Noul,
}

impl QuestionType {
    pub fn as_str(self) -> &'static str {
        match self {
            QuestionType::Choice => "choice",
            QuestionType::Score => "score",
            QuestionType::Noul => "noul",
        }
    }
}

/// The preset search chain, in order of precedence: `presets/` in the
/// working directory, the user config directory `<config_home>/rone/presets`,
/// and `presets/` next to the running executable (symlinks are resolved, so a
/// binary linked from e.g. `~/.local/bin` still finds the presets bundled with
/// its real install location). Existing directories only, in this order.
pub fn preset_dirs() -> Vec<PathBuf> {
    let user = config::config_home().map(|home| home.join("rone/presets"));
    let exe = std::env::current_exe().ok().and_then(|exe| {
        // Resolve symlinks so the directory of the *real* binary is used.
        let real = std::fs::canonicalize(&exe).unwrap_or(exe);
        real.parent().map(|dir| dir.join("presets"))
    });
    preset_dirs_from(Path::new("presets"), user, exe)
}

/// The chain rule of [`preset_dirs`], split out for testing.
fn preset_dirs_from(cwd: &Path, user: Option<PathBuf>, exe: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in [Some(cwd.to_path_buf()), user, exe]
        .into_iter()
        .flatten()
        .filter(|dir| dir.is_dir())
    {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// How the running `rone` binary was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// By the GitHub installer script, under `~/.local/share/rone/vX.Y.Z/bin`.
    Script,
    /// By a Homebrew formula, inside `<prefix>/Cellar/rone/<version>/bin`.
    Brew,
}

/// The pure classification rule of [`exe_install_kind`], split out for testing:
/// it looks at the directory of the running executable (with its symlinks
/// already resolved). Returns `None` when the location is not one rone knows
/// how to manage (e.g. a source build under `target/`).
pub fn classify_install_kind(exe_dir: &str) -> Option<InstallKind> {
    if exe_dir.contains("/Cellar/rone/") {
        Some(InstallKind::Brew)
    } else if exe_dir.contains("/.local/share/rone/v") {
        Some(InstallKind::Script)
    } else {
        None
    }
}

/// Detect how this `rone` binary was installed by resolving the symlinks of
/// the running executable and classifying its real install directory, so a
/// symlinked `~/.local/bin/rone` or `/opt/homebrew/bin/rone` still maps back
/// to its true location.
pub fn exe_install_kind() -> Option<InstallKind> {
    let exe = std::env::current_exe().ok()?;
    let real = std::fs::canonicalize(&exe).unwrap_or(exe);
    classify_install_kind(real.parent()?.to_str()?)
}

/// Whether a running version needs no upgrade: it is the latest published
/// release, or newer than it (a build ahead of the last release must never be
/// "upgraded" down to it). GitHub release tags look like `v0.2.1` while rone's
/// own version is a plain semver string, so the tag's leading `v` is ignored.
/// Versions are compared numerically (`0.10.0` is newer than `0.9.0`); when
/// either one is not a plain `x.y.z`, only an exact match counts.
pub fn is_up_to_date(current_version: &str, latest_tag: &str) -> bool {
    let latest = latest_tag.trim_start_matches('v');
    match (version_numbers(current_version), version_numbers(latest)) {
        (Some(current), Some(latest)) => current >= latest,
        _ => latest == current_version,
    }
}

/// The numeric components of a plain `x.y.z` version, or `None` when the
/// string is anything else (pre-release suffix, missing component, ...).
fn version_numbers(version: &str) -> Option<Vec<u64>> {
    let parts: Vec<u64> = version
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    (parts.len() == 3).then_some(parts)
}

/// Load a preset from `<dir>/<name>.toml`, the first file found in the
/// preset search chain ([`preset_dirs`]).
pub fn load_preset(name: &str) -> Result<Preset> {
    Ok(load_preset_with_source(name)?.0)
}

/// Validate a preset name: non-empty and a single file name (no path
/// separator, no leading dot), so a name can never escape a preset directory.
/// Every loader goes through this, whatever the caller (CLI, MCP, console).
pub fn validate_preset_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('.') || name.contains('/') || name.contains('\\') {
        bail!("invalid preset name '{name}'");
    }
    Ok(())
}

/// The file a preset name resolves to: `<dir>/<name>.toml` in the first of
/// `dirs` that holds it, or `None` when no directory does.
pub fn find_preset(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let file = format!("{name}.toml");
    dirs.iter()
        .map(|dir| dir.join(&file))
        .find(|path| path.is_file())
}

/// Read and parse one preset file, returning the preset and its raw TOML
/// source.
pub fn load_preset_file(path: &Path) -> Result<(Preset, String)> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read preset file {}", path.display()))?;
    let preset =
        parse_preset(&content).with_context(|| format!("in preset file {}", path.display()))?;
    Ok((preset, content))
}

/// Load a preset and its raw TOML source, from `<dir>/<name>.toml`, the
/// first file found in the preset search chain ([`preset_dirs`]).
pub fn load_preset_with_source(name: &str) -> Result<(Preset, String)> {
    validate_preset_name(name)?;
    let dirs = preset_dirs();
    let path = find_preset(name, &dirs).with_context(|| {
        let searched = dirs
            .iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        if searched.is_empty() {
            format!("preset '{name}' not found (no presets/ directory found)")
        } else {
            format!("preset '{name}' not found (searched: {searched})")
        }
    })?;
    load_preset_file(&path)
}

/// Load several presets and merge their question sets into one preset:
/// every question of every given preset, answered in a single request. A
/// question id defined in several presets is accepted only when the
/// definitions are identical (the same question); conflicting
/// definitions are an error.
pub fn load_presets(names: &[String]) -> Result<Preset> {
    if names.is_empty() {
        bail!("no preset given");
    }
    let mut merged = Preset {
        questions: BTreeMap::new(),
    };
    for name in names {
        let preset = load_preset(name)?;
        for (id, q) in preset.questions {
            match merged.questions.get(&id) {
                Some(existing) => {
                    if *existing != q {
                        bail!(
                            "question '{id}' is defined differently in preset '{name}'; \
                             keep a single definition for this question"
                        );
                    }
                }
                None => {
                    merged.questions.insert(id, q);
                }
            }
        }
    }
    Ok(merged)
}

/// Load a `--preset` argument: one preset name, or a comma-separated list
/// (`a,b`) merged into one preset by [`load_presets`]. Names are trimmed and
/// empty entries dropped.
pub fn load_preset_list(spec: &str) -> Result<Preset> {
    let names: Vec<String> = spec
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(String::from)
        .collect();
    load_presets(&names)
}

/// List the names of the presets available in the preset search chain
/// ([`preset_dirs`]), sorted, duplicates removed.
pub fn list_presets() -> Result<Vec<String>> {
    let mut names = Vec::new();
    for dir in preset_dirs() {
        let entries = std::fs::read_dir(&dir)
            .with_context(|| format!("failed to read the {} directory", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|os| anyhow::anyhow!("preset file name is not valid UTF-8: {os:?}"))?;
            if let Some(stem) = name.strip_suffix(".toml") {
                let stem = stem.to_string();
                if !names.contains(&stem) {
                    names.push(stem);
                }
            }
        }
    }
    names.sort();
    Ok(names)
}

/// One labeled evaluation case: an input text and the expected answer for
/// each question — a choice option name, `"yes"`/`"no"` (or `true`/`false`)
/// for `noul`, a level index for `score`.
#[derive(Deserialize, Debug, PartialEq)]
pub struct EvalCase {
    pub input: String,
    #[serde(default)]
    pub expected: BTreeMap<String, Value>,
}

/// Parse an eval dataset: a JSON array of `{input, expected}` objects.
pub fn parse_eval_cases(content: &str) -> Result<Vec<EvalCase>> {
    let cases: Vec<EvalCase> = serde_json::from_str(content).context(
        "failed to parse the eval dataset: expected a JSON array of {input, expected} objects",
    )?;
    if cases.is_empty() {
        bail!("the eval dataset contains no cases");
    }
    Ok(cases)
}

/// Load an eval dataset from a file.
pub fn load_eval_cases(path: &Path) -> Result<Vec<EvalCase>> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read eval dataset {}", path.display()))?;
    parse_eval_cases(&content).with_context(|| format!("in eval dataset {}", path.display()))
}

/// Render a list of preset names as a human-friendly listing, with a header
/// hinting at the `--preset` flag.
pub fn render_presets(names: &[String], colors: ColorMode) -> String {
    let mut out = String::from("Presets (use --preset <name>):\n");
    for name in names {
        out.push_str(&format!("  {}\n", colors.bold(name)));
    }
    out
}

/// Parse a preset from TOML content.
pub fn parse_preset(content: &str) -> Result<Preset> {
    let preset: Preset = toml::from_str(content).context("failed to parse preset TOML")?;
    if preset.questions.is_empty() {
        bail!("preset defines no questions");
    }
    Ok(preset)
}

/// Catch common mistakes before sending, with clear messages.
pub fn validate(preset: &Preset) -> Result<()> {
    for (id, q) in &preset.questions {
        if q.kind == QuestionType::Choice {
            if q.options.is_empty() {
                bail!("question '{id}': a choice question needs at least one option");
            }
            for option in q.criteria.keys() {
                if !q.options.contains(option) {
                    bail!("question '{id}': criteria entry for unknown option '{option}'");
                }
            }
            if q.options.len() > 10 {
                eprintln!(
                    "warning: question '{id}' has {} options in a single choice; \
                     this may degrade results",
                    q.options.len()
                );
            }
        }
        if q.kind == QuestionType::Score && !(2..=10).contains(&q.levels.len()) {
            bail!(
                "question '{id}': a score question needs 2 to 10 criteria levels, \
                 found {}",
                q.levels.len()
            );
        }
    }
    Ok(())
}

/// Input text comes from --text, --file, or stdin (in that order).
pub fn read_state(text: &Option<String>, file: &Option<PathBuf>) -> Result<String> {
    let raw = if let Some(t) = text {
        t.clone()
    } else if let Some(f) = file {
        std::fs::read_to_string(f)
            .with_context(|| format!("failed to read file {}", f.display()))?
    } else {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read stdin")?;
        buf
    };
    let state = raw.trim().to_string();
    if state.is_empty() {
        bail!("empty input: provide text with --text, --file, or stdin");
    }
    Ok(state)
}

/// One state per line from --file or stdin; blank lines are skipped.
pub fn read_states(file: &Option<PathBuf>) -> Result<Vec<String>> {
    let raw = if let Some(f) = file {
        std::fs::read_to_string(f)
            .with_context(|| format!("failed to read file {}", f.display()))?
    } else {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read stdin")?;
        buf
    };
    let states: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect();
    if states.is_empty() {
        bail!("empty input: provide one state per line with --file or stdin");
    }
    Ok(states)
}

/// Parse `NAME=VALUE` pairs into an ordered map. The value may contain
/// further `=` characters; the split happens at the first one.
pub fn parse_vars(vars: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for var in vars {
        let (name, value) = var
            .split_once('=')
            .with_context(|| format!("invalid variable '{var}': expected NAME=VALUE"))?;
        if name.is_empty() {
            bail!("invalid variable '{var}': the name must not be empty");
        }
        map.insert(name.to_string(), value.to_string());
    }
    Ok(map)
}

/// Replace `{{name}}` placeholders in `text` with the given variables.
/// An unknown placeholder is an error: better to fail than to send it to the
/// model.
pub fn substitute(text: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let end = after_open
            .find("}}")
            .with_context(|| "unterminated '{{' placeholder in question instructions")?;
        let name = after_open[..end].trim();
        let value = vars
            .get(name)
            .with_context(|| format!("unknown variable '{{{name}}}' in question instructions"))?;
        out.push_str(value);
        rest = &after_open[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Build the `/v1/systemone` request body. `vars` are substituted into the
/// instructions of every question.
pub fn build_request(
    model: &str,
    state: &str,
    preset: &Preset,
    vars: &BTreeMap<String, String>,
) -> Result<Value> {
    let mut questions = serde_json::Map::new();
    for (id, q) in &preset.questions {
        let instructions =
            substitute(&q.instructions, vars).with_context(|| format!("in question '{id}'"))?;
        let mut qval = json!({
            "type": q.kind.as_str(),
            "instructions": instructions,
        });
        if q.kind == QuestionType::Choice {
            // The endpoint expects `criteria` as an object (option -> description).
            let mut criteria = serde_json::Map::new();
            for opt in &q.options {
                // An option without a description is described by its own name.
                let description = q.criteria.get(opt).cloned().unwrap_or_else(|| opt.clone());
                criteria.insert(opt.clone(), json!(description));
            }
            qval["criteria"] = Value::Object(criteria);
        } else if q.kind == QuestionType::Score {
            // The endpoint expects `criteria` as an ordered array of level
            // descriptions, from the low end to the high end of the scale.
            let levels: Vec<Value> = q.levels.iter().map(|level| json!(level)).collect();
            qval["criteria"] = Value::Array(levels);
        }
        questions.insert(id.clone(), qval);
    }
    Ok(json!({
        "model": model,
        "state": state,
        "questions": questions,
    }))
}

/// Interpret the HTTP response of an endpoint: its JSON body on success, a
/// readable error otherwise. The status is checked *before* the body is
/// parsed, so an error page that is not JSON (a proxy's HTML `401`, a plain
/// text `502`) still reports its status instead of a JSON parse error.
/// `status` is the displayable status line (e.g. `401 Unauthorized`). The
/// library stays HTTP-free: callers pass what their client received.
pub fn parse_endpoint_response(
    url: &str,
    success: bool,
    status: &str,
    body: &str,
) -> Result<Value> {
    if !success {
        let body = body.trim();
        if body.is_empty() {
            bail!("server returned {status}");
        }
        // A JSON error body is shown compact; anything else is cut short.
        let detail = match serde_json::from_str::<Value>(body) {
            Ok(json) => json.to_string(),
            Err(_) if body.chars().count() > 300 => {
                format!("{}…", body.chars().take(300).collect::<String>())
            }
            Err(_) => body.to_string(),
        };
        bail!("server returned {status}: {detail}");
    }
    serde_json::from_str(body).with_context(|| format!("invalid JSON response from {url}"))
}

/// Pull the `answers` map out of a `/v1/systemone` response.
pub fn extract_answers(response: &Value) -> BTreeMap<String, Value> {
    response
        .get("answers")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// The confidence an answer carries: its `confidence` field, the verdict
/// confidence for `noul` (`max(p, 1 − p)` — a confident "no" carries as much
/// weight as a confident "yes"), or `prob`.
pub fn answer_confidence(answer: &Value) -> Option<f64> {
    if let Some(c) = answer.get("confidence").and_then(Value::as_f64) {
        return Some(c);
    }
    if let Some(p) = answer.get("noul").and_then(Value::as_f64) {
        return Some(p.max(1.0 - p));
    }
    answer.get("prob").and_then(Value::as_f64)
}

/// The answers whose confidence is below `min`, or missing (in preset order).
/// Score answers carry no confidence, so they are never flagged: the
/// threshold applies to confidence-bearing answers only.
pub fn below_threshold(answers: &BTreeMap<String, Value>, min: f64) -> Vec<(String, Option<f64>)> {
    answers
        .iter()
        .filter_map(|(id, answer)| {
            if answer.get("score").is_some() {
                return None;
            }
            let conf = answer_confidence(answer);
            match conf {
                Some(c) if c >= min => None,
                _ => Some((id.clone(), conf)),
            }
        })
        .collect()
}

/// The value an answer carries as a comparable string: the picked option
/// for `choice`, `"yes"`/`"no"` for `noul` (0.5 and up is "yes"), the
/// level index for `score` (a raw float is rounded to the nearest level).
pub fn answer_value(answer: &Value) -> Option<String> {
    if let Some(choice) = answer.get("choice").and_then(Value::as_str) {
        return Some(choice.to_string());
    }
    if let Some(p) = answer.get("noul").and_then(Value::as_f64) {
        return Some(if p >= 0.5 { "yes".into() } else { "no".into() });
    }
    score_value(answer).map(|s| (s.round() as u64).to_string())
}

/// The `score` an answer carries, as a number. Models return either a level
/// index (`3`) or a raw float (`1.5807`); both are accepted. Negative or
/// non-finite values are not scores.
fn score_value(answer: &Value) -> Option<f64> {
    answer
        .get("score")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s >= 0.0)
}

/// Whether the model's answer matches the expected value: an option name,
/// `"yes"`/`"no"` for `noul`, or a number for `score`.
pub fn answer_matches(answer: &Value, expected: &Value) -> bool {
    match (answer_value(answer), expected_value(expected)) {
        (Some(got), Some(want)) => got == want,
        _ => false,
    }
}

/// The expected value as a comparable string: a string as-is, a boolean as
/// `"yes"`/`"no"`, a level index as its decimal representation. `None` for
/// anything else (null, arrays, negative or fractional numbers).
fn expected_value(expected: &Value) -> Option<String> {
    match expected {
        Value::String(s) => Some(s.clone()),
        // `true`/`false` are the natural JSON spelling of a `noul` verdict.
        Value::Bool(yes) => Some(if *yes { "yes" } else { "no" }.to_string()),
        _ => expected.as_u64().map(|n| n.to_string()),
    }
}

/// The ordered `levels` of every `score` question in the preset, keyed by
/// question id. Only score questions that declare at least one level appear,
/// so the presence of an id marks a score question with usable labels. The
/// renderers use this to show score answers with the preset's criterion
/// labels instead of the raw level indices the endpoint returns.
pub fn score_levels(preset: &Preset) -> BTreeMap<String, Vec<String>> {
    let mut levels = BTreeMap::new();
    for (id, question) in &preset.questions {
        if question.kind == QuestionType::Score && !question.levels.is_empty() {
            levels.insert(id.clone(), question.levels.clone());
        }
    }
    levels
}

/// The display label of one score level: the text before the first `:` (the
/// short criterion word, e.g. `Severe`), or the whole level when it has no
/// `:`. This keeps score output readable while the full level text — the
/// description sent as `criteria` — stays in the preset.
pub fn level_label(level: &str) -> String {
    level
        .split_once(':')
        .map(|(head, _)| head.trim())
        .unwrap_or(level)
        .to_string()
}

/// The text shown for a score `value`: the preset's level label when the
/// question has levels covering it, else the raw number. A non-integer value
/// (a raw model float) shows the nearest level plus the raw value, e.g.
/// `Serious (1.58)`, like the web console does.
fn score_text(levels: Option<&Vec<String>>, value: f64) -> String {
    let is_integer = value.fract() == 0.0;
    let mut index = value.round() as usize;
    if let Some(levels) = levels
        && !levels.is_empty()
        && value < levels.len() as f64
    {
        // 4.6 on a 5-level scale rounds to 5: stay on the last level.
        index = index.min(levels.len() - 1);
    }
    match levels.and_then(|levels| levels.get(index)) {
        Some(level) if is_integer => level_label(level),
        Some(level) => format!("{} ({value:.2})", level_label(level)),
        None if is_integer => index.to_string(),
        None => format!("{value:.2}"),
    }
}

/// The label shown for a probability key that is a score level: the
/// preset's level label when the question has levels and `key` is a number
/// (see [`score_text`]), else the key as-is (option names, non-numeric keys).
fn prob_key_label(levels: Option<&Vec<String>>, key: &str) -> String {
    if levels.is_none() {
        return key.to_string();
    }
    match key.parse::<f64>() {
        Ok(value) if value.is_finite() && value >= 0.0 => score_text(levels, value),
        _ => key.to_string(),
    }
}

/// Render one set of answers as a readable table (optionally colored) or
/// as JSON. The preset supplies the `score` question levels so score answers
/// show their criterion labels; pass a preset without levels to fall back to
/// the raw indices.
///
/// Each answer that carries a confidence — the `confidence` field for
/// `choice`, the verdict confidence for `noul`, `prob` otherwise — is
/// followed by a `confidence:` line, matching the web console's confidence
/// column. Score answers carry no confidence and get no line.
pub fn render_answers(
    answers: &BTreeMap<String, Value>,
    preset: &Preset,
    as_json: bool,
    colors: ColorMode,
) -> String {
    render_answers_with(answers, &score_levels(preset), as_json, colors)
}

/// [`render_answers`] with the score levels already resolved, so a batch or
/// comparison resolves them once instead of per item.
fn render_answers_with(
    answers: &BTreeMap<String, Value>,
    levels: &BTreeMap<String, Vec<String>>,
    as_json: bool,
    colors: ColorMode,
) -> String {
    if as_json {
        return serde_json::to_string_pretty(answers).unwrap_or_default();
    }
    let mut out = String::new();
    for (id, answer) in answers {
        out.push_str(&format!("{}:\n", colors.bold(id)));
        // Level label when the question has levels, raw number otherwise. The
        // colour hint follows the position on the question's own scale (the
        // last of its 2 to 10 levels is 1.0); without levels, a nominal
        // 5-point scale.
        let score_line = |score: f64| {
            let top = match levels.get(id) {
                Some(levels) if levels.len() > 1 => (levels.len() - 1) as f64,
                _ => 5.0,
            };
            format!(
                "  score: {}\n",
                colors.magnitude(&score_text(levels.get(id), score), score / top)
            )
        };
        // choice: `probabilities` map + `choice` for the picked option
        if let Some(probs) = answer.get("probabilities").and_then(Value::as_object) {
            let qlevels = levels.get(id);
            let mut entries: Vec<(String, f64)> = probs
                .iter()
                .filter_map(|(k, v)| v.as_f64().map(|p| (k.clone(), p)))
                .collect();
            entries.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            // The picked entry: the `choice` option, or the level a `score`
            // answer points at. Matched on the raw key, before labelling.
            let chosen = answer.get("choice").and_then(Value::as_str);
            let chosen_level = score_value(answer).map(f64::round);
            // Score level indices become their labels; option names stay as-is.
            let mapped: Vec<(String, f64, bool)> = entries
                .iter()
                .map(|(key, prob)| {
                    let picked = chosen == Some(key.as_str())
                        || (chosen_level.is_some() && key.parse::<f64>().ok() == chosen_level);
                    (prob_key_label(qlevels, key), *prob, picked)
                })
                .collect();
            // Pad to the widest label, at least the 24 columns the table uses.
            let width = mapped
                .iter()
                .map(|(name, _, _)| name.chars().count())
                .max()
                .unwrap_or(0)
                .max(24);
            for (name, prob, picked) in &mapped {
                let line = format!("{name:<width$} {:>7.2}%", prob * 100.0, width = width);
                if *picked {
                    // The picked option stands out in green.
                    out.push_str(&format!("  {}\n", colors.green(&format!("*{line}"))));
                } else {
                    out.push_str(&format!("  {line}\n"));
                }
            }
            // A score answer that also carries a distribution still states
            // the level it settled on.
            if let Some(score) = score_value(answer) {
                out.push_str(&score_line(score));
            }
        } else if let Some(prob) = answer.get("noul").and_then(Value::as_f64) {
            // Show the verdict and its confidence, not the raw yes
            // probability: a "no" at 3% is a 97% confident answer, not a 3%
            // one (issue #24). The colour hint still follows the yes
            // probability, so a low p stays green.
            let verdict = if prob >= 0.5 { "yes" } else { "no" };
            let value = format!("{:>8.2}%", prob.max(1.0 - prob) * 100.0);
            out.push_str(&format!(
                "  {}: {}\n",
                verdict,
                colors.magnitude(&value, prob)
            ));
        } else if let Some(score) = score_value(answer) {
            out.push_str(&score_line(score));
        } else if let Some(prob) = answer.get("prob").and_then(Value::as_f64) {
            let value = format!("{:>8.2}%", prob * 100.0);
            out.push_str(&format!("  {}\n", colors.magnitude(&value, prob)));
        } else {
            out.push_str(&format!("  {answer}\n"));
        }
        // Confidence indicator: every answer that carries one — the
        // `confidence` field for `choice`, the verdict confidence for
        // `noul`, `prob` otherwise — gets a `confidence:` line, matching the
        // web console's confidence column.
        // Score answers carry no confidence, so they get no line. Plain text,
        // so the rendering stays colour-safe.
        if let Some(conf) = answer_confidence(answer) {
            out.push_str(&format!("  confidence: {:.2}%\n", conf * 100.0));
        }
    }
    out
}

/// Format a duration as a short human-friendly string: `842 ms` below one
/// second, `1.2 s` at a second and above.
pub fn format_duration(elapsed: Duration) -> String {
    let ms = elapsed.as_millis();
    if ms >= 1000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{ms} ms")
    }
}

/// Render a request latency as a display line: `elapsed: 842 ms`.
pub fn render_latency(elapsed: Duration) -> String {
    format!("elapsed: {}", format_duration(elapsed))
}

/// Render the list of available models: one line per model, the display name
/// (falling back to the model id) in bold, followed by the description when
/// present.
pub fn render_models(models: &[ModelInfo], colors: ColorMode) -> String {
    let mut out = String::new();
    for model in models {
        let name = colors.bold(model.name.as_deref().unwrap_or(&model.id));
        match model.description.as_deref() {
            Some(description) => out.push_str(&format!("{name}: {description}")),
            None => out.push_str(&name),
        }
        out.push('\n');
    }
    out
}

/// One entry of a rendered batch: the input's position in the batch, the
/// input text, the answers the model produced, the request latency, and an
/// optional error when the input could not be answered. A failed entry
/// carries `error` with empty `answers`, and its latency is ignored by the
/// renderers.
#[derive(Clone)]
pub struct BatchEntry {
    /// The input's 1-based number in the batch. The renderers label each
    /// block with it, so rendering a subset keeps the original numbers.
    pub index: usize,
    /// The input text that was sent.
    pub input: String,
    /// The answers extracted from the response; empty when the input failed.
    pub answers: BTreeMap<String, Value>,
    /// How long the request took; ignored when `error` is set.
    pub elapsed: Duration,
    /// The failure message when the input could not be answered.
    pub error: Option<String>,
}

/// Render a batch of entries: one numbered block per input in text mode —
/// each followed by its `elapsed: ...` line, or by its `error: ...` line when
/// the input failed — and a JSON array of `{"input", "answers"}` objects for
/// successes and `{"input", "error"}` objects for failures in JSON mode.
pub fn render_batch(
    entries: &[BatchEntry],
    preset: &Preset,
    as_json: bool,
    colors: ColorMode,
) -> String {
    if as_json {
        let arr: Vec<Value> = entries
            .iter()
            .map(|entry| match &entry.error {
                None => json!({ "input": &entry.input, "answers": &entry.answers }),
                Some(err) => json!({ "input": &entry.input, "error": err }),
            })
            .collect();
        return serde_json::to_string_pretty(&arr).unwrap_or_default();
    }
    let levels = score_levels(preset);
    let mut out = String::new();
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "{}\n",
            colors.bold(&format!("#{}: {}", entry.index, entry.input))
        ));
        match &entry.error {
            None => {
                out.push_str(&render_answers_with(&entry.answers, &levels, false, colors));
                out.push('\n');
                out.push_str(&format!("{}\n", render_latency(entry.elapsed)));
            }
            Some(err) => out.push_str(&format!("error: {err}\n")),
        }
    }
    out
}

/// Render comparison results: the same questions answered by several
/// profiles, one labeled block per profile in text mode, each followed by
/// its `elapsed: ...` line, and a JSON array of
/// `{"profile", "model", "answers"}` objects in JSON mode.
pub fn render_comparison(
    results: &[(String, String, BTreeMap<String, Value>, Duration)],
    preset: &Preset,
    as_json: bool,
    colors: ColorMode,
) -> String {
    if as_json {
        let arr: Vec<Value> = results
            .iter()
            .map(|(profile, model, answers, _)| {
                json!({ "profile": profile, "model": model, "answers": answers })
            })
            .collect();
        return serde_json::to_string_pretty(&arr).unwrap_or_default();
    }
    let levels = score_levels(preset);
    let mut out = String::new();
    for (i, (profile, model, answers, elapsed)) in results.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "{}\n",
            colors.bold(&format!("--- {profile} ({model}) ---"))
        ));
        out.push_str(&render_answers_with(answers, &levels, false, colors));
        out.push('\n');
        out.push_str(&format!("{}\n", render_latency(*elapsed)));
    }
    out
}

/// The outcome of one eval case: the input, the expected answers, and the
/// answers the model actually produced.
pub struct EvalResult {
    pub input: String,
    pub expected: BTreeMap<String, Value>,
    pub answers: BTreeMap<String, Value>,
}

/// The fate of one profile in an eval comparison. A profile either ran every
/// case and produced results to render, or failed before that. Keeping both
/// in one value lets a comparison show the profiles that did run while still
/// reporting the ones that failed, and lets the caller drive the exit code
/// from a single list.
pub enum EvalOutcome {
    /// The profile ran every case; the results to render and gate.
    Done(Vec<EvalResult>),
    /// The profile failed; the error that stopped it, already carrying the
    /// number of the case that failed.
    Failed(anyhow::Error),
}

/// One miss in an eval report: the case index (1-based), its input, the
/// question, and the expected vs. got values (`<missing>` when the model
/// answered nothing).
#[derive(Debug, PartialEq, Serialize)]
pub struct EvalMiss {
    /// The 1-based index of the case in the dataset (kept out of the JSON
    /// shape, which keys misses by input and question).
    #[serde(skip)]
    index: usize,
    pub input: String,
    pub question: String,
    pub expected: String,
    pub got: String,
}

/// The accuracy of one question over every case that expected it.
#[derive(Debug, PartialEq, Serialize)]
pub struct QuestionTally {
    pub question: String,
    pub correct: usize,
    pub total: usize,
    pub accuracy: f64,
}

/// The overall accuracy over every question of every case.
#[derive(Debug, PartialEq, Serialize)]
pub struct OverallTally {
    pub correct: usize,
    pub total: usize,
    pub accuracy: f64,
}

/// One row of a confusion matrix: an expected value and the count of every
/// column it was answered with.
#[derive(Debug, PartialEq, Serialize)]
pub struct ConfusionRow {
    pub label: String,
    pub counts: Vec<usize>,
}

/// The confusion matrix of one `choice` question: what was expected (rows)
/// against what came back (columns). Columns are the preset's options, then
/// unexpected answers in first-seen order — a labeled case that came back
/// empty is the unexpected answer `<missing>`, placed in that same order.
/// Rows are the expected values that appear, in option order and then
/// first-seen order.
#[derive(Debug, PartialEq, Serialize)]
pub struct ConfusionMatrix {
    pub question: String,
    pub columns: Vec<String>,
    pub rows: Vec<ConfusionRow>,
}

/// The mean absolute distance of a `score` question from its expected value,
/// over the labeled cases where both sides are numbers.
#[derive(Debug, PartialEq, Serialize)]
pub struct ScoreDistance {
    pub question: String,
    pub mean: f64,
    pub count: usize,
}

/// One calibration bucket: how many answers landed in a confidence range of
/// 0.1 width, and how many of them were correct.
#[derive(Debug, PartialEq, Serialize)]
pub struct CalibrationBucket {
    pub min: f64,
    pub max: f64,
    pub count: usize,
    pub correct: usize,
    pub accuracy: f64,
}

/// Everything an eval report computes over the results: the tallies, the
/// misses, and the extra metrics (confusion matrices, score distances,
/// calibration buckets).
#[derive(Debug)]
pub struct EvalMetrics {
    pub inputs: usize,
    pub answers: usize,
    pub questions: Vec<QuestionTally>,
    pub misses: Vec<EvalMiss>,
    pub confusion: Vec<ConfusionMatrix>,
    pub score_distances: Vec<ScoreDistance>,
    pub calibration: Vec<CalibrationBucket>,
    pub overall: OverallTally,
}

/// Compute every metric of an eval report: per-question and overall
/// accuracy, the misses, one confusion matrix per `choice` question the
/// dataset has expected answers for, the mean distance of each `score`
/// question from its expected value, and calibration buckets (accuracy per
/// 0.1-wide confidence range, over the expected answers that carry a
/// confidence). `noul` questions carry a confidence but get no confusion
/// matrix: a verdict has only two values, and the tallies already say how
/// many were right.
pub fn eval_metrics(results: &[EvalResult], preset: &Preset) -> EvalMetrics {
    let levels = score_levels(preset);
    let (questions, misses) = tally_eval(results, &levels);
    let total: usize = questions.iter().map(|(_, _, t)| *t).sum();
    let correct: usize = questions.iter().map(|(_, c, _)| *c).sum();

    // Every labeled case, as (question id, expected, answer) triples in case
    // order. The confusion and score metrics work on these; calibration
    // skips the answers without a confidence.
    let null = Value::Null;
    let labeled: Vec<(&str, &Value, &Value)> = results
        .iter()
        .flat_map(|r| {
            r.expected
                .iter()
                .map(|(q, want)| (q.as_str(), want, r.answers.get(q).unwrap_or(&null)))
        })
        .collect();

    let mut confusion = Vec::new();
    let mut score_distances = Vec::new();
    for (id, def) in &preset.questions {
        let entries: Vec<(&Value, &Value)> = labeled
            .iter()
            .filter(|(q, ..)| *q == id)
            .map(|(_, want, answer)| (*want, *answer))
            .collect();
        if entries.is_empty() {
            continue;
        }
        match def.kind {
            QuestionType::Choice => {
                if let Some(matrix) = build_confusion(id, &def.options, &entries) {
                    confusion.push(matrix);
                }
            }
            QuestionType::Score => {
                if let Some(distance) = build_score_distance(id, &entries) {
                    score_distances.push(distance);
                }
            }
            QuestionType::Noul => {}
        }
    }

    // Calibration: the confidence-bearing answers over the labeled cases, in
    // ten buckets of 0.1. A confidence outside 0..1 is clamped into the end
    // buckets rather than dropped, so a broken model answer still counts.
    let mut buckets = [(0usize, 0usize); 10];
    for (_, want, answer) in &labeled {
        let conf = match answer_confidence(answer) {
            Some(c) if c.is_finite() => c,
            _ => continue,
        };
        let index = (conf.clamp(0.0, 1.0) * 10.0).floor() as usize;
        let bucket = &mut buckets[index.min(9)];
        bucket.0 += 1;
        if answer_matches(answer, want) {
            bucket.1 += 1;
        }
    }
    let calibration: Vec<CalibrationBucket> = buckets
        .iter()
        .enumerate()
        .filter(|(_, (count, _))| *count > 0)
        .map(|(i, (count, correct))| CalibrationBucket {
            min: i as f64 / 10.0,
            max: (i + 1) as f64 / 10.0,
            count: *count,
            correct: *correct,
            accuracy: accuracy_ratio(*correct, *count),
        })
        .collect();

    EvalMetrics {
        inputs: results.len(),
        answers: total,
        questions: questions
            .iter()
            .map(|(q, c, t)| QuestionTally {
                question: q.clone(),
                correct: *c,
                total: *t,
                accuracy: accuracy_ratio(*c, *t),
            })
            .collect(),
        misses,
        confusion,
        score_distances,
        calibration,
        overall: OverallTally {
            correct,
            total,
            accuracy: accuracy_ratio(correct, total),
        },
    }
}

/// Build the confusion matrix of one `choice` question from the (expected,
/// answer) pairs of the labeled cases. Cases whose expected value is unusable
/// are left out here, though the tallies still count them as misses, so the
/// two totals can differ. `None` when no case is left.
fn build_confusion(
    question: &str,
    options: &[String],
    entries: &[(&Value, &Value)],
) -> Option<ConfusionMatrix> {
    let mut columns: Vec<String> = options.to_vec();
    let mut column_index: BTreeMap<String, usize> = BTreeMap::new();
    for (i, col) in columns.iter().enumerate() {
        column_index.entry(col.clone()).or_insert(i);
    }
    let mut rows: Vec<String> = Vec::new();
    let mut row_index: BTreeMap<String, usize> = BTreeMap::new();
    // (option index or usize::MAX for an unexpected row, first-seen order)
    let mut row_order: Vec<(usize, usize)> = Vec::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (want, answer) in entries {
        let label = match expected_value(want) {
            Some(label) => label,
            None => continue,
        };
        let got = answer_value(answer).unwrap_or_else(|| "<missing>".to_string());
        let col = match column_index.get(&got) {
            Some(i) => *i,
            None => {
                columns.push(got.clone());
                column_index.insert(got, columns.len() - 1);
                columns.len() - 1
            }
        };
        let row = match row_index.get(&label) {
            Some(i) => *i,
            None => {
                let order_key = column_index.get(&label).copied().unwrap_or(usize::MAX);
                rows.push(label.clone());
                row_index.insert(label, rows.len() - 1);
                row_order.push((order_key, row_order.len()));
                rows.len() - 1
            }
        };
        pairs.push((row, col));
    }
    if rows.is_empty() {
        return None;
    }
    let mut counts: Vec<Vec<usize>> = rows.iter().map(|_| vec![0; columns.len()]).collect();
    for (row, col) in &pairs {
        counts[*row][*col] += 1;
    }
    // Rows in option order, then unexpected expected values in first-seen
    // order; a stable sort keeps the first-seen part in order.
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|i| row_order[*i]);
    let rows: Vec<ConfusionRow> = order
        .into_iter()
        .map(|i| ConfusionRow {
            label: rows[i].clone(),
            counts: counts[i].clone(),
        })
        .collect();
    Some(ConfusionMatrix {
        question: question.to_string(),
        columns,
        rows,
    })
}

/// The mean absolute distance of a `score` question from its expected value,
/// over the labeled cases where both sides are numbers (an expected value
/// like `"yes"` or a missing answer does not count). `None` when no case
/// qualifies.
fn build_score_distance(question: &str, entries: &[(&Value, &Value)]) -> Option<ScoreDistance> {
    let mut sum = 0.0;
    let mut count = 0;
    for (want, answer) in entries {
        let want = expected_value(want).and_then(|s| s.parse::<f64>().ok());
        let got = score_value(answer);
        if let (Some(want), Some(got)) = (want, got) {
            sum += (want - got).abs();
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        Some(ScoreDistance {
            question: question.to_string(),
            mean: sum / count as f64,
            count,
        })
    }
}

/// Render the eval report: per-question accuracy over all cases, the
/// confusion matrix of every `choice` question, the mean distance of every
/// `score` question, calibration buckets, and the list of misses — or the
/// JSON object carrying the same data.
pub fn render_eval_report(
    results: &[EvalResult],
    preset: &Preset,
    as_json: bool,
    colors: ColorMode,
) -> String {
    let metrics = eval_metrics(results, preset);
    if as_json {
        eval_report_json(&metrics)
    } else {
        render_eval_text(&metrics, colors)
    }
}

/// The JSON form of the eval metrics: the shape [`render_eval_report`] has
/// always produced, plus `confusion`, `score_distance` and `calibration`
/// (empty arrays when a metric has nothing to show).
fn eval_report_json(metrics: &EvalMetrics) -> String {
    serde_json::to_string_pretty(&eval_report_json_value(metrics)).unwrap_or_default()
}

/// The JSON metrics as a value, for nesting inside a bigger document (the
/// profile comparison).
fn eval_report_json_value(metrics: &EvalMetrics) -> Value {
    json!({
        "inputs": metrics.inputs,
        "answers": metrics.answers,
        "questions": metrics.questions,
        "misses": metrics.misses,
        "confusion": metrics.confusion,
        "score_distance": metrics.score_distances,
        "calibration": metrics.calibration,
        "overall": metrics.overall,
    })
}

/// The text form of the eval metrics: the header, per-question accuracy, the
/// confusion matrices, the score distances, the calibration buckets, and the
/// misses (or `all answers match`).
fn render_eval_text(metrics: &EvalMetrics, colors: ColorMode) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{}\n",
        colors.bold(&format!(
            "eval: {} inputs, {} answers",
            metrics.inputs, metrics.answers
        ))
    ));
    for q in &metrics.questions {
        let pct = format!("{:.1}%", q.accuracy * 100.0);
        out.push_str(&format!(
            "  {:12}  {}/{}  {}\n",
            q.question,
            q.correct,
            q.total,
            paint_accuracy(colors, &pct, q.accuracy)
        ));
    }
    for matrix in &metrics.confusion {
        out.push_str(&render_confusion(matrix, colors));
    }
    if !metrics.score_distances.is_empty() {
        out.push_str(&colors.bold("score distance:\n"));
        for d in &metrics.score_distances {
            out.push_str(&format!(
                "  {:12}  {:.2} over {} answers\n",
                d.question, d.mean, d.count
            ));
        }
    }
    if !metrics.calibration.is_empty() {
        out.push_str(&colors.bold("calibration:\n"));
        for b in &metrics.calibration {
            let pct = format!("{:.1}%", b.accuracy * 100.0);
            out.push_str(&format!(
                "  {:.1}-{:.1}:  {}/{} correct ({})\n",
                b.min,
                b.max,
                b.correct,
                b.count,
                paint_accuracy(colors, &pct, b.accuracy)
            ));
        }
    }
    if metrics.misses.is_empty() {
        // No misses — but there may be nothing to match: a dataset where no
        // case carries an expected answer. Say so instead of claiming every
        // answer matched.
        if metrics.overall.total == 0 {
            out.push_str("no expected answers\n");
        } else {
            out.push_str("all answers match\n");
        }
        return out;
    }
    out.push_str(&colors.bold("misses:\n"));
    let mut last_index: Option<usize> = None;
    for miss in &metrics.misses {
        if last_index != Some(miss.index) {
            out.push_str(&format!("  [{}] {:?}\n", miss.index, miss.input));
            last_index = Some(miss.index);
        }
        out.push_str(&format!(
            "      {}: expected {}, got {}\n",
            miss.question,
            miss.expected,
            colors.red(&miss.got)
        ));
    }
    out
}

/// Render one confusion matrix: the columns right-aligned over a label
/// column wide enough for the longest label, one row per expected value.
fn render_confusion(matrix: &ConfusionMatrix, colors: ColorMode) -> String {
    let width = matrix
        .columns
        .iter()
        .map(|c| c.len())
        .chain(matrix.rows.iter().map(|r| r.label.len()))
        .max()
        .unwrap_or(1)
        .max(1)
        + 2;
    let mut out = String::new();
    out.push_str(&colors.bold(&format!("confusion: {}\n", matrix.question)));
    // Reserve the label column's width so every header column sits directly
    // above the counts it labels, not shifted into the label column.
    out.push_str(&" ".repeat(2 + width));
    for col in &matrix.columns {
        out.push_str(&format!("{:>width$}", col, width = width));
    }
    out.push('\n');
    for row in &matrix.rows {
        out.push_str(&format!("  {:<width$}", row.label, width = width));
        for count in &row.counts {
            out.push_str(&format!("{:>width$}", count, width = width));
        }
        out.push('\n');
    }
    out
}

/// Render an eval comparison across profiles: each profile that ran gets its
/// full report in its own block, then a summary line for every profile — the
/// overall accuracy of those that ran (`n/a` when the dataset carries no
/// expected answer), or `failed` for one that did not run. The caller reports
/// a failed profile's error on stderr; in JSON a failed profile becomes a
/// `{profile, model, error}` entry. JSON otherwise is an array of
/// `{profile, model, report}` objects.
pub fn render_eval_comparison(
    profiles: &[(String, String, EvalOutcome)],
    preset: &Preset,
    as_json: bool,
    colors: ColorMode,
) -> String {
    if as_json {
        let entries: Vec<Value> = profiles
            .iter()
            .map(|(profile, model, outcome)| match outcome {
                EvalOutcome::Done(results) => json!({
                    "profile": profile,
                    "model": model,
                    "report": eval_report_json_value(&eval_metrics(results, preset)),
                }),
                EvalOutcome::Failed(err) => json!({
                    "profile": profile,
                    "model": model,
                    "error": format!("{err:#}"),
                }),
            })
            .collect();
        return serde_json::to_string_pretty(&entries).unwrap_or_default();
    }
    // Text: every profile that ran gets a block. A failed profile is reported
    // to stderr by the caller, but still gets a `failed` line in the summary
    // so the summary does not silently drop it. A profile whose dataset has
    // no expected answer cannot be measured, shown as `n/a`.
    enum SummaryLine {
        Ran(f64, usize),
        Failed,
    }
    let mut out = String::new();
    let mut ran = 0;
    let mut summary: Vec<(String, SummaryLine)> = Vec::new();
    for (profile, model, outcome) in profiles {
        match outcome {
            EvalOutcome::Done(results) => {
                let metrics = eval_metrics(results, preset);
                if ran > 0 {
                    out.push('\n');
                }
                out.push_str(&format!(
                    "{}\n",
                    colors.bold(&format!("--- {profile} ({model}) ---"))
                ));
                out.push_str(&render_eval_text(&metrics, colors));
                ran += 1;
                summary.push((
                    profile.clone(),
                    SummaryLine::Ran(metrics.overall.accuracy, metrics.overall.total),
                ));
            }
            EvalOutcome::Failed(_) => summary.push((profile.clone(), SummaryLine::Failed)),
        }
    }
    if !summary.is_empty() {
        out.push_str(&colors.bold("summary:\n"));
        for (profile, line) in &summary {
            let rendered = match line {
                SummaryLine::Ran(_, 0) => "n/a".to_string(),
                SummaryLine::Ran(accuracy, _) => {
                    let pct = format!("{:.1}%", accuracy * 100.0);
                    paint_accuracy(colors, &pct, *accuracy)
                }
                SummaryLine::Failed => colors.red("failed").to_string(),
            };
            out.push_str(&format!("  {profile}: {}\n", rendered));
        }
    }
    out
}

/// Tally the eval results: per-question `(correct, total)` in question
/// order, plus the misses in case order.
fn tally_eval(
    results: &[EvalResult],
    levels: &BTreeMap<String, Vec<String>>,
) -> (Vec<(String, usize, usize)>, Vec<EvalMiss>) {
    let mut per_question: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut misses = Vec::new();
    for (i, r) in results.iter().enumerate() {
        for (q, want) in &r.expected {
            let entry = per_question.entry(q.clone()).or_insert((0, 0));
            entry.1 += 1;
            let answer = r.answers.get(q).unwrap_or(&Value::Null);
            if answer_matches(answer, want) {
                entry.0 += 1;
            } else {
                let qlevels = levels.get(q);
                misses.push(EvalMiss {
                    index: i + 1,
                    input: r.input.clone(),
                    question: q.clone(),
                    // An unusable expected value is shown as written, so the
                    // report points at the dataset instead of an empty word.
                    expected: prob_key_label(
                        qlevels,
                        &expected_value(want).unwrap_or_else(|| want.to_string()),
                    ),
                    got: prob_key_label(
                        qlevels,
                        &answer_value(answer).unwrap_or_else(|| "<missing>".to_string()),
                    ),
                });
            }
        }
    }
    let questions = per_question
        .into_iter()
        .map(|(q, (c, t))| (q, c, t))
        .collect();
    (questions, misses)
}

/// The accuracy ratio of `correct` out of `total` (0 when `total` is 0).
fn accuracy_ratio(correct: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        correct as f64 / total as f64
    }
}

/// Paint an accuracy percentage: green at 90% and up, yellow from 70%,
/// red below.
fn paint_accuracy(colors: ColorMode, text: &str, ratio: f64) -> String {
    if ratio >= 0.9 {
        colors.green(text)
    } else if ratio >= 0.7 {
        colors.yellow(text)
    } else {
        colors.red(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_url_credentials_replaces_the_password() {
        assert_eq!(
            mask_url_credentials("http://user:secret@a.example/v1"),
            "http://***@a.example/v1"
        );
    }

    #[test]
    fn mask_url_credentials_keeps_urls_without_credentials() {
        assert_eq!(
            mask_url_credentials("http://a.example/v1"),
            "http://a.example/v1"
        );
        assert_eq!(mask_url_credentials("a.example/v1"), "a.example/v1");
        assert_eq!(mask_url_credentials("not a url"), "not a url");
    }

    #[test]
    fn mask_url_credentials_masks_a_password_containing_an_at_sign() {
        // Only the last '@' separates credentials from the host, so a password
        // with '@' is masked whole.
        assert_eq!(
            mask_url_credentials("http://user:pa@ss@host.example/v1"),
            "http://***@host.example/v1"
        );
    }

    #[test]
    fn mask_url_credentials_keeps_query_and_fragment() {
        assert_eq!(
            mask_url_credentials("http://u:p@host.example/v1?x=1#frag"),
            "http://***@host.example/v1?x=1#frag"
        );
    }

    #[test]
    fn mask_url_credentials_masks_an_empty_password() {
        assert_eq!(
            mask_url_credentials("http://user:@host.example"),
            "http://***@host.example"
        );
    }

    #[test]
    fn mask_url_credentials_masks_a_malformed_password() {
        // An unencoded '/', '#' or '?' inside the password makes the URL
        // malformed, so the authority stops before the '@'. The credentials
        // still run up to the last '@' of the whole string.
        assert_eq!(
            mask_url_credentials("http://user:PW/x@127.0.0.1:1/v1/systemone"),
            "http://***@127.0.0.1:1/v1/systemone"
        );
        assert_eq!(
            mask_url_credentials("http://user:PW#x@host.example/v1"),
            "http://***@host.example/v1"
        );
        assert_eq!(
            mask_url_credentials("http://user:PW?x@host.example/v1"),
            "http://***@host.example/v1"
        );
    }

    #[test]
    fn mask_url_credentials_masks_a_credential_url_without_a_scheme() {
        // Without '://', everything up to the last '@' is masked from the
        // start of the string, so the password never surfaces.
        assert_eq!(
            mask_url_credentials("user:PW@host.example/v1"),
            "***@host.example/v1"
        );
    }

    fn question(kind: QuestionType, options: Vec<&str>) -> QuestionDef {
        question_with_criteria(kind, options, &[])
    }

    fn question_with_criteria(
        kind: QuestionType,
        options: Vec<&str>,
        criteria: &[(&str, &str)],
    ) -> QuestionDef {
        QuestionDef {
            kind,
            instructions: "Pick one.".to_string(),
            options: options.into_iter().map(String::from).collect(),
            criteria: criteria
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            levels: vec![],
        }
    }

    fn score_question_with_levels(levels: Vec<String>) -> QuestionDef {
        QuestionDef {
            kind: QuestionType::Score,
            instructions: "Rate it.".to_string(),
            options: vec![],
            criteria: BTreeMap::new(),
            levels,
        }
    }

    fn preset_of(questions: Vec<(&str, QuestionDef)>) -> Preset {
        Preset {
            questions: questions
                .into_iter()
                .map(|(id, q)| (id.to_string(), q))
                .collect(),
        }
    }

    /// A preset with no questions: the renderers resolve no score levels, so
    /// score answers fall back to their raw indices. Used by tests that pin
    /// the raw-number output.
    fn bare_preset() -> Preset {
        Preset {
            questions: BTreeMap::new(),
        }
    }

    /// A preset with one `severity` score question over five labelled levels,
    /// mirroring the shipped severity preset. Used by tests that pin the
    /// label-rendered output.
    fn severity_preset() -> Preset {
        preset_of(vec![(
            "severity",
            score_question_with_levels(vec![
                "Minor: cosmetic issue".to_string(),
                "Moderate: feature degraded".to_string(),
                "Serious: feature broken".to_string(),
                "Severe: major functionality impaired".to_string(),
                "Critical: blocking issue".to_string(),
            ]),
        )])
    }

    #[test]
    fn parse_preset_parses_questions() {
        let preset = parse_preset(
            r#"
[questions.department]
type = "choice"
instructions = "Who should handle this?"
options = ["billing", "technical", "sales"]

[questions.department.criteria]
billing = "billing issues"
technical = "technical issues"
sales = "sales issues"

[questions.needs_human]
type = "noul"
instructions = "A human must handle this."
"#,
        )
        .unwrap();

        assert_eq!(preset.questions.len(), 2);
        let dept = &preset.questions["department"];
        assert_eq!(dept.kind, QuestionType::Choice);
        assert_eq!(dept.options, vec!["billing", "technical", "sales"]);
        assert_eq!(dept.criteria["billing"], "billing issues");
        assert_eq!(preset.questions["needs_human"].kind, QuestionType::Noul);
    }

    #[test]
    fn parse_preset_rejects_empty() {
        assert!(parse_preset("# no questions here").is_err());
    }

    #[test]
    fn list_presets_finds_the_repo_presets() {
        let names = list_presets().unwrap();
        assert!(names.contains(&"triage".to_string()));
    }

    #[test]
    fn preset_dirs_follows_the_precedence_order() {
        let tmp =
            std::env::temp_dir().join(format!("rone-preset-dirs-order-{}", std::process::id()));
        let cwd = tmp.join("cwd/presets");
        let user = tmp.join("user/rone/presets");
        let exe = tmp.join("exe/presets");
        for dir in [&cwd, &user, &exe] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let resolved = preset_dirs_from(&cwd, Some(user.clone()), Some(exe.clone()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(resolved, vec![cwd, user, exe]);
    }

    #[test]
    fn preset_dirs_skips_missing_dirs() {
        let tmp =
            std::env::temp_dir().join(format!("rone-preset-dirs-skip-{}", std::process::id()));
        let user = tmp.join("user/rone/presets");
        std::fs::create_dir_all(&user).unwrap();
        let resolved = preset_dirs_from(
            &tmp.join("missing/presets"),
            Some(user.clone()),
            Some(tmp.join("missing/exe/presets")),
        );
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(resolved, vec![user]);
    }

    #[test]
    fn preset_dirs_deduplicates_identical_dirs() {
        let tmp =
            std::env::temp_dir().join(format!("rone-preset-dirs-dedup-{}", std::process::id()));
        let dir = tmp.join("presets");
        std::fs::create_dir_all(&dir).unwrap();
        let resolved = preset_dirs_from(&dir, Some(dir.clone()), Some(dir.clone()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(resolved, vec![dir]);
    }

    #[test]
    fn preset_dirs_is_empty_when_nothing_exists() {
        let tmp =
            std::env::temp_dir().join(format!("rone-preset-dirs-empty-{}", std::process::id()));
        let resolved = preset_dirs_from(&tmp.join("presets"), None, None);
        assert_eq!(resolved, Vec::<PathBuf>::new());
    }

    #[test]
    fn load_presets_merges_question_sets() {
        // `needs_human` is defined identically in triage and severity, so
        // it is deduplicated, not an error.
        let preset = load_presets(&["triage".to_string(), "severity".to_string()]).unwrap();
        let ids: Vec<&str> = preset.questions.keys().map(String::as_str).collect();
        assert_eq!(ids, vec!["department", "needs_human", "severity"]);
    }

    #[test]
    fn load_presets_single_name_is_the_preset_itself() {
        let merged = load_presets(&["triage".to_string()]).unwrap();
        let single = load_preset("triage").unwrap();
        assert_eq!(merged, single);
    }

    #[test]
    fn load_presets_rejects_conflicting_definitions() {
        // escalation defines needs_human with different instructions.
        let err = load_presets(&["triage".to_string(), "escalation".to_string()]).unwrap_err();
        assert!(err.to_string().contains("needs_human"));
        assert!(err.to_string().contains("escalation"));
    }

    #[test]
    fn load_presets_rejects_empty_list() {
        assert!(load_presets(&[]).is_err());
    }

    #[test]
    fn render_presets_lists_names_under_a_header() {
        let names = vec!["triage".to_string(), "severity".to_string()];
        let out = render_presets(&names, ColorMode::off());
        assert_eq!(
            out,
            "Presets (use --preset <name>):\n  triage\n  severity\n"
        );
    }

    #[test]
    fn render_presets_empty_list_is_header_only() {
        let out = render_presets(&[], ColorMode::off());
        assert_eq!(out, "Presets (use --preset <name>):\n");
    }

    #[test]
    fn render_presets_colored_mode_paints_ansi() {
        let names = vec!["triage".to_string()];
        assert!(render_presets(&names, ColorMode::on()).contains('\u{1b}'));
        assert!(!render_presets(&names, ColorMode::off()).contains('\u{1b}'));
    }

    #[test]
    fn validate_rejects_empty_choice() {
        let preset = preset_of(vec![("a", question(QuestionType::Choice, vec![]))]);
        assert!(validate(&preset).is_err());
    }

    #[test]
    fn validate_accepts_choice_with_options() {
        let preset = preset_of(vec![("a", question(QuestionType::Choice, vec!["x", "y"]))]);
        assert!(validate(&preset).is_ok());
    }

    #[test]
    fn validate_ignores_options_for_noul() {
        let preset = preset_of(vec![("a", question(QuestionType::Noul, vec![]))]);
        assert!(validate(&preset).is_ok());
    }

    #[test]
    fn validate_rejects_criteria_for_unknown_option() {
        let q = question_with_criteria(QuestionType::Choice, vec!["x"], &[("y", "nope")]);
        let preset = preset_of(vec![("a", q)]);
        assert!(validate(&preset).is_err());
    }

    #[test]
    fn validate_requires_two_to_ten_score_levels() {
        let mk =
            |n: usize| score_question_with_levels((0..n).map(|i| format!("level {i}")).collect());
        // The endpoint needs between 2 and 10 levels; outside, the request is
        // rejected before it is sent.
        assert!(validate(&preset_of(vec![("a", mk(0))])).is_err());
        assert!(validate(&preset_of(vec![("a", mk(1))])).is_err());
        assert!(validate(&preset_of(vec![("a", mk(2))])).is_ok());
        assert!(validate(&preset_of(vec![("a", mk(10))])).is_ok());
        assert!(validate(&preset_of(vec![("a", mk(11))])).is_err());
    }

    #[test]
    fn build_request_sends_model_state_and_questions() {
        let preset = preset_of(vec![
            (
                "department",
                question(QuestionType::Choice, vec!["billing", "technical"]),
            ),
            ("needs_human", question(QuestionType::Noul, vec![])),
        ]);

        let req = build_request("laya", "I was billed twice", &preset, &BTreeMap::new()).unwrap();
        assert_eq!(req["model"], "laya");
        assert_eq!(req["state"], "I was billed twice");

        let dept = &req["questions"]["department"];
        assert_eq!(dept["type"], "choice");
        assert_eq!(dept["instructions"], "Pick one.");
        // criteria is an object: option -> description
        assert_eq!(dept["criteria"]["billing"], "billing");
        assert_eq!(dept["criteria"]["technical"], "technical");
        assert!(req["questions"]["needs_human"].get("criteria").is_none());
    }

    #[test]
    fn build_request_uses_option_descriptions_when_present() {
        let preset = preset_of(vec![(
            "department",
            question_with_criteria(
                QuestionType::Choice,
                vec!["billing", "technical"],
                &[("billing", "billing issues")],
            ),
        )]);

        let req = build_request("laya", "I was billed twice", &preset, &BTreeMap::new()).unwrap();
        let dept = &req["questions"]["department"];
        // A described option uses its description...
        assert_eq!(dept["criteria"]["billing"], "billing issues");
        // ...an undescribed option falls back to its own name.
        assert_eq!(dept["criteria"]["technical"], "technical");
    }

    #[test]
    fn build_request_sends_score_criteria_as_array() {
        let q = score_question_with_levels(vec!["minor".into(), "critical".into()]);
        let preset = preset_of(vec![("severity", q)]);
        let req = build_request("laya", "text", &preset, &BTreeMap::new()).unwrap();
        // A score sends `criteria` as an ordered array of level descriptions,
        // low end first — not the option object a choice uses.
        assert_eq!(
            req["questions"]["severity"]["criteria"],
            json!(["minor", "critical"])
        );
    }

    #[test]
    fn read_state_prefers_text_and_trims() {
        assert_eq!(
            read_state(&Some("  hello ".to_string()), &None).unwrap(),
            "hello"
        );
    }

    #[test]
    fn read_state_reads_file() {
        let path = std::env::temp_dir().join(format!("rone-test-{}.txt", std::process::id()));
        std::fs::write(&path, "from file\n").unwrap();
        assert_eq!(read_state(&None, &Some(path.clone())).unwrap(), "from file");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_state_rejects_empty_input() {
        assert!(read_state(&Some("   ".to_string()), &None).is_err());
    }

    #[test]
    fn extract_answers_pulls_answers_map() {
        let response = json!({"answers": {"a": {"type": "noul", "noul": 0.5}}});
        let answers = extract_answers(&response);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers["a"]["noul"], 0.5);
    }

    #[test]
    fn extract_answers_empty_when_missing() {
        assert!(extract_answers(&json!({"ok": true})).is_empty());
    }

    #[test]
    fn render_answers_marks_chosen_option_sorted_by_probability() {
        let response = json!({
            "answers": {
                "department": {
                    "type": "choice",
                    "choice": "billing",
                    "probabilities": {"billing": 0.97, "technical": 0.02, "sales": 0.01}
                }
            }
        });
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &bare_preset(), false, ColorMode::off());
        assert!(out.contains("*billing"));
        assert!(out.contains("97.00%"));
        assert!(out.find("billing").unwrap() < out.find("technical").unwrap());
    }

    #[test]
    fn render_answers_shows_noul_verdict_and_confidence() {
        // noul 0.344 → a "no" verdict with 65.60% confidence, not the raw
        // 34.40% yes probability (issue #24).
        let response = json!({"answers": {"needs_human": {"type": "noul", "noul": 0.344}}});
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &bare_preset(), false, ColorMode::off());
        assert!(out.contains("no:"));
        assert!(out.contains("65.60%"));
    }

    #[test]
    fn render_answers_shows_confidence_line_for_choice() {
        let response = json!({
            "answers": {
                "department": {
                    "type": "choice",
                    "choice": "billing",
                    "confidence": 0.95,
                    "probabilities": {"billing": 0.95, "technical": 0.05}
                }
            }
        });
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &bare_preset(), false, ColorMode::off());
        assert!(out.contains("confidence: 95.00%"));
    }

    #[test]
    fn render_answers_shows_confidence_line_for_noul() {
        let response = json!({"answers": {"needs_human": {"type": "noul", "noul": 0.344}}});
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &bare_preset(), false, ColorMode::off());
        // Verdict confidence max(0.344, 1 - 0.344) = 0.656 (issue #24).
        assert!(out.contains("confidence: 65.60%"));
    }

    #[test]
    fn render_answers_score_has_no_confidence_line() {
        let response = json!({"answers": {"severity": {"type": "score", "score": 4}}});
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &severity_preset(), false, ColorMode::off());
        assert!(out.contains("score: Critical"));
        assert!(!out.contains("confidence:"));
    }

    #[test]
    fn render_answers_shows_score_value() {
        let response = json!({"answers": {"severity": {"type": "score", "score": 4}}});
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &bare_preset(), false, ColorMode::off());
        assert!(out.contains("severity:"));
        assert!(out.contains("score: 4"));
        // No raw JSON fallback.
        assert!(!out.contains('{'));
    }

    #[test]
    fn render_answers_labels_score_value_with_level_name() {
        let response = json!({"answers": {"severity": {"type": "score", "score": 4}}});
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &severity_preset(), false, ColorMode::off());
        // Index 4 renders as the level's label, not the raw index.
        assert!(out.contains("score: Critical"));
        assert!(!out.contains("score: 4"));
    }

    #[test]
    fn render_answers_labels_score_probability_keys() {
        let response = json!({
            "answers": {
                "severity": {"type": "score", "probabilities": {"0": 0.01, "4": 0.62}}
            }
        });
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &severity_preset(), false, ColorMode::off());
        // Numeric probability keys become their level labels.
        assert!(out.contains("Minor"));
        assert!(out.contains("Critical"));
        assert!(out.contains("62.00%"));
    }

    #[test]
    fn render_answers_labels_a_float_score_with_the_nearest_level() {
        // A raw model float is not a bare JSON dump: nearest level + raw value.
        let response = json!({"answers": {"severity": {"type": "score", "score": 1.5807}}});
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &severity_preset(), false, ColorMode::off());
        assert!(out.contains("score: Serious (1.58)"), "{out}");
        assert!(!out.contains('{'));
        // Without levels the raw value is shown.
        let out = render_answers(&answers, &bare_preset(), false, ColorMode::off());
        assert!(out.contains("score: 1.58"), "{out}");
        // Past the last level, the label stays on the last level.
        let preset = severity_preset();
        let levels = &preset.questions["severity"].levels;
        assert_eq!(score_text(Some(levels), 4.6), "Critical (4.60)");
    }

    #[test]
    fn render_answers_score_with_probabilities_marks_and_states_the_level() {
        let response = json!({
            "answers": {
                "severity": {
                    "type": "score",
                    "score": 3,
                    "probabilities": {"0": 0.1, "3": 0.7, "4": 0.2}
                }
            }
        });
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &severity_preset(), false, ColorMode::off());
        assert!(out.contains("*Severe"), "{out}");
        assert!(!out.contains("*Critical"));
        assert!(out.contains("score: Severe"), "{out}");
    }

    #[test]
    fn answer_value_rounds_a_float_score() {
        assert_eq!(
            answer_value(&json!({"type": "score", "score": 1.5807})),
            Some("2".to_string())
        );
        assert!(answer_matches(&json!({"score": 1.5807}), &json!(2)));
        assert_eq!(answer_value(&json!({"type": "score", "score": -1.0})), None);
    }

    #[test]
    fn preset_names_cannot_escape_the_preset_directories() {
        for name in ["", "../rone", "a/b", "a\\b", ".hidden"] {
            assert!(validate_preset_name(name).is_err(), "{name:?}");
            assert!(load_preset_with_source(name).is_err(), "{name:?}");
        }
        assert!(validate_preset_name("triage").is_ok());
        assert!(validate_preset_name("l'intent v2").is_ok());
    }

    #[test]
    fn find_preset_takes_the_first_directory_that_holds_the_name() {
        let tmp = std::env::temp_dir().join(format!("rone-find-preset-{}", std::process::id()));
        let (first, second) = (tmp.join("first"), tmp.join("second"));
        for dir in [&first, &second] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(second.join("a.toml"), "").unwrap();
        let chain = vec![first.clone(), second.clone()];
        assert_eq!(find_preset("a", &chain), Some(second.join("a.toml")));
        std::fs::write(first.join("a.toml"), "").unwrap();
        assert_eq!(find_preset("a", &chain), Some(first.join("a.toml")));
        assert_eq!(find_preset("ghost", &chain), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn render_eval_report_labels_score_misses() {
        let results = vec![EvalResult {
            input: "outage".to_string(),
            expected: BTreeMap::from([("severity".to_string(), json!(4))]),
            answers: BTreeMap::from([(
                "severity".to_string(),
                json!({"type": "score", "score": 2}),
            )]),
        }];
        let out = render_eval_report(&results, &severity_preset(), false, ColorMode::off());
        // The expected and got indices render as level labels, not raw numbers.
        assert!(out.contains("expected Critical"));
        assert!(out.contains("got Serious"));
    }

    #[test]
    fn render_answers_colored_mode_paints_ansi() {
        let response = json!({
            "answers": {
                "department": {
                    "type": "choice",
                    "choice": "billing",
                    "probabilities": {"billing": 0.97, "technical": 0.03}
                },
                "needs_human": {"type": "noul", "noul": 0.344},
                "severity": {"type": "score", "score": 4}
            }
        });
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &bare_preset(), false, ColorMode::on());
        // The question id is bold.
        assert!(out.contains("[1mdepartment"));
        // The chosen option is green.
        assert!(out.contains("[32m*billing"));
        // A low noul (< 0.5) is green; the painted value is the verdict
        // confidence (65.60%), not the raw yes probability (issue #24).
        assert!(out.contains("[32m   65.60%"));
        // A score of 4 out of 5 (0.8) is red.
        assert!(out.contains("[31m4"));
    }

    #[test]
    fn render_answers_off_mode_has_no_ansi_escapes() {
        let response = json!({"answers": {"a": {"type": "noul", "noul": 0.5}}});
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &bare_preset(), false, ColorMode::off());
        assert!(!out.contains('\u{1b}'));
    }

    #[test]
    fn render_answers_json_mode_is_valid_json() {
        let response = json!({"answers": {"a": {"type": "noul", "noul": 0.5}}});
        let answers = extract_answers(&response);
        let out = render_answers(&answers, &bare_preset(), true, ColorMode::off());
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["a"]["noul"], 0.5);
    }

    #[test]
    fn answer_confidence_prefers_confidence_field() {
        let answer = json!({"choice": "billing", "confidence": 0.95, "noul": 0.1});
        assert_eq!(answer_confidence(&answer), Some(0.95));
    }

    #[test]
    fn answer_confidence_falls_back_to_noul() {
        // A confident "no" (p = 0.34) carries 0.66 verdict confidence
        // (issue #24); approximate compare to avoid float-equality traps.
        let answer = json!({"noul": 0.34});
        let conf = answer_confidence(&answer);
        assert!((conf.unwrap() - 0.66).abs() < 1e-9);
        // p >= 0.5 keeps its own value.
        let answer = json!({"noul": 0.76});
        assert_eq!(answer_confidence(&answer), Some(0.76));
    }

    #[test]
    fn answer_confidence_falls_back_to_prob() {
        let answer = json!({"prob": 0.7});
        assert_eq!(answer_confidence(&answer), Some(0.7));
    }

    #[test]
    fn answer_confidence_none_when_absent() {
        let answer = json!({"type": "choice"});
        assert_eq!(answer_confidence(&answer), None);
    }

    #[test]
    fn below_threshold_flags_low_and_missing_confidence() {
        let response = json!({
            "answers": {
                "high": {"choice": "a", "confidence": 0.95},
                "low": {"choice": "b", "confidence": 0.5},
                "noconf": {"type": "choice"}
            }
        });
        let answers = extract_answers(&response);
        let flagged = below_threshold(&answers, 0.9);
        let ids: Vec<&str> = flagged.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["low", "noconf"]);
    }

    #[test]
    fn below_threshold_skips_score_answers() {
        let response = json!({
            "answers": {
                "department": {"choice": "a", "confidence": 0.95},
                "severity": {"type": "score", "score": 5}
            }
        });
        let answers = extract_answers(&response);
        let flagged: Vec<String> = below_threshold(&answers, 0.9)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(
            flagged.is_empty(),
            "score answer is never flagged: {flagged:?}"
        );
    }

    #[test]
    fn below_threshold_accepts_all_above() {
        let response = json!({
            "answers": {
                "a": {"noul": 0.95},
                "b": {"prob": 1.0}
            }
        });
        let answers = extract_answers(&response);
        assert!(below_threshold(&answers, 0.9).is_empty());
    }

    #[test]
    fn parse_vars_parses_name_value_pairs() {
        let vars =
            parse_vars(&["dept=billing".to_string(), "note=two=equals".to_string()]).unwrap();
        assert_eq!(vars["dept"], "billing");
        // The split happens at the first `=`; the value may contain `=`.
        assert_eq!(vars["note"], "two=equals");
    }

    #[test]
    fn parse_vars_rejects_missing_equals() {
        assert!(parse_vars(&["billing".to_string()]).is_err());
    }

    #[test]
    fn parse_vars_rejects_empty_name() {
        assert!(parse_vars(&["=billing".to_string()]).is_err());
    }

    #[test]
    fn substitute_replaces_known_placeholders() {
        let vars = parse_vars(&["dept=billing".to_string()]).unwrap();
        assert_eq!(
            substitute("Route this to {{dept}}.", &vars).unwrap(),
            "Route this to billing."
        );
        // Text without placeholders is left untouched.
        assert_eq!(substitute("Plain text.", &vars).unwrap(), "Plain text.");
    }

    #[test]
    fn substitute_rejects_unknown_placeholder() {
        let vars = parse_vars(&["dept=billing".to_string()]).unwrap();
        assert!(substitute("Route to {{nope}}.", &vars).is_err());
    }

    #[test]
    fn build_request_substitutes_variables_in_instructions() {
        let preset = Preset {
            questions: BTreeMap::from([(
                "department".to_string(),
                QuestionDef {
                    kind: QuestionType::Choice,
                    instructions: "Route this to {{dept}}.".to_string(),
                    options: vec!["billing".to_string(), "technical".to_string()],
                    criteria: BTreeMap::new(),
                    levels: vec![],
                },
            )]),
        };
        let vars = parse_vars(&["dept=billing".to_string()]).unwrap();

        let req = build_request("laya", "I was billed twice", &preset, &vars).unwrap();
        assert_eq!(
            req["questions"]["department"]["instructions"],
            "Route this to billing."
        );
    }

    #[test]
    fn read_states_splits_lines_and_skips_blank() {
        let path = std::env::temp_dir().join(format!("rone-batch-{}.txt", std::process::id()));
        std::fs::write(&path, "first ticket\n\n  second ticket  \n\n").unwrap();
        let states = read_states(&Some(path.clone())).unwrap();
        assert_eq!(states, vec!["first ticket", "second ticket"]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_states_rejects_empty_input() {
        let path =
            std::env::temp_dir().join(format!("rone-batch-empty-{}.txt", std::process::id()));
        std::fs::write(&path, "   \n\n").unwrap();
        assert!(read_states(&Some(path.clone())).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn render_batch_text_has_numbered_blocks() {
        let answers = extract_answers(&json!({
            "answers": {
                "department": {
                    "type": "choice",
                    "choice": "billing",
                    "probabilities": {"billing": 0.97, "technical": 0.03}
                }
            }
        }));
        let results = vec![BatchEntry {
            index: 1,
            input: "I was billed twice".to_string(),
            answers,
            elapsed: Duration::from_millis(842),
            error: None,
        }];
        let out = render_batch(&results, &bare_preset(), false, ColorMode::off());
        assert!(out.starts_with("#1: I was billed twice\n"));
        assert!(out.contains("*billing"));
        assert!(out.contains("97.00%"));
        // The latency line sits under the answers.
        assert!(out.contains("elapsed: 842 ms"));
    }

    #[test]
    fn render_batch_json_is_array_of_input_answers() {
        let response = json!({"answers": {"a": {"noul": 0.5}}});
        let answers = extract_answers(&response);
        let results = vec![
            BatchEntry {
                index: 1,
                input: "first".to_string(),
                answers: answers.clone(),
                elapsed: Duration::from_millis(11),
                error: None,
            },
            BatchEntry {
                index: 2,
                input: "second".to_string(),
                answers,
                elapsed: Duration::from_millis(22),
                error: None,
            },
        ];
        let out = render_batch(&results, &bare_preset(), true, ColorMode::off());
        let parsed: Value = serde_json::from_str(&out).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["input"], "first");
        assert_eq!(arr[1]["input"], "second");
        assert_eq!(arr[0]["answers"]["a"]["noul"], 0.5);
    }

    #[test]
    fn render_batch_marks_failed_entries() {
        // Text mode: a failed block shows its error line instead of answers
        // and latency.
        let bad = BatchEntry {
            index: 1,
            input: "second".to_string(),
            answers: BTreeMap::new(),
            elapsed: Duration::ZERO,
            error: Some("boom".to_string()),
        };
        let text = render_batch(&[bad], &bare_preset(), false, ColorMode::off());
        assert_eq!(text, "#1: second\nerror: boom\n");

        // JSON mode: a failure becomes {"input", "error"} with no answers.
        let ok = BatchEntry {
            index: 1,
            input: "first".to_string(),
            answers: extract_answers(&json!({"answers": {"a": {"noul": 0.5}}})),
            elapsed: Duration::from_millis(11),
            error: None,
        };
        let bad = BatchEntry {
            index: 2,
            input: "second".to_string(),
            answers: BTreeMap::new(),
            elapsed: Duration::ZERO,
            error: Some("boom".to_string()),
        };
        let json_out = render_batch(&[ok, bad], &bare_preset(), true, ColorMode::off());
        let parsed: Value = serde_json::from_str(&json_out).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["input"], "first");
        assert_eq!(arr[0]["answers"]["a"]["noul"], 0.5);
        assert_eq!(arr[1]["input"], "second");
        assert_eq!(arr[1]["error"], "boom");
        assert!(
            arr[1].get("answers").is_none(),
            "a failed entry carries no answers"
        );
    }

    #[test]
    fn render_batch_keeps_original_numbers_for_a_partial_subset() {
        // A stop-mode run shows only the inputs obtained before a failure,
        // so the entries are a subset with gaps. Each block must still carry
        // the number the input was sent with, not its position in the subset.
        let answers = extract_answers(&json!({"answers": {"a": {"noul": 0.5}}}));
        let entries = vec![
            BatchEntry {
                index: 1,
                input: "first".to_string(),
                answers: answers.clone(),
                elapsed: Duration::from_millis(10),
                error: None,
            },
            BatchEntry {
                index: 4,
                input: "fourth".to_string(),
                answers,
                elapsed: Duration::from_millis(20),
                error: None,
            },
        ];
        let out = render_batch(&entries, &bare_preset(), false, ColorMode::off());
        assert!(
            out.contains("#1: first"),
            "the first block keeps number 1, got: {out}"
        );
        assert!(
            out.contains("#4: fourth"),
            "the second block keeps number 4, not 2, got: {out}"
        );
        assert!(
            !out.contains("#2:"),
            "no block is renumbered to 2, got: {out}"
        );
    }

    #[test]
    fn render_comparison_text_has_labeled_blocks() {
        let answers = extract_answers(&json!({
            "answers": {
                "department": {
                    "type": "choice",
                    "choice": "billing",
                    "probabilities": {"billing": 0.97, "technical": 0.03}
                }
            }
        }));
        let results = vec![
            (
                "laptop-a".to_string(),
                "laya".to_string(),
                answers.clone(),
                Duration::from_millis(842),
            ),
            (
                "gpu-b".to_string(),
                "laya".to_string(),
                answers,
                Duration::from_millis(900),
            ),
        ];
        let out = render_comparison(&results, &bare_preset(), false, ColorMode::off());
        assert!(out.contains("--- laptop-a (laya) ---"));
        assert!(out.contains("--- gpu-b (laya) ---"));
        // Each profile gets its own block of answers.
        assert_eq!(out.matches("*billing").count(), 2);
        // Each block carries its own latency line.
        assert_eq!(
            out.lines().filter(|l| l.starts_with("elapsed: ")).count(),
            2
        );
    }

    #[test]
    fn render_comparison_json_is_array_with_profile_and_model() {
        let answers = extract_answers(&json!({"answers": {"a": {"noul": 0.5}}}));
        let results = vec![
            (
                "p1".to_string(),
                "m1".to_string(),
                answers.clone(),
                Duration::from_millis(11),
            ),
            (
                "p2".to_string(),
                "m2".to_string(),
                answers,
                Duration::from_millis(22),
            ),
        ];
        let out = render_comparison(&results, &bare_preset(), true, ColorMode::off());
        let parsed: Value = serde_json::from_str(&out).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["profile"], "p1");
        assert_eq!(arr[0]["model"], "m1");
        assert_eq!(arr[0]["answers"]["a"]["noul"], 0.5);
        assert_eq!(arr[1]["profile"], "p2");
    }

    #[test]
    fn format_duration_uses_ms_below_one_second() {
        assert_eq!(format_duration(Duration::from_millis(842)), "842 ms");
        assert_eq!(format_duration(Duration::from_millis(999)), "999 ms");
    }

    #[test]
    fn format_duration_uses_seconds_from_one_second_up() {
        assert_eq!(format_duration(Duration::from_millis(1000)), "1.0 s");
        assert_eq!(format_duration(Duration::from_millis(1234)), "1.2 s");
    }

    #[test]
    fn render_latency_is_a_display_line() {
        assert_eq!(
            render_latency(Duration::from_millis(842)),
            "elapsed: 842 ms"
        );
    }

    #[test]
    fn model_list_parses_openai_envelope() {
        let raw = r#"{"object":"list","data":[
            {"id":"mock","object":"model"},
            {"id":"laya","name":"Laya 8B","description":"A decision model"}
        ]}"#;
        let list: ModelList = serde_json::from_str(raw).unwrap();
        assert_eq!(list.data.len(), 2);
        assert_eq!(list.data[1].name.as_deref(), Some("Laya 8B"));
        assert_eq!(list.data[0].name, None);
    }

    #[test]
    fn model_list_empty_data_is_valid() {
        let list: ModelList = serde_json::from_str(r#"{"object":"list","data":[]}"#).unwrap();
        assert!(list.data.is_empty());
    }

    #[test]
    fn render_models_one_line_per_model() {
        let models = vec![
            ModelInfo {
                id: "mock".into(),
                name: None,
                description: None,
            },
            ModelInfo {
                id: "laya".into(),
                name: Some("Laya 8B".into()),
                description: Some("A decision model".into()),
            },
        ];
        assert_eq!(
            render_models(&models, ColorMode::off()),
            "mock\nLaya 8B: A decision model\n"
        );
        let colored = render_models(&models, ColorMode::on());
        assert!(colored.contains("A decision model\n"));
        assert_ne!(colored, render_models(&models, ColorMode::off()));
    }

    #[test]
    fn parse_eval_cases_reads_input_and_expected() {
        let content = r#"[
            { "input": "I was billed twice",
              "expected": { "department": "billing", "needs_human": "yes" } },
            { "input": "The login page is down",
              "expected": { "department": "technical", "severity": 4 } }
        ]"#;
        let cases = parse_eval_cases(content).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].input, "I was billed twice");
        assert_eq!(cases[0].expected["department"], "billing");
        assert_eq!(cases[0].expected["needs_human"], "yes");
        assert_eq!(cases[1].expected["severity"], 4);
    }

    #[test]
    fn parse_eval_cases_empty_expected_is_fine() {
        let cases = parse_eval_cases(r#"[{ "input": "hello" }]"#).unwrap();
        assert!(cases[0].expected.is_empty());
    }

    #[test]
    fn parse_eval_cases_rejects_empty_array() {
        assert!(parse_eval_cases("[]").is_err());
    }

    #[test]
    fn parse_eval_cases_rejects_invalid_json() {
        assert!(parse_eval_cases("{ not json").is_err());
    }

    #[test]
    fn load_eval_cases_reads_a_file() {
        let path = std::env::temp_dir().join(format!("rone-eval-{}.json", std::process::id()));
        std::fs::write(&path, r#"[{ "input": "hello", "expected": { "a": "x" } }]"#).unwrap();
        let cases = load_eval_cases(&path).unwrap();
        assert_eq!(cases[0].input, "hello");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_eval_cases_reports_missing_file() {
        let path = std::env::temp_dir().join("rone-eval-missing.json");
        let err = load_eval_cases(&path).unwrap_err();
        assert!(err.to_string().contains("failed to read eval dataset"));
    }

    #[test]
    fn answer_value_choice_is_the_picked_option() {
        let answer = json!({"type": "choice", "choice": "billing", "confidence": 0.9});
        assert_eq!(answer_value(&answer), Some("billing".to_string()));
    }

    #[test]
    fn answer_value_noul_is_yes_no_at_half() {
        assert_eq!(
            answer_value(&json!({"type": "noul", "noul": 0.76})),
            Some("yes".to_string())
        );
        assert_eq!(
            answer_value(&json!({"type": "noul", "noul": 0.5})),
            Some("yes".to_string())
        );
        assert_eq!(
            answer_value(&json!({"type": "noul", "noul": 0.49})),
            Some("no".to_string())
        );
    }

    #[test]
    fn answer_value_score_is_the_number() {
        let answer = json!({"type": "score", "score": 4});
        assert_eq!(answer_value(&answer), Some("4".to_string()));
    }

    #[test]
    fn answer_value_none_when_no_known_field() {
        assert_eq!(answer_value(&json!({"type": "choice"})), None);
    }

    #[test]
    fn answer_matches_choice_and_noul() {
        assert!(answer_matches(
            &json!({"choice": "billing"}),
            &json!("billing")
        ));
        assert!(!answer_matches(
            &json!({"choice": "billing"}),
            &json!("sales")
        ));
        assert!(answer_matches(&json!({"noul": 0.8}), &json!("yes")));
        assert!(!answer_matches(&json!({"noul": 0.2}), &json!("yes")));
    }

    #[test]
    fn answer_matches_noul_against_a_boolean() {
        assert!(answer_matches(&json!({"noul": 0.2}), &json!(false)));
        assert!(answer_matches(&json!({"noul": 0.8}), &json!(true)));
        assert!(!answer_matches(&json!({"noul": 0.8}), &json!(false)));
    }

    #[test]
    fn render_eval_report_shows_an_unusable_expected_value_as_written() {
        let results = vec![EvalResult {
            input: "hello".to_string(),
            expected: BTreeMap::from([("a".to_string(), json!(["x"]))]),
            answers: BTreeMap::from([("a".to_string(), json!({"choice": "x"}))]),
        }];
        let report = render_eval_report(&results, &bare_preset(), false, ColorMode::off());
        assert!(report.contains("a: expected [\"x\"], got x"), "{report}");
    }

    #[test]
    fn parse_endpoint_response_reports_the_status_before_the_body() {
        let url = "http://x/v1/systemone";
        // A non-JSON error page keeps its status.
        let err = parse_endpoint_response(url, false, "401 Unauthorized", "<html>nope</html>")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "server returned 401 Unauthorized: <html>nope</html>");
        // A JSON error body is shown compact, an empty one is left out.
        let err = parse_endpoint_response(url, false, "422 X", "{ \"error\": \"bad\" }")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "server returned 422 X: {\"error\":\"bad\"}");
        let err = parse_endpoint_response(url, false, "502 Bad Gateway", "  ")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "server returned 502 Bad Gateway");
        // A long error page is cut short.
        let err = parse_endpoint_response(url, false, "500 X", &"a".repeat(1000))
            .unwrap_err()
            .to_string();
        assert!(err.chars().count() < 340 && err.ends_with('…'));
        // Success: the JSON body, or a parse error naming the URL.
        let ok = parse_endpoint_response(url, true, "200 OK", "{\"answers\":{}}").unwrap();
        assert!(ok["answers"].is_object());
        let err = parse_endpoint_response(url, true, "200 OK", "not json")
            .unwrap_err()
            .to_string();
        assert_eq!(err, format!("invalid JSON response from {url}"));
    }

    #[test]
    fn answer_matches_score_as_number() {
        assert!(answer_matches(&json!({"score": 4}), &json!(4)));
        assert!(!answer_matches(&json!({"score": 4}), &json!(3)));
    }

    #[test]
    fn answer_matches_false_when_answer_has_no_value() {
        assert!(!answer_matches(
            &json!({"type": "choice"}),
            &json!("billing")
        ));
    }

    /// One eval case with two matching answers and one with two misses.
    fn eval_results() -> Vec<EvalResult> {
        let case1 = EvalResult {
            input: "I was billed twice".to_string(),
            expected: serde_json::from_str(r#"{"department": "billing", "needs_human": "yes"}"#)
                .unwrap(),
            answers: serde_json::from_str(
                r#"{"department": {"choice": "billing"}, "needs_human": {"noul": 0.8}}"#,
            )
            .unwrap(),
        };
        let case2 = EvalResult {
            input: "My router keeps dropping".to_string(),
            expected: serde_json::from_str(r#"{"department": "technical", "severity": 4}"#)
                .unwrap(),
            answers: serde_json::from_str(
                r#"{"department": {"choice": "sales"}, "severity": {"score": 5}}"#,
            )
            .unwrap(),
        };
        vec![case1, case2]
    }

    /// One labeled case, built from JSON strings: the shape every eval test
    /// needs (input, expected map, answers map).
    fn case(input: &str, expected: &str, answers: &str) -> EvalResult {
        EvalResult {
            input: input.to_string(),
            expected: serde_json::from_str(expected).unwrap(),
            answers: serde_json::from_str(answers).unwrap(),
        }
    }

    #[test]
    fn render_eval_report_tallies_questions_and_misses() {
        let report = render_eval_report(&eval_results(), &bare_preset(), false, ColorMode::off());
        // Only the `noul` 0.8 answer carries a confidence, so calibration has
        // one bucket; the choice and score answers carry none.
        assert_eq!(
            report,
            "eval: 2 inputs, 4 answers\n  department    1/2  50.0%\n  needs_human   1/1  100.0%\n  severity      0/1  0.0%\ncalibration:\n  0.8-0.9:  1/1 correct (100.0%)\nmisses:\n  [2] \"My router keeps dropping\"\n      department: expected technical, got sales\n      severity: expected 4, got 5\n"
        );
    }

    #[test]
    fn eval_metrics_counts_confusion_rows_and_columns() {
        let preset = preset_of(vec![(
            "department",
            question(QuestionType::Choice, vec!["billing", "technical", "sales"]),
        )]);
        let results = vec![
            case(
                "one",
                r#"{"department": "billing"}"#,
                r#"{"department": {"choice": "billing"}}"#,
            ),
            case(
                "two",
                r#"{"department": "billing"}"#,
                r#"{"department": {"choice": "technical"}}"#,
            ),
            // No answer at all: the <missing> column.
            case("three", r#"{"department": "technical"}"#, r#"{}"#),
            // An answer outside the options: a first-seen column.
            case(
                "four",
                r#"{"department": "sales"}"#,
                r#"{"department": {"choice": "finance"}}"#,
            ),
            // An expected value outside the options: a row after the options.
            case(
                "five",
                r#"{"department": "finance"}"#,
                r#"{"department": {"choice": "billing"}}"#,
            ),
        ];
        let metrics = eval_metrics(&results, &preset);
        assert_eq!(metrics.confusion.len(), 1);
        let matrix = &metrics.confusion[0];
        assert_eq!(matrix.question, "department");
        // Options first, then <missing> and the unexpected answer in
        // first-seen order.
        assert_eq!(
            matrix.columns,
            vec!["billing", "technical", "sales", "<missing>", "finance"]
        );
        assert_eq!(
            matrix.rows,
            vec![
                ConfusionRow {
                    label: "billing".to_string(),
                    counts: vec![1, 1, 0, 0, 0],
                },
                ConfusionRow {
                    label: "technical".to_string(),
                    counts: vec![0, 0, 0, 1, 0],
                },
                ConfusionRow {
                    label: "sales".to_string(),
                    counts: vec![0, 0, 0, 0, 1],
                },
                // An expected value outside the options gets its own row,
                // after the options, in first-seen order.
                ConfusionRow {
                    label: "finance".to_string(),
                    counts: vec![1, 0, 0, 0, 0],
                },
            ]
        );
    }

    #[test]
    fn eval_metrics_measures_score_distance() {
        let preset = preset_of(vec![("severity", question(QuestionType::Score, vec![]))]);
        let results = vec![
            case("one", r#"{"severity": 4}"#, r#"{"severity": {"score": 5}}"#),
            case("two", r#"{"severity": 2}"#, r#"{"severity": {"score": 2}}"#),
            // An expected value that is not a number does not count.
            case(
                "three",
                r#"{"severity": "yes"}"#,
                r#"{"severity": {"score": 1}}"#,
            ),
        ];
        let metrics = eval_metrics(&results, &preset);
        assert_eq!(metrics.score_distances.len(), 1);
        assert_eq!(metrics.score_distances[0].question, "severity");
        assert_eq!(metrics.score_distances[0].count, 2);
        assert_eq!(metrics.score_distances[0].mean, 0.5);
    }

    #[test]
    fn eval_metrics_buckets_calibration_by_confidence() {
        let preset = preset_of(vec![
            (
                "department",
                question(QuestionType::Choice, vec!["billing", "technical"]),
            ),
            ("needs_human", question(QuestionType::Noul, vec![])),
        ]);
        let results = vec![
            // Confidence 0.0 in the first bucket; the noul verdict carries
            // max(p, 1 − p) = 0.8 and matches the expected `true`.
            case(
                "one",
                r#"{"department": "billing", "needs_human": true}"#,
                r#"{"department": {"choice": "billing", "confidence": 0.0}, "needs_human": {"noul": 0.8}}"#,
            ),
            // 0.55 in the 0.5-0.6 bucket, wrong.
            case(
                "two",
                r#"{"department": "billing"}"#,
                r#"{"department": {"choice": "technical", "confidence": 0.55}}"#,
            ),
            // 1.0 stays in the last bucket; a confidence above 1 is clamped
            // into it rather than dropped.
            case(
                "three",
                r#"{"department": "technical"}"#,
                r#"{"department": {"choice": "technical", "confidence": 1.0}}"#,
            ),
            case(
                "four",
                r#"{"department": "billing"}"#,
                r#"{"department": {"choice": "technical", "confidence": 1.7}}"#,
            ),
            // No expected value: never part of calibration.
            case(
                "five",
                r#"{}"#,
                r#"{"department": {"choice": "billing", "confidence": 0.9}}"#,
            ),
        ];
        let metrics = eval_metrics(&results, &preset);
        assert_eq!(
            metrics.calibration,
            vec![
                CalibrationBucket {
                    min: 0.0,
                    max: 0.1,
                    count: 1,
                    correct: 1,
                    accuracy: 1.0,
                },
                CalibrationBucket {
                    min: 0.5,
                    max: 0.6,
                    count: 1,
                    correct: 0,
                    accuracy: 0.0,
                },
                CalibrationBucket {
                    min: 0.8,
                    max: 0.9,
                    count: 1,
                    correct: 1,
                    accuracy: 1.0,
                },
                CalibrationBucket {
                    min: 0.9,
                    max: 1.0,
                    count: 2,
                    correct: 1,
                    accuracy: 0.5,
                },
            ]
        );
    }

    #[test]
    fn render_eval_report_pins_the_confusion_layout() {
        let preset = preset_of(vec![(
            "department",
            question(QuestionType::Choice, vec!["billing", "technical"]),
        )]);
        let results = vec![case(
            "one",
            r#"{"department": "billing"}"#,
            r#"{"department": {"choice": "technical"}}"#,
        )];
        let report = render_eval_report(&results, &preset, false, ColorMode::off());
        // Columns right-aligned over the widest label plus two spaces; the
        // header reserves the label column so each column sits over its counts.
        assert_eq!(
            report,
            "eval: 1 inputs, 1 answers\n  department    0/1  0.0%\nconfusion: department\n                 billing  technical\n  billing              0          1\nmisses:\n  [1] \"one\"\n      department: expected billing, got technical\n"
        );
    }

    #[test]
    fn render_eval_comparison_stacks_profiles_and_summarises() {
        let preset = preset_of(vec![(
            "department",
            question(QuestionType::Choice, vec!["billing", "technical"]),
        )]);
        let good = vec![case(
            "one",
            r#"{"department": "billing"}"#,
            r#"{"department": {"choice": "billing"}}"#,
        )];
        let mixed = vec![
            case(
                "one",
                r#"{"department": "billing"}"#,
                r#"{"department": {"choice": "billing"}}"#,
            ),
            case(
                "two",
                r#"{"department": "billing"}"#,
                r#"{"department": {"choice": "technical"}}"#,
            ),
        ];
        let profiles = vec![
            (
                "a".to_string(),
                "model-a".to_string(),
                EvalOutcome::Done(good),
            ),
            (
                "b".to_string(),
                "model-b".to_string(),
                EvalOutcome::Done(mixed),
            ),
        ];
        let text = render_eval_comparison(&profiles, &preset, false, ColorMode::off());
        assert!(text.contains("--- a (model-a) ---"), "{text}");
        assert!(text.contains("--- b (model-b) ---"), "{text}");
        assert!(text.contains("summary:"), "{text}");
        assert!(text.contains("  a: 100.0%"), "{text}");
        assert!(text.contains("  b: 50.0%"), "{text}");

        let json = render_eval_comparison(&profiles, &preset, true, ColorMode::off());
        let entries: Vec<Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["profile"], "a");
        assert_eq!(entries[0]["model"], "model-a");
        assert_eq!(entries[0]["report"]["overall"]["accuracy"], 1.0);
        assert_eq!(entries[1]["report"]["overall"]["accuracy"], 0.5);
        // Every report carries the new metrics.
        assert_eq!(
            entries[0]["report"]["confusion"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn render_eval_comparison_reports_a_failed_profile_as_an_error() {
        let preset = preset_of(vec![(
            "department",
            question(QuestionType::Choice, vec!["billing", "technical"]),
        )]);
        let good = vec![case(
            "one",
            r#"{"department": "billing"}"#,
            r#"{"department": {"choice": "billing"}}"#,
        )];
        let profiles = vec![
            (
                "a".to_string(),
                "model-a".to_string(),
                EvalOutcome::Done(good),
            ),
            (
                "b".to_string(),
                "model-b".to_string(),
                EvalOutcome::Failed(anyhow::anyhow!("case #1 failed: connection refused")),
            ),
        ];

        // Text: only the profile that ran gets a block; the failed one is
        // reported to stderr by the caller, but still appears in the summary
        // as `failed`, so the summary does not silently drop it.
        let text = render_eval_comparison(&profiles, &preset, false, ColorMode::off());
        assert!(text.contains("--- a (model-a) ---"), "{text}");
        assert!(!text.contains("--- b (model-b) ---"), "{text}");
        assert!(text.contains("summary:"), "{text}");
        assert!(text.contains("  a: 100.0%"), "{text}");
        assert!(text.contains("  b: failed"), "{text}");

        // JSON: the failed profile becomes a {profile, model, error} entry,
        // while the profile that ran keeps its report.
        let json = render_eval_comparison(&profiles, &preset, true, ColorMode::off());
        let entries: Vec<Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["profile"], "a");
        assert_eq!(entries[0]["report"]["overall"]["accuracy"], 1.0);
        assert_eq!(entries[1]["profile"], "b");
        assert_eq!(entries[1]["model"], "model-b");
        assert_eq!(entries[1]["error"], "case #1 failed: connection refused");
        assert!(
            entries[1].get("report").is_none(),
            "a failed profile has no report"
        );
    }

    #[test]
    fn render_eval_report_says_all_match_when_no_miss() {
        let results = vec![EvalResult {
            input: "I was billed twice".to_string(),
            expected: serde_json::from_str(r#"{"department": "billing"}"#).unwrap(),
            answers: serde_json::from_str(r#"{"department": {"choice": "billing"}}"#).unwrap(),
        }];
        let report = render_eval_report(&results, &bare_preset(), false, ColorMode::off());
        assert_eq!(
            report,
            "eval: 1 inputs, 1 answers\n  department    1/1  100.0%\nall answers match\n"
        );
    }

    #[test]
    fn render_eval_report_says_no_expected_answers_when_dataset_has_none() {
        // No case carries an expected answer, so there is nothing to match:
        // the report says so instead of claiming every answer matched.
        let results = vec![case(
            "one",
            r#"{}"#,
            r#"{"department": {"choice": "billing"}}"#,
        )];
        let report = render_eval_report(&results, &bare_preset(), false, ColorMode::off());
        assert_eq!(report, "eval: 1 inputs, 0 answers\nno expected answers\n");
    }

    #[test]
    fn render_eval_comparison_marks_a_profile_without_expected_answers_as_na() {
        let preset = preset_of(vec![(
            "department",
            question(QuestionType::Choice, vec!["billing", "technical"]),
        )]);
        let labeled = vec![case(
            "one",
            r#"{"department": "billing"}"#,
            r#"{"department": {"choice": "billing"}}"#,
        )];
        // A dataset where no case carries an expected answer: accuracy cannot
        // be measured, so the summary shows n/a rather than a misleading 0.
        let unlabeled = vec![case(
            "one",
            r#"{}"#,
            r#"{"department": {"choice": "billing"}}"#,
        )];
        let profiles = vec![
            (
                "a".to_string(),
                "model-a".to_string(),
                EvalOutcome::Done(labeled),
            ),
            (
                "b".to_string(),
                "model-b".to_string(),
                EvalOutcome::Done(unlabeled),
            ),
        ];

        let text = render_eval_comparison(&profiles, &preset, false, ColorMode::off());
        assert!(text.contains("  a: 100.0%"), "{text}");
        assert!(text.contains("  b: n/a"), "{text}");
        // The unlabeled profile's own report says there is nothing to match.
        assert!(text.contains("no expected answers"), "{text}");

        // JSON still reports both, with the unlabeled profile's total at 0.
        let json = render_eval_comparison(&profiles, &preset, true, ColorMode::off());
        let entries: Vec<Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["report"]["overall"]["total"], 1);
        assert_eq!(entries[1]["report"]["overall"]["total"], 0);
    }

    #[test]
    fn render_eval_report_marks_missing_answers() {
        let results = vec![EvalResult {
            input: "hello".to_string(),
            expected: serde_json::from_str(r#"{"a": "x"}"#).unwrap(),
            answers: BTreeMap::new(),
        }];
        let report = render_eval_report(&results, &bare_preset(), false, ColorMode::off());
        assert!(report.contains("a: expected x, got <missing>"));
    }

    #[test]
    fn render_eval_report_json_shape() {
        let report = render_eval_report(&eval_results(), &bare_preset(), true, ColorMode::off());
        let value: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(value["inputs"], 2);
        assert_eq!(value["answers"], 4);
        assert_eq!(value["overall"]["correct"], 2);
        assert_eq!(value["overall"]["total"], 4);
        assert_eq!(value["overall"]["accuracy"], 0.5);
        let questions: Vec<&Value> = value["questions"].as_array().unwrap().iter().collect();
        assert_eq!(questions[0]["question"], "department");
        assert_eq!(questions[0]["accuracy"], 0.5);
        assert_eq!(questions[1]["question"], "needs_human");
        assert_eq!(questions[1]["accuracy"], 1.0);
        assert_eq!(value["misses"].as_array().unwrap().len(), 2);
        assert_eq!(value["misses"][0]["question"], "department");
        assert_eq!(value["misses"][0]["expected"], "technical");
        assert_eq!(value["misses"][0]["got"], "sales");
        assert_eq!(value["misses"][1]["question"], "severity");
        assert_eq!(value["misses"][1]["expected"], "4");
        assert_eq!(value["misses"][1]["got"], "5");
        // The new metrics are always present, empty when nothing to show:
        // bare_preset has no questions, and only the noul 0.8 answer carries
        // a confidence.
        assert_eq!(value["confusion"].as_array().unwrap().len(), 0);
        assert_eq!(value["score_distance"].as_array().unwrap().len(), 0);
        let buckets = value["calibration"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["min"], 0.8);
        assert_eq!(buckets[0]["max"], 0.9);
        assert_eq!(buckets[0]["count"], 1);
        assert_eq!(buckets[0]["correct"], 1);
        assert_eq!(buckets[0]["accuracy"], 1.0);
    }

    #[test]
    fn render_eval_report_colors_the_accuracy() {
        let report = render_eval_report(&eval_results(), &bare_preset(), false, ColorMode::on());
        assert!(report.contains("\u{1b}[31m50.0%\u{1b}[0m"));
        assert!(report.contains("\u{1b}[32m100.0%\u{1b}[0m"));
        assert!(report.contains("\u{1b}[1mmisses:"));
    }

    #[test]
    fn is_up_to_date_compares_versions_numerically() {
        // Same version, with or without the tag's leading `v`.
        assert!(is_up_to_date("0.2.1", "v0.2.1"));
        assert!(is_up_to_date("0.2.1", "0.2.1"));
        // An older build needs the upgrade.
        assert!(!is_up_to_date("0.2.0", "v0.2.1"));
        assert!(!is_up_to_date("0.9.0", "v0.10.0"));
        // A build ahead of the last release is never downgraded.
        assert!(is_up_to_date("0.2.2", "v0.2.1"));
        assert!(is_up_to_date("0.10.0", "v0.9.9"));
        // Anything that is not a plain x.y.z only matches exactly.
        assert!(is_up_to_date("0.3.0-rc1", "v0.3.0-rc1"));
        assert!(!is_up_to_date("0.3.0-rc1", "v0.2.0"));
    }

    #[test]
    fn load_preset_list_merges_a_comma_separated_list() {
        let merged = load_preset_list(" triage , severity ").unwrap();
        let ids: Vec<&str> = merged.questions.keys().map(String::as_str).collect();
        assert_eq!(ids, vec!["department", "needs_human", "severity"]);
        assert_eq!(
            load_preset_list("triage").unwrap(),
            load_preset("triage").unwrap()
        );
        assert!(load_preset_list(" , ").is_err());
    }

    #[test]
    fn score_colour_follows_the_question_scale() {
        // Top of a 2-level scale is red, bottom green — not both "green
        // because far from 5".
        let two = preset_of(vec![(
            "flag",
            score_question_with_levels(vec!["Low".into(), "High".into()]),
        )]);
        let render = |score: u64| {
            let answers = extract_answers(&json!({"answers": {"flag": {"score": score}}}));
            render_answers(&answers, &two, false, ColorMode::on())
        };
        assert!(render(1).contains("[31mHigh"), "{}", render(1));
        assert!(render(0).contains("[32mLow"), "{}", render(0));
    }
}
