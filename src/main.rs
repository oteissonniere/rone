use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::Value;

use rone::color::ColorMode;
use rone::config::{
    Target, load_config, parse_profiles, profile_from_env, render_profiles, resolve_target,
    single_profile,
};
use rone::{
    BatchEntry, EvalOutcome, EvalResult, InstallKind, ModelList, build_request, eval_metrics,
    exe_install_kind, format_duration, is_up_to_date, list_presets, load_eval_cases,
    load_preset_list, mask_url_credentials, parse_eval_cases, parse_vars, preset_dirs, read_state,
    read_states, render_answers, render_batch, render_comparison, render_eval_comparison,
    render_eval_report, render_latency, render_models, render_presets, validate,
};

use crate::client::{
    BatchReport, BatchRun, RunAllOpts, RunSlot, collect_batch, get_json, request_url, run_all,
    run_preset,
};

mod client;
mod mcp;
mod serve;

/// Rone: makes System One decision models pleasant to use from the command line.
#[derive(Parser)]
#[command(name = "rone", version, about)]
struct Cli {
    /// Path to the config file (defaults to rone.toml, then ~/.config/rone/rone.toml)
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Disable colored output (colors are on by default on a terminal; the
    /// NO_COLOR environment variable is also honored)
    #[arg(long, global = true)]
    no_color: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Ask a System One model using a reusable preset.
    Ask {
        /// Preset name, loaded from presets/<name>.toml (comma-separated list to merge
        /// several presets into one request, e.g. `a,b`)
        #[arg(long, value_name = "NAME[,NAME]")]
        preset: String,

        /// Input text (use --file or stdin for longer input)
        #[arg(short, long)]
        text: Option<String>,

        /// Read the input text from a file
        #[arg(short, long, value_name = "PATH")]
        file: Option<PathBuf>,

        /// Profile from the config file (comma-separated list to compare several
        /// profiles, e.g. `a,b`; sets base_url, model, min_confidence, api_key, timeout)
        #[arg(long, value_name = "NAME[,NAME]")]
        profile: Option<String>,

        /// Base URL of the /v1/systemone-compatible endpoint (overrides the profile)
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,

        /// Model name sent in the request (overrides the profile)
        #[arg(long, value_name = "NAME")]
        model: Option<String>,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Print the exact request that would be sent, without sending it
        #[arg(long)]
        dry_run: bool,

        /// Only accept answers with at least this much confidence (0..=1)
        #[arg(long, value_parser = parse_confidence, value_name = "F")]
        min_confidence: Option<f64>,

        /// API key sent as a Bearer token (overrides the profile; `env:VAR` reads from the environment)
        #[arg(long, value_name = "KEY")]
        api_key: Option<String>,

        /// Request timeout in seconds (overrides the profile)
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,

        /// Variable injected into question instructions as `{{name}}` (repeatable)
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,
    },
    /// Ask a System One model over many inputs (one state per line).
    Batch {
        /// Preset name, loaded from presets/<name>.toml (comma-separated list to merge
        /// several presets into one request, e.g. `a,b`)
        #[arg(long, value_name = "NAME[,NAME]")]
        preset: String,

        /// Read one state per line from a file (or stdin)
        #[arg(short, long, value_name = "PATH")]
        file: Option<PathBuf>,

        /// Profile from the config file (sets base_url, model, min_confidence, api_key, timeout)
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,

        /// Base URL of the /v1/systemone-compatible endpoint (overrides the profile)
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,

        /// Model name sent in the request (overrides the profile)
        #[arg(long, value_name = "NAME")]
        model: Option<String>,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Only accept answers with at least this much confidence (0..=1)
        #[arg(long, value_parser = parse_confidence, value_name = "F")]
        min_confidence: Option<f64>,

        /// API key sent as a Bearer token (overrides the profile; `env:VAR` reads from the environment)
        #[arg(long, value_name = "KEY")]
        api_key: Option<String>,

        /// Request timeout in seconds (overrides the profile)
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,

        /// Variable injected into question instructions as `{{name}}` (repeatable)
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,

        /// Run this many inputs concurrently (default 1; higher values speed up
        /// large batches)
        #[arg(long, value_name = "N", default_value_t = 1, value_parser = parse_concurrency)]
        concurrency: usize,

        /// Retry a failing input up to this many times (0 disables retries); only
        /// connection errors, 429 and 5xx are retried
        #[arg(long, value_name = "N", default_value_t = 0)]
        retries: u32,

        /// Continue past the first failing input instead of stopping the batch
        #[arg(long)]
        continue_on_error: bool,
    },
    /// Evaluate a preset over a dataset of expected answers (a JSON array of
    /// {"input", "expected"} objects).
    Eval {
        /// Preset name, loaded from presets/<name>.toml (comma-separated list to merge
        /// several presets into one request, e.g. `a,b`)
        #[arg(long, value_name = "NAME[,NAME]")]
        preset: String,

        /// Path to the eval dataset (a JSON array of {"input", "expected"} objects, or stdin)
        #[arg(short, long, value_name = "PATH")]
        file: Option<PathBuf>,

        /// Profile from the config file (comma-separated list to compare several
        /// profiles, e.g. `a,b`; sets base_url, model, api_key, timeout)
        #[arg(long, value_name = "NAME[,NAME]")]
        profile: Option<String>,

        /// Base URL of the /v1/systemone-compatible endpoint (overrides the profile)
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,

        /// Model name sent in the request (overrides the profile)
        #[arg(long, value_name = "NAME")]
        model: Option<String>,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,

        /// API key sent as a Bearer token (overrides the profile; `env:VAR` reads from the environment)
        #[arg(long, value_name = "KEY")]
        api_key: Option<String>,

        /// Request timeout in seconds (overrides the profile)
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,

        /// Variable injected into question instructions as `{{name}}` (repeatable)
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,

        /// Run this many cases concurrently (default 1)
        #[arg(long, value_name = "N", default_value_t = 1, value_parser = parse_concurrency)]
        concurrency: usize,

        /// Retry a failing case up to this many times (0 disables retries); only
        /// connection errors, 429 and 5xx are retried
        #[arg(long, value_name = "N", default_value_t = 0)]
        retries: u32,

        /// Minimum overall accuracy (0-1) every profile must reach; exit code 5
        /// when a profile falls below it
        #[arg(long, value_name = "RATIO", value_parser = parse_confidence)]
        min_accuracy: Option<f64>,
    },
    /// List the presets available in the presets/ directory.
    ListPresets,
    /// List the profiles defined in the config file.
    ListProfiles,
    /// Run rone as an MCP (Model Context Protocol) server over stdio.
    Mcp,
    /// List the models available on the configured endpoint (GET /v1/models).
    Models {
        /// Profile from the config file (sets base_url, api_key, timeout)
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,

        /// Base URL of the endpoint (overrides the profile)
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,
    },
    /// Upgrade rone itself: re-runs the installer script when rone was
    /// installed with it, or points to `brew upgrade` for a Homebrew install.
    Upgrade,

    /// Start the embedded web server (console, JSON API) and the MCP endpoint
    /// on `POST /mcp` (Streamable HTTP, same tools as `rone mcp` on stdio).
    Serve {
        /// Address to bind (default 127.0.0.1; env RONE_SERVE_HOST)
        #[arg(long, env = "RONE_SERVE_HOST")]
        host: Option<String>,

        /// TCP port to listen on (default 8123; env RONE_SERVE_PORT)
        #[arg(long, env = "RONE_SERVE_PORT")]
        port: Option<u16>,

        /// Bearer token required when binding a non-loopback address
        #[arg(long, value_name = "TOKEN", env = "RONE_SERVE_TOKEN")]
        token: Option<String>,
    },
}

/// The one-liner that installs or upgrades rone from the GitHub releases.
const INSTALL_SCRIPT_ONE_LINER: &str =
    "curl -fsSL https://raw.githubusercontent.com/oteissonniere/rone/main/scripts/install.sh | sh";

/// The GitHub endpoint that reports the latest published release of rone.
const GITHUB_RELEASES_LATEST_URL: &str =
    "https://api.github.com/repos/oteissonniere/rone/releases/latest";

/// The `tag_name` of the latest published release on GitHub (e.g. `"v0.2.1"`),
/// or `None` when it cannot be fetched (no network). An unauthenticated one-shot
/// check stays well within GitHub's per-IP rate limit.
async fn latest_github_release() -> Option<String> {
    let latest: Value = get_json(GITHUB_RELEASES_LATEST_URL, None, Some(15))
        .await
        .ok()?;
    latest
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Parse a confidence threshold between 0 and 1 (clap value parser).
fn parse_confidence(value: &str) -> Result<f64, String> {
    let v: f64 = value
        .parse()
        .map_err(|_| format!("'{value}' is not a number"))?;
    if !(0.0..=1.0).contains(&v) {
        return Err(format!("'{value}' must be between 0 and 1"));
    }
    Ok(v)
}

/// Parse a concurrency count of at least 1 (clap value parser); a zero or
/// negative value is a usage error, which clap reports with exit code 2.
fn parse_concurrency(value: &str) -> Result<usize, String> {
    let v: usize = value
        .parse()
        .map_err(|_| format!("'{value}' is not a number"))?;
    if v < 1 {
        return Err(format!("'{value}' must be at least 1"));
    }
    Ok(v)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli.config;
    // Commands that never read profiles must keep working with a broken
    // config file (`upgrade`, `list-presets`); `serve` loads its own copy.
    let needs_config = !matches!(
        cli.command,
        Command::Upgrade | Command::ListPresets | Command::Serve { .. }
    );
    let config = if needs_config {
        load_config(config_path.as_deref())?
    } else {
        None
    };
    // Colors are on by default on a terminal; off when stdout is piped, when
    // NO_COLOR is set, or when --no-color is given.
    let colors = ColorMode::new(
        !cli.no_color && std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    );
    match cli.command {
        Command::Serve { host, port, token } => {
            serve::serve(config_path, host, port, token).await?
        }

        Command::Ask {
            preset,
            text,
            file,
            profile,
            base_url,
            model,
            json,
            dry_run,
            min_confidence,
            api_key,
            timeout,
            vars,
        } => {
            // The RONE_PROFILE environment variable is a fallback for
            // --profile: an explicit flag always wins.
            let profile = profile.or_else(profile_from_env);
            // `--profile a,b` compares the same preset over several
            // profiles; a single profile (or none) keeps the plain output.
            let profile_names = profile.as_deref().map(parse_profiles).unwrap_or_default();
            let comparing = profile_names.len() > 1;
            let names: Vec<Option<&str>> = if comparing {
                profile_names.iter().map(String::as_str).map(Some).collect()
            } else if let Some(name) = profile_names.first() {
                // A single explicit --profile (or RONE_PROFILE): use it as-is.
                vec![Some(name.as_str())]
            } else {
                // None: the config's default profile (or built-in defaults).
                vec![None]
            };
            // `--preset a,b` merges the question sets of several presets into
            // one request; identical shared questions are deduplicated.
            let preset = load_preset_list(&preset)?;
            validate(&preset)?;
            let state = read_state(&text, &file)?;
            let vars = parse_vars(&vars)?;

            let mut results: Vec<(String, String, BTreeMap<String, Value>, Duration)> = Vec::new();
            let mut any_below = false;
            let mut dry_printed = false;
            for name in &names {
                let label = name
                    .map(str::to_string)
                    .unwrap_or_else(|| "(default)".to_string());
                let target = resolve_target(
                    config.as_ref(),
                    *name,
                    base_url.as_deref(),
                    model.as_deref(),
                    min_confidence,
                    api_key.as_deref(),
                    timeout,
                )?;
                if dry_run {
                    // Show the exact request without sending it.
                    let request = build_request(&target.model, &state, &preset, &vars)?;
                    if dry_printed {
                        println!();
                    }
                    println!(
                        "POST {}",
                        mask_url_credentials(&request_url(&target.base_url))
                    );
                    println!("{}", serde_json::to_string_pretty(&request)?);
                    dry_printed = true;
                    continue;
                }
                let run = run_preset(&target, &state, &preset, &vars).await?;
                let elapsed = run.elapsed;
                // Warnings carry the profile name in comparison mode; a
                // single profile keeps the plain message.
                let prefix = if comparing {
                    format!("profile '{label}': ")
                } else {
                    String::new()
                };
                if let Some(min) = target.min_confidence {
                    for (id, conf) in &run.below {
                        any_below = true;
                        match conf {
                            Some(c) => eprintln!(
                                "warning: {prefix}answer '{id}': confidence {c:.2} is below threshold {min:.2}"
                            ),
                            None => eprintln!(
                                "warning: {prefix}answer '{id}': no confidence reported, threshold is {min:.2}"
                            ),
                        }
                    }
                }
                results.push((label, target.model.clone(), run.answers, elapsed));
            }
            if dry_run {
                // The requests were printed above; nothing was sent.
                return Ok(());
            }
            if comparing {
                println!("{}", render_comparison(&results, &preset, json, colors));
            } else {
                let mut out = render_answers(&results[0].2, &preset, json, colors);
                if !json {
                    out.push('\n');
                    out.push_str(&render_latency(results[0].3));
                }
                println!("{out}");
            }
            if any_below {
                // Exit code 3: answers received, but below the confidence threshold.
                std::process::exit(3);
            }
        }
        Command::Batch {
            preset,
            file,
            profile,
            base_url,
            model,
            json,
            min_confidence,
            api_key,
            timeout,
            vars,
            concurrency,
            retries,
            continue_on_error,
        } => {
            // The RONE_PROFILE environment variable is a fallback for
            // --profile: an explicit flag always wins.
            let profile = single_profile(profile.or_else(profile_from_env))?;
            let target = resolve_target(
                config.as_ref(),
                profile.as_deref(),
                base_url.as_deref(),
                model.as_deref(),
                min_confidence,
                api_key.as_deref(),
                timeout,
            )?;
            let preset = load_preset_list(&preset)?;
            validate(&preset)?;
            let states = read_states(&file)?;
            let vars = parse_vars(&vars)?;
            let total_started = Instant::now();
            // Without --continue-on-error the first failure stops the run:
            // later inputs are never sent.
            let run = run_all(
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

            // Tally the slots into one report shared with the MCP server:
            // counts, warnings and first failure all come from collect_batch,
            // so the two façades cannot drift apart.
            let report = collect_batch(run, &states, target.min_confidence);
            let BatchReport {
                entries,
                warnings,
                done,
                failed,
                not_sent,
                first_failure,
            } = report;
            for warning in &warnings {
                eprintln!("{warning}");
            }
            let any_below = !warnings.is_empty();

            if let Some((index, err)) = first_failure {
                if !continue_on_error {
                    // Show the answers obtained before the failure, then stop.
                    // The renderers keep each entry's original number, so a
                    // partial render still labels inputs as they were sent.
                    // Nothing was obtained: stdout stays empty and the error
                    // carries the whole outcome.
                    let done_entries: Vec<BatchEntry> = entries
                        .iter()
                        .filter(|entry| entry.error.is_none())
                        .cloned()
                        .collect();
                    if !done_entries.is_empty() {
                        println!("{}", render_batch(&done_entries, &preset, json, colors));
                    }
                    // Account for every input: obtained, failed and not sent,
                    // so no failure is hidden behind the first one — even
                    // when nothing was obtained at all.
                    return Err(err.context(format!(
                        "input #{index} failed: {done} result(s) obtained, {failed} input(s) failed, {not_sent} input(s) not sent"
                    )));
                }
                // --continue-on-error: every input has an entry, the failures
                // are shown as error blocks and reported through exit code 4.
                println!("{}", render_batch(&entries, &preset, json, colors));
                if !json {
                    println!("total: {}", format_duration(total_started.elapsed()));
                }
                std::process::exit(4);
            }
            println!("{}", render_batch(&entries, &preset, json, colors));
            // The total covers the whole batch, measured around the run.
            if !json {
                println!("total: {}", format_duration(total_started.elapsed()));
            }
            if any_below {
                // Exit code 3: answers received, but at least one is below the
                // confidence threshold. A failure would exit 4 first, so 3 and
                // 4 never coincide.
                std::process::exit(3);
            }
        }
        Command::Eval {
            preset,
            file,
            profile,
            base_url,
            model,
            json,
            api_key,
            timeout,
            vars,
            concurrency,
            retries,
            min_accuracy,
        } => {
            // The RONE_PROFILE environment variable is a fallback for
            // --profile: an explicit flag always wins.
            let profile = profile.or_else(profile_from_env);
            // `--profile a,b` runs the same dataset over several profiles and
            // compares them; a single profile (or none) keeps the plain output.
            let profile_names = profile.as_deref().map(parse_profiles).unwrap_or_default();
            let comparing = profile_names.len() > 1;
            let names: Vec<Option<&str>> = if comparing {
                profile_names.iter().map(String::as_str).map(Some).collect()
            } else if let Some(name) = profile_names.first() {
                // A single explicit --profile (or RONE_PROFILE): use it as-is.
                vec![Some(name.as_str())]
            } else {
                // None: the config's default profile (or built-in defaults).
                vec![None]
            };
            let preset = load_preset_list(&preset)?;
            validate(&preset)?;
            let cases = match &file {
                Some(f) => load_eval_cases(f)?,
                None => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .context("failed to read stdin")?;
                    parse_eval_cases(&buf)?
                }
            };
            let vars = parse_vars(&vars)?;
            // Each profile runs over the whole dataset. A profile that fails
            // keeps its error instead of aborting the comparison, so the
            // profiles that did run are still reported; a single profile still
            // aborts the command with its error. Retries may apply per case.
            let inputs: Vec<String> = cases.iter().map(|case| case.input.clone()).collect();

            // Resolve every profile before sending anything, so an unknown
            // name later in the list fails the command before the first
            // profile's dataset is sent.
            let mut resolved: Vec<(String, Target)> = Vec::new();
            for name in &names {
                let label = name
                    .map(str::to_string)
                    .unwrap_or_else(|| "(default)".to_string());
                let target = resolve_target(
                    config.as_ref(),
                    *name,
                    base_url.as_deref(),
                    model.as_deref(),
                    None,
                    api_key.as_deref(),
                    timeout,
                )?;
                resolved.push((label, target));
            }

            let mut compared: Vec<(String, String, EvalOutcome)> = Vec::new();
            for (label, target) in resolved {
                let run = run_all(
                    &target,
                    &inputs,
                    &preset,
                    &vars,
                    &RunAllOpts {
                        concurrency,
                        retries,
                        stop_on_error: true,
                    },
                )
                .await?;
                let BatchRun { mut slots, cause } = run;
                // Stop mode: `cause` is the input whose failure stopped the
                // run — the first failure in time, not necessarily the
                // lowest-numbered one, since concurrent failures land out of
                // order. Requests already in flight may have failed too, but
                // only the cause is reported.
                let outcome = if let Some(index) = cause {
                    // Take the slot out: only its error is kept, so its place
                    // in the vector no longer matters.
                    match slots.swap_remove(index) {
                        RunSlot::Failed(err) => {
                            EvalOutcome::Failed(err.context(format!("case #{} failed", index + 1)))
                        }
                        // Unreachable: cause is only set on a failed slot.
                        _ => bail!("case #{} failed unexpectedly", index + 1),
                    }
                } else {
                    // Nothing failed: every slot is Done. (stop_on_error leaves
                    // no NotSent without a Failed, and cause is None only when
                    // nothing failed.)
                    let mut results = Vec::new();
                    for (i, slot) in slots.into_iter().enumerate() {
                        match slot {
                            RunSlot::Done(run) => results.push(EvalResult {
                                input: cases[i].input.clone(),
                                expected: cases[i].expected.clone(),
                                answers: run.answers,
                            }),
                            // Unreachable: cause is None only when no slot
                            // failed, and a NotSent always follows a failure.
                            RunSlot::Failed(_) | RunSlot::NotSent => {
                                bail!("case #{} did not complete", i + 1);
                            }
                        }
                    }
                    EvalOutcome::Done(results)
                };
                compared.push((label, target.model.clone(), outcome));
            }

            if comparing {
                // Render the comparison (the profiles that ran), then report
                // each failed profile on stderr. A failure exits 1, ahead of
                // the accuracy gate, so a dead server is not masked by the
                // profiles that happened to pass.
                println!(
                    "{}",
                    render_eval_comparison(&compared, &preset, json, colors)
                );
                let mut failed = false;
                for (label, _, outcome) in &compared {
                    if let EvalOutcome::Failed(err) = outcome {
                        eprintln!("profile '{label}': {err:#}");
                        failed = true;
                    }
                }
                if failed {
                    std::process::exit(1);
                }
            } else {
                // A single profile: a failure aborts the command with its
                // error, exactly as before; a success renders the report. The
                // entry is moved out of the list because anyhow::Error is not
                // Clone. A failure returns here, before the accuracy gate
                // below; a success puts the entry back so that gate still
                // applies to the one profile.
                let (label, model, outcome) = compared.remove(0);
                match outcome {
                    EvalOutcome::Failed(err) => return Err(err),
                    EvalOutcome::Done(results) => {
                        println!("{}", render_eval_report(&results, &preset, json, colors));
                        compared.push((label, model, EvalOutcome::Done(results)));
                    }
                }
            }
            if let Some(min) = min_accuracy {
                // Every profile must reach the required overall accuracy; a
                // single profile is gated the same way, so CI scripts can use
                // one flag whether the dataset ran over one profile or several.
                // A failed profile already ended the command — a single profile
                // returns its error, a comparison exits 1 — so only the
                // profiles that ran are gated here.
                let mut below = false;
                for (label, _, outcome) in &compared {
                    let results = match outcome {
                        EvalOutcome::Done(results) => results,
                        EvalOutcome::Failed(_) => continue,
                    };
                    let metrics = eval_metrics(results, &preset);
                    if metrics.overall.total == 0 {
                        // No case carries an expected answer, so accuracy
                        // cannot be measured and the gate cannot be met. The
                        // dataset is the same for every profile, so this is
                        // said once, not per profile.
                        eprintln!("no expected answers: the accuracy gate cannot be met");
                        std::process::exit(5);
                    }
                    if metrics.overall.accuracy < min {
                        below = true;
                        let prefix = if comparing {
                            format!("profile '{label}': ")
                        } else {
                            String::new()
                        };
                        // Print the numbers unrounded: rounding can make the
                        // achieved accuracy and the required minimum look equal
                        // while the first is still below the second (0.6667
                        // against a 0.6667 requirement from 2 of 3). Unrounded
                        // values are never self-contradictory, just less tidy.
                        eprintln!(
                            "{prefix}accuracy {} is below the required {min}",
                            metrics.overall.accuracy
                        );
                    }
                }
                if below {
                    // Exit code 5: the dataset ran fine, but the accuracy is
                    // below the required minimum.
                    std::process::exit(5);
                }
            }
        }
        Command::ListPresets => {
            if preset_dirs().is_empty() {
                eprintln!(
                    "no presets/ directory found (looked in the working directory, \
                     the user config directory and next to the executable)"
                );
            } else {
                let names = list_presets()?;
                if names.is_empty() {
                    eprintln!("no presets found in the presets/ directories");
                } else {
                    println!("{}", render_presets(&names, colors));
                }
            }
        }
        Command::ListProfiles => match &config {
            Some(cfg) if !cfg.profiles.is_empty() => {
                println!("{}", render_profiles(cfg, colors));
            }
            Some(_) => eprintln!("no profiles defined in the config file"),
            None => eprintln!(
                "no config file found (looked for rone.toml and ~/.config/rone/rone.toml)"
            ),
        },
        Command::Mcp => mcp::run(config.as_ref()).await?,
        Command::Models { profile, base_url } => {
            let profile = single_profile(profile.or_else(profile_from_env))?;
            let target = resolve_target(
                config.as_ref(),
                profile.as_deref(),
                base_url.as_deref(),
                None,
                None,
                None,
                None,
            )?;
            let url = format!("{}/models", target.base_url.trim_end_matches('/'));
            let list: ModelList = get_json(&url, target.api_key.as_deref(), target.timeout).await?;
            println!("{}", render_models(&list.data, colors));
        }
        Command::Upgrade => match exe_install_kind() {
            Some(InstallKind::Brew) => {
                // Homebrew manages its own upgrade path (the tap is refreshed
                // on every brew run), so only point at the brew command.
                println!("rone is installed via Homebrew; upgrade it with:\n  brew upgrade rone");
            }
            Some(InstallKind::Script) => {
                let current = env!("CARGO_PKG_VERSION");
                match latest_github_release().await {
                    Some(latest_tag) if is_up_to_date(current, &latest_tag) => {
                        println!(
                            "rone {current} is up to date (latest release: {latest_tag}); nothing to do."
                        );
                        return Ok(());
                    }
                    Some(latest_tag) => {
                        println!("Latest release: {latest_tag} (running {current})")
                    }
                    None => eprintln!(
                        "note: could not check the latest release online; proceeding with the installer script"
                    ),
                }
                println!("Fetching and running the installer script (latest release)...");
                let status = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(INSTALL_SCRIPT_ONE_LINER)
                    .status()
                    .with_context(|| "failed to run the installer script")?;
                if !status.success() {
                    bail!(
                        "the installer script failed (exit code {})",
                        status.code().unwrap_or(-1),
                    );
                }
                println!("done: rone upgraded by the installer script");
            }
            // A binary run from somewhere rone does not recognize (e.g. a
            // source build under target/): show both upgrade paths and stop.
            None => {
                eprintln!(
                    "could not detect how rone was installed (running from an unrecognized location)"
                );
                eprintln!("upgrade it manually with one of:");
                eprintln!("  - installer script: {INSTALL_SCRIPT_ONE_LINER}");
                eprintln!("  - Homebrew (macOS): brew upgrade rone");
                std::process::exit(2);
            }
        },
    }
    Ok(())
}
