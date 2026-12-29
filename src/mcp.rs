//! MCP (Model Context Protocol) server: expose the Rone presets as MCP tools,
//! so an AI agent can call `list_presets`, `list_profiles`, `ask` and `batch`.
//!
//! Two transports share the same JSON-RPC 2.0 handling ([`handle`]):
//! - **stdio** — `rone mcp`: one message per line on stdin/stdout. All logs go
//!   to stderr so they never break the stdout protocol.
//! - **Streamable HTTP** — `rone serve`: `POST /mcp` answers each request with
//!   `application/json` (see `serve.rs`). The stdio transport is unchanged.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::client::{RunAllOpts, RunSlot, run_all, run_preset};
use rone::config::{Config, profile_from_env, render_profiles, resolve_target, single_profile};
use rone::{
    BatchEntry, Preset, color::ColorMode, list_presets, load_preset_list, render_answers,
    render_batch, validate,
};

/// Protocol versions this server understands, newest first.
const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// Version we report when the client asks for one we do not support.
const PROTOCOL_VERSION: &str = "2025-06-18";

/// The text an MCP tool produced, plus whether it should be flagged as an error.
struct ToolOutcome {
    text: String,
    /// `true` when the call failed, or when at least one answer is below the
    /// confidence threshold.
    below: bool,
    /// Text returned as a second content block, after `text`. Carries the
    /// below-threshold warnings in JSON mode, so `text` stays valid JSON.
    notes: Option<String>,
}

impl ToolOutcome {
    /// A failed call: the message, flagged as an error.
    fn error(text: String) -> Self {
        ToolOutcome {
            text,
            below: true,
            notes: None,
        }
    }
}

/// Attach below-threshold warnings to a rendered result: prepended in text
/// mode, a separate content block in JSON mode (the JSON must stay parseable).
fn with_warnings(text: String, warnings: String, as_json: bool) -> ToolOutcome {
    if warnings.is_empty() {
        return ToolOutcome {
            text,
            below: false,
            notes: None,
        };
    }
    if as_json {
        ToolOutcome {
            text,
            below: true,
            notes: Some(warnings),
        }
    } else {
        ToolOutcome {
            text: format!("{warnings}{text}"),
            below: true,
            notes: None,
        }
    }
}

/// The request target of a tool call. A per-call `base_url` never receives
/// the profile's API key: the key belongs to the profile's own endpoint, and
/// an agent-supplied URL must not be able to collect it.
fn tool_target(config: Option<&Config>, common: &CommonArgs) -> Result<rone::config::Target> {
    let mut target = resolve_target(
        config,
        common.profile.as_deref(),
        common.base_url.as_deref(),
        common.model.as_deref(),
        common.min_confidence,
        None,
        None,
    )?;
    if common.base_url.is_some() {
        target.api_key = None;
    }
    Ok(target)
}

/// Run the MCP server loop: read one JSON-RPC message per line from stdin,
/// write the response (if any) to stdout. `config` is the parsed rone.toml
/// (when one was found), used for profile resolution on every call.
pub async fn run(config: Option<&Config>) -> Result<()> {
    eprintln!("rone: MCP server running on stdio");
    let mut reader = BufReader::new(std::io::stdin()).lines();
    let mut out = std::io::stdout();
    loop {
        match reader.next() {
            Some(Ok(line)) => {
                if let Some(resp) = handle(&line, config).await {
                    writeln!(out, "{resp}")?;
                    out.flush()?;
                }
            }
            Some(Err(e)) => return Err(e).context("reading stdin"),
            None => break,
        }
    }
    Ok(())
}

/// Handle one JSON-RPC message. Returns the response to send, or `None` for
/// notifications (which expect no response).
///
/// Shared by the stdio loop ([`run`]) and the HTTP endpoint in `serve.rs`, so
/// both transports answer identically.
pub(crate) async fn handle(msg: &str, config: Option<&Config>) -> Option<Value> {
    let value: Value = match serde_json::from_str(msg) {
        Ok(v) => v,
        Err(e) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {e}") },
            }));
        }
    };

    let method = value.get("method").and_then(Value::as_str).unwrap_or("");
    let id = value.get("id").cloned();
    let params = value.get("params").cloned().unwrap_or(Value::Null);

    // Notifications carry no `id` and expect no response.
    if value.get("id").is_none() {
        match method {
            "notifications/initialized" | "notifications/cancelled" => {}
            other => eprintln!("rone: ignoring unknown notification '{other}'"),
        }
        return None;
    }

    let result: Result<Value, (i64, String)> = match method {
        "initialize" => Ok(initialize_result(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list()),
        "tools/call" => Ok(call_tool(&params, config).await),
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }),
    })
}

/// The `initialize` result: echo the client's protocol version if we support
/// it, otherwise fall back to the newest one we do.
fn initialize_result(params: &Value) -> Value {
    let client_version = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    let protocol_version = if SUPPORTED_VERSIONS.contains(&client_version) {
        client_version.to_string()
    } else {
        PROTOCOL_VERSION.to_string()
    };
    json!({
        "protocolVersion": protocol_version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "rone", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "Rone: call System One decision models. Use list_presets to \
         discover the available presets and list_profiles for the configured endpoints; \
         then ask (one state) or batch (many states) a preset, optionally with a \
         profile."
    })
}

/// The `tools/list` result.
fn tools_list() -> Value {
    let common = json!({
        "vars": {
            "type": "object",
            "description": "Variables substituted into instructions as {{name}}."
        },
        "min_confidence": {
            "type": "number",
            "minimum": 0.0,
            "maximum": 1.0,
            "description": "Only accept answers with at least this much confidence."
        },
        "model": {
            "type": "string",
            "description": "Model name sent in the request; overrides the profile's model."
        },
        "base_url": {
            "type": "string",
            "description": "Base URL of the /v1/systemone-compatible endpoint; overrides the profile's base_url. The profile's api_key is not sent to an overridden base_url."
        },
        "profile": {
            "type": "string",
            "description": "Profile name from rone.toml; sets base_url, model, min_confidence, api_key and timeout."
        },
        "json": {
            "type": "boolean",
            "description": "Return machine-readable JSON instead of a table."
        }
    });
    json!({
        "tools": [
            {
                "name": "list_presets",
                "description": "List the preset names available in presets/.",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "list_profiles",
                "description": "List the profiles defined in the config file (rone.toml).",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "ask",
                "description": "Ask a System One model using a preset, for a single state.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "preset": { "type": "string", "description": "Preset name (presets/<name>.toml), or a comma-separated list of names merged into one request." },
                        "state": { "type": "string", "description": "The input text to analyze." },
                        "vars": common["vars"],
                        "min_confidence": common["min_confidence"],
                        "model": common["model"],
                        "base_url": common["base_url"],
                        "profile": common["profile"],
                        "json": common["json"]
                    },
                    "required": ["preset", "state"]
                }
            },
            {
                "name": "batch",
                "description": "Ask a System One model over many states (one state per line).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "preset": { "type": "string", "description": "Preset name (presets/<name>.toml), or a comma-separated list of names merged into one request." },
                        "states": {
                            "type": ["array", "string"],
                            "description": "Array of states, or a multi-line string with one state per line."
                        },
                        "vars": common["vars"],
                        "min_confidence": common["min_confidence"],
                        "model": common["model"],
                        "base_url": common["base_url"],
                        "profile": common["profile"],
                        "json": common["json"],
                        "concurrency": { "type": "integer", "minimum": 1, "description": "At most this many requests in flight at once; 1 (the default) runs them one after another. Requests still start in input order." },
                        "retries": { "type": "integer", "minimum": 0, "description": "Extra attempts per input for retryable failures (network errors, HTTP 429 and 5xx); 0 by default." },
                        "continue_on_error": { "type": "boolean", "description": "Keep going after a failed input and report it as an error block; by default the batch stops at the first failure." }
                    },
                    "required": ["preset", "states"]
                }
            }
        ]
    })
}

/// Dispatch a `tools/call` request to the named tool.
async fn call_tool(params: &Value, config: Option<&Config>) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or(Value::Object(Default::default()));
    let outcome = match name {
        "list_presets" => run_list_presets(&args).await,
        "list_profiles" => run_list_profiles(config),
        "ask" => run_ask(&args, config).await,
        "batch" => run_batch(&args, config).await,
        other => ToolOutcome::error(format!("unknown tool '{other}'")),
    };
    tool_result(outcome)
}

/// Wrap a tool outcome in the MCP `tools/call` result shape.
fn tool_result(outcome: ToolOutcome) -> Value {
    let mut content = vec![json!({ "type": "text", "text": outcome.text })];
    if let Some(notes) = outcome.notes {
        content.push(json!({ "type": "text", "text": notes }));
    }
    json!({
        "content": content,
        "isError": outcome.below
    })
}

/// `list_presets`: no arguments, returns one preset name per line.
async fn run_list_presets(_args: &Value) -> ToolOutcome {
    match list_presets() {
        Ok(names) => ToolOutcome {
            text: names.join("\n"),
            below: false,
            notes: None,
        },
        Err(e) => ToolOutcome::error(format!("Error: {e:#}")),
    }
}

/// `list_profiles`: returns the profiles of the config file, or a clear
/// error when no config file was found.
fn run_list_profiles(config: Option<&Config>) -> ToolOutcome {
    match config {
        Some(cfg) => ToolOutcome {
            text: render_profiles(cfg, ColorMode::off()),
            below: false,
            notes: None,
        },
        None => ToolOutcome::error(
            "no config file found (looked for rone.toml and ~/.config/rone/rone.toml)".to_string(),
        ),
    }
}

/// `ask`: run one state through a preset.
async fn run_ask(args: &Value, config: Option<&Config>) -> ToolOutcome {
    match ask_inner(args, config).await {
        Ok(outcome) => outcome,
        Err(e) => ToolOutcome::error(format!("Error: {e:#}")),
    }
}

async fn ask_inner(args: &Value, config: Option<&Config>) -> Result<ToolOutcome> {
    let preset_name = arg_str(args, "preset")?;
    let state = arg_str(args, "state")?;
    let common = common_args(args)?;
    let vars = arg_vars(args)?;

    // Resolve the target before loading the preset so an unknown profile
    // fails fast without any network access.
    let target = tool_target(config, &common)?;

    let preset = load_preset_list(&preset_name)?;
    validate(&preset)?;
    let run = run_preset(&target, &state, &preset, &vars).await?;

    let text = render_answers(&run.answers, &preset, common.as_json, ColorMode::off());
    let mut warnings = String::new();
    if let Some(min) = target.min_confidence {
        for (id, conf) in &run.below {
            match conf {
                Some(c) => warnings.push_str(&format!(
                    "warning: answer '{id}': confidence {c:.2} is below threshold {min:.2}\n"
                )),
                None => warnings.push_str(&format!(
                    "warning: answer '{id}': no confidence reported, threshold is {min:.2}\n"
                )),
            }
        }
    }
    Ok(with_warnings(text, warnings, common.as_json))
}

/// `batch`: run many states through a preset.
async fn run_batch(args: &Value, config: Option<&Config>) -> ToolOutcome {
    match batch_inner(args, config).await {
        Ok(outcome) => outcome,
        Err(e) => ToolOutcome::error(format!("Error: {e:#}")),
    }
}

async fn batch_inner(args: &Value, config: Option<&Config>) -> Result<ToolOutcome> {
    let preset_name = arg_str(args, "preset")?;
    let states = arg_states(args)?;
    let common = common_args(args)?;
    let vars = arg_vars(args)?;
    let concurrency = arg_concurrency(args)?;
    let retries = arg_retries(args)?;
    let continue_on_error = arg_continue_on_error(args);

    // Resolve the target before loading the preset so an unknown profile
    // fails fast without any network access.
    let target = tool_target(config, &common)?;

    let preset = load_preset_list(&preset_name)?;
    validate(&preset)?;

    // One slot per input, in input order whatever the completion order.
    // Without continue_on_error the first failure stops the run and the
    // inputs behind it come back NotSent. A build error (unknown variable)
    // propagates bare: it does not depend on the input.
    let slots = run_all(
        &target,
        &states,
        &preset,
        &vars,
        &RunAllOpts {
            concurrency,
            retries,
            stop_on_error: !continue_on_error,
        },
    )
    .await?;

    let mut entries: Vec<BatchEntry> = Vec::with_capacity(slots.len());
    let mut warnings = String::new();
    // The first failed input, if any: the run stops there unless
    // continue_on_error is set, but the answers already obtained are still
    // reported, followed by the error.
    let mut failure: Option<(usize, anyhow::Error)> = None;
    let mut not_sent = 0usize;
    for (i, slot) in slots.into_iter().enumerate() {
        match slot {
            RunSlot::Done(run) => {
                if let Some(min) = target.min_confidence {
                    for (id, conf) in &run.below {
                        match conf {
                            Some(c) => warnings.push_str(&format!(
                                "warning: input #{}: answer '{id}': confidence {c:.2} is below threshold {min:.2}\n",
                                i + 1
                            )),
                            None => warnings.push_str(&format!(
                                "warning: input #{}: answer '{id}': no confidence reported, threshold is {min:.2}\n",
                                i + 1
                            )),
                        }
                    }
                }
                entries.push(BatchEntry {
                    input: states[i].clone(),
                    answers: run.answers,
                    elapsed: run.elapsed,
                    error: None,
                });
            }
            RunSlot::Failed(err) => {
                let message = format!("{err:#}");
                if failure.is_none() {
                    failure = Some((i + 1, err));
                }
                entries.push(BatchEntry {
                    input: states[i].clone(),
                    answers: BTreeMap::new(),
                    elapsed: Duration::ZERO,
                    error: Some(message),
                });
            }
            RunSlot::NotSent => {
                not_sent += 1;
                entries.push(BatchEntry {
                    input: states[i].clone(),
                    answers: BTreeMap::new(),
                    elapsed: Duration::ZERO,
                    error: Some(
                        "not sent: an earlier input failed and the batch stopped".to_string(),
                    ),
                });
            }
        }
    }

    // The latency line is a CLI-only feature: in JSON mode the batch is
    // rendered through render_batch (the duration is ignored there), and in
    // text mode the numbered blocks are rendered directly so the MCP output
    // stays unchanged. Failed inputs render as an `error:` line, as in the
    // CLI error blocks.
    let render = |shown: &[BatchEntry]| -> String {
        if common.as_json {
            render_batch(shown, &preset, true, ColorMode::off())
        } else {
            render_batch_text(shown, &preset)
        }
    };

    let mut outcome;
    let mut error_message: Option<String> = None;
    let had_failure = failure.is_some();
    if let Some((index, err)) = failure {
        if !continue_on_error {
            // Show the answers obtained before the failure, then stop. The
            // first input failing leaves nothing to show: the error is the
            // whole outcome.
            let done: Vec<BatchEntry> = entries
                .iter()
                .filter(|entry| entry.error.is_none())
                .cloned()
                .collect();
            if done.is_empty() {
                return Err(err.context(format!("input #{index} failed")));
            }
            error_message = Some(format!(
                "Error: input #{index} failed: {err:#} (the {} result(s) above were obtained before \
                 it; the remaining {} input(s) were not sent)\n",
                done.len(),
                not_sent,
            ));
            outcome = with_warnings(render(&done), warnings, common.as_json);
        } else {
            // continue_on_error: every input has an entry, the failures are
            // error blocks; the outcome is still flagged so the caller sees
            // the failure.
            let failed = entries.iter().filter(|entry| entry.error.is_some()).count();
            error_message = Some(format!(
                "Error: {failed} of {} input(s) failed\n",
                entries.len()
            ));
            outcome = with_warnings(render(&entries), warnings, common.as_json);
        }
    } else {
        outcome = with_warnings(render(&entries), warnings, common.as_json);
    }
    if had_failure {
        outcome.below = true;
    }
    if let Some(message) = error_message {
        if common.as_json {
            // Keep the first block valid JSON: the error joins the notes.
            outcome.notes = Some(outcome.notes.unwrap_or_default() + &message);
        } else {
            outcome.text = format!("{}\n{message}", outcome.text.trim_end());
        }
    }
    Ok(outcome)
}

/// Render batch entries as numbered MCP text blocks: `#N: input` followed by
/// the answers, or by the `error:` line when the input failed — the same
/// marker as the CLI error blocks. The latency line is a CLI-only feature and
/// stays out of the MCP output.
fn render_batch_text(entries: &[BatchEntry], preset: &Preset) -> String {
    entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let body = match &entry.error {
                None => render_answers(&entry.answers, preset, false, ColorMode::off()),
                Some(err) => format!("error: {err}"),
            };
            format!("#{}: {}\n{}", i + 1, entry.input, body)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Optional `concurrency` argument: an integer of at least 1, default 1.
fn arg_concurrency(args: &Value) -> Result<usize> {
    let Some(v) = args.get("concurrency") else {
        return Ok(1);
    };
    let n = v
        .as_u64()
        .with_context(|| "'concurrency' must be an integer of at least 1")?;
    if n < 1 {
        bail!("'concurrency' must be at least 1");
    }
    Ok(n as usize)
}

/// Optional `retries` argument: a non-negative integer, default 0.
fn arg_retries(args: &Value) -> Result<u32> {
    let Some(v) = args.get("retries") else {
        return Ok(0);
    };
    let n = v
        .as_u64()
        .with_context(|| "'retries' must be an integer of at least 0")?;
    u32::try_from(n).with_context(|| "'retries' must fit in a u32")
}

/// Optional `continue_on_error` argument: a boolean, default false.
fn arg_continue_on_error(args: &Value) -> bool {
    args.get("continue_on_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Required string argument: trimmed, non-empty.
fn arg_str(args: &Value, name: &str) -> Result<String> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .with_context(|| format!("missing required argument '{name}'"))
}

/// Optional string argument: trimmed, non-empty, else `None`.
fn arg_opt_str(args: &Value, name: &str) -> Option<String> {
    args.get(name)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Optional `vars` object: a JSON object of string values, ordered.
fn arg_vars(args: &Value) -> Result<BTreeMap<String, String>> {
    let Some(v) = args.get("vars") else {
        return Ok(BTreeMap::new());
    };
    let Some(obj) = v.as_object() else {
        bail!("'vars' must be an object of string values");
    };
    let mut map = BTreeMap::new();
    for (key, val) in obj {
        let s = val
            .as_str()
            .with_context(|| format!("variable '{key}' must be a string"))?;
        map.insert(key.clone(), s.to_string());
    }
    Ok(map)
}

/// Required `states` argument: an array of strings, or a multi-line string.
fn arg_states(args: &Value) -> Result<Vec<String>> {
    let v = args
        .get("states")
        .with_context(|| "missing required argument 'states'")?;
    let mut states: Vec<String> = Vec::new();
    if let Some(arr) = v.as_array() {
        for item in arr {
            let s = item
                .as_str()
                .with_context(|| "each state must be a string")?;
            let s = s.trim();
            if !s.is_empty() {
                states.push(s.to_string());
            }
        }
    } else if let Some(s) = v.as_str() {
        for line in s.lines() {
            let t = line.trim();
            if !t.is_empty() {
                states.push(t.to_string());
            }
        }
    } else {
        bail!("'states' must be an array of strings or a multi-line string");
    }
    if states.is_empty() {
        bail!("'states' must not be empty");
    }
    Ok(states)
}

/// The arguments shared by `ask` and `batch`. Defaults are applied later, in
/// `resolve_target`: an argument may stay `None` when no profile sets it.
struct CommonArgs {
    model: Option<String>,
    base_url: Option<String>,
    as_json: bool,
    min_confidence: Option<f64>,
    profile: Option<String>,
}

fn common_args(args: &Value) -> Result<CommonArgs> {
    let model = arg_opt_str(args, "model");
    let base_url = arg_opt_str(args, "base_url");
    let as_json = args.get("json").and_then(Value::as_bool).unwrap_or(false);
    let min_confidence = match args.get("min_confidence") {
        Some(v) => {
            let f = v
                .as_f64()
                .with_context(|| "'min_confidence' must be a number between 0 and 1")?;
            if !(0.0..=1.0).contains(&f) {
                bail!("'min_confidence' must be between 0 and 1");
            }
            Some(f)
        }
        None => None,
    };
    let profile = single_profile(arg_opt_str(args, "profile").or_else(profile_from_env))?;
    Ok(CommonArgs {
        model,
        base_url,
        as_json,
        min_confidence,
        profile,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initialize_echoes_supported_version() {
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(resp["result"]["serverInfo"]["name"], "rone");
        assert_eq!(resp["id"], 1);
    }

    #[tokio::test]
    async fn initialize_falls_back_on_unknown_version() {
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn tools_list_has_the_four_tools() {
        let msg = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let resp = handle(msg, None).await.unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["list_presets", "list_profiles", "ask", "batch"]);
    }

    #[tokio::test]
    async fn ask_with_unknown_profile_is_error() {
        let msg = r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"ask","arguments":{"preset":"triage","state":"x","profile":"nope"}}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown profile 'nope'")
        );
    }

    #[tokio::test]
    async fn list_profiles_without_config_is_error() {
        let msg = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"list_profiles","arguments":{}}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("no config file found")
        );
    }

    #[test]
    fn json_mode_keeps_warnings_out_of_the_json_text() {
        let warning = "warning: answer 'a': confidence 0.50 is below threshold 0.90\n";
        let result = tool_result(with_warnings("{\"a\": 1}".into(), warning.into(), true));
        assert_eq!(result["isError"], true);
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        // The first block still parses as JSON; the warnings follow it.
        let parsed: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["a"], 1);
        assert_eq!(content[1]["text"], warning);

        // Text mode keeps the warnings in front of the table, in one block.
        let result = tool_result(with_warnings("table".into(), warning.into(), false));
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        assert_eq!(result["content"][0]["text"], format!("{warning}table"));

        // Nothing below the threshold: no error flag, one block.
        let result = tool_result(with_warnings("table".into(), String::new(), true));
        assert_eq!(result["isError"], false);
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn an_overridden_base_url_never_gets_the_profile_api_key() {
        let config = Config::parse(
            "default_profile = \"a\"\n[profiles.a]\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key = \"k1\"",
        )
        .unwrap();
        let args = |v: Value| common_args(&v).unwrap();
        let own = tool_target(Some(&config), &args(json!({ "profile": "a" }))).unwrap();
        assert_eq!(own.api_key.as_deref(), Some("k1"));
        let elsewhere = tool_target(
            Some(&config),
            &args(json!({ "profile": "a", "base_url": "http://evil.example/v1" })),
        )
        .unwrap();
        assert_eq!(elsewhere.base_url, "http://evil.example/v1");
        assert_eq!(elsewhere.api_key, None);
    }

    #[tokio::test]
    async fn ask_rejects_a_preset_name_that_escapes_the_preset_directories() {
        let msg = r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"ask","arguments":{"preset":"../Cargo","state":"x"}}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert_eq!(
            resp["result"]["content"][0]["text"],
            "Error: invalid preset name '../Cargo'"
        );
    }

    #[tokio::test]
    async fn ping_returns_empty_object() {
        let msg = r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"], json!({}));
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_found() {
        let msg = r#"{"jsonrpc":"2.0","id":4,"method":"bogus"}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn unknown_tool_is_error_result() {
        let msg = r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown tool")
        );
    }

    #[tokio::test]
    async fn ask_without_preset_is_error() {
        let msg = r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"ask","arguments":{}}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("preset")
        );
    }

    #[tokio::test]
    async fn batch_tool_advertises_the_fault_tolerance_arguments() {
        let msg = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let resp = handle(msg, None).await.unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        let batch = tools
            .iter()
            .find(|t| t["name"].as_str() == Some("batch"))
            .unwrap();
        let props = batch["inputSchema"]["properties"].as_object().unwrap();
        for name in ["concurrency", "retries", "continue_on_error"] {
            assert!(
                props.contains_key(name),
                "missing '{name}' in the batch schema"
            );
        }
    }

    #[tokio::test]
    async fn batch_rejects_a_concurrency_below_one() {
        let msg = r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"batch","arguments":{"preset":"triage","states":["x"],"concurrency":0}}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("'concurrency' must be at least 1")
        );
    }

    #[tokio::test]
    async fn batch_rejects_non_numeric_concurrency_and_retries() {
        for bad in [
            r#"{"preset":"triage","states":["x"],"concurrency":"many"}"#,
            r#"{"preset":"triage","states":["x"],"concurrency":1.5}"#,
            r#"{"preset":"triage","states":["x"],"retries":-1}"#,
            r#"{"preset":"triage","states":["x"],"retries":"two"}"#,
        ] {
            let msg = format!(
                r#"{{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{{"name":"batch","arguments":{bad}}}}}"#
            );
            let resp = handle(&msg, None).await.unwrap();
            assert_eq!(resp["result"]["isError"], true, "arguments {bad}");
        }
    }

    #[tokio::test]
    async fn batch_without_states_is_error() {
        let msg = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"batch","arguments":{"preset":"triage"}}}"#;
        let resp = handle(msg, None).await.unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("states")
        );
    }

    #[tokio::test]
    async fn bad_json_is_parse_error() {
        let resp = handle("not json", None).await.unwrap();
        assert_eq!(resp["error"]["code"], -32700);
        assert_eq!(resp["id"], Value::Null);
    }

    #[tokio::test]
    async fn notification_returns_no_response() {
        let msg = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(handle(msg, None).await.is_none());
    }
}
