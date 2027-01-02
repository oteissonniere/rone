//! Integration tests: the `rone` CLI end to end against `mock_server`.
//!
//! Each test starts a mock server on a free local port, then invokes the
//! `rone` binary with explicit `--base-url`/`--model` flags and an empty
//! `--config` file, so no local `rone.toml` interferes. The mock answers are
//! a pure function of the input, so the expected values below are pinned
//! against the FNV-1a generator in `src/mock.rs`.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;

const STATE: &str = "I was billed twice for the same invoice.";
const STATE_2: &str = "My router keeps dropping the connection.";

/// A mock server child that is killed on drop, so a failed assert never
/// leaves a server listening.
struct ServerChild(std::process::Child);

impl Drop for ServerChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start `mock_server` on a free local port; returns its base URL and the
/// child process.
fn start_mock_server() -> (String, ServerChild) {
    let probe = TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let port = probe.local_addr().expect("local addr").port();
    drop(probe);

    let child = Command::new(env!("CARGO_BIN_EXE_mock_server"))
        .env("RONE_MOCK_PORT", port.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn mock_server");

    // Wait until the port accepts connections.
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mock server did not start in time"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    (format!("http://{addr}/v1"), ServerChild(child))
}

/// A loopback URL whose port has nothing listening: connections are refused,
/// so every request fails. Used to pin the failure exit codes.
fn dead_url() -> String {
    let probe = TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let port = probe.local_addr().expect("local addr").port();
    drop(probe);
    format!("http://127.0.0.1:{port}")
}

/// A temp config file with no profiles, so the CLI never sees the local
/// `rone.toml` (which carries real server profiles).
fn empty_config() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rone-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("empty-config.toml");
    std::fs::write(&path, "# no profiles\n").unwrap();
    path
}

/// One state per line, written to a temp file for `rone batch --file`.
fn batch_input_file(name: &str, lines: &[&str]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rone-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let mut content = String::new();
    for line in lines {
        content.push_str(line);
        content.push('\n');
    }
    std::fs::write(&path, content).unwrap();
    path
}

/// A temp config with two profiles (`a` and `b`) pointing at the same mock
/// endpoint, for `--profile a,b` comparison tests.
fn comparison_config(url: &str, name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rone-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let content = format!(
        "[profiles.a]\nbase_url = \"{url}\"\nmodel = \"mock\"\n\n[profiles.b]\nbase_url = \"{url}\"\nmodel = \"mock\"\n"
    );
    std::fs::write(&path, content).unwrap();
    path
}

/// A temp config with three profiles (`a`, `b`, `c`), each pointing at its own
/// endpoint, for `--profile a,b,c` tests where one profile fails.
fn three_profile_config(a: &str, b: &str, c: &str, name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rone-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let content = format!(
        "[profiles.a]\nbase_url = \"{a}\"\nmodel = \"mock\"\n\n[profiles.b]\nbase_url = \"{b}\"\nmodel = \"mock\"\n\n[profiles.c]\nbase_url = \"{c}\"\nmodel = \"mock\"\n"
    );
    std::fs::write(&path, content).unwrap();
    path
}

/// A temp eval dataset file (a JSON array of {"input", "expected"} objects).
fn eval_dataset_file(name: &str, json: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rone-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, json).unwrap();
    path
}

/// Run the `rone` binary and capture its exit code and output.
fn run_rone(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rone"))
        .args(args)
        .output()
        .expect("run rone");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (code, stdout, stderr)
}

/// Run an eval comparison over the given profiles in both text and JSON mode,
/// returning ((text code, stdout, stderr), (json code, stdout, stderr)).
fn run_eval_comparison(
    config: &Path,
    dataset: &Path,
    profiles: &str,
) -> ((i32, String, String), (i32, String, String)) {
    let base = vec![
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--profile",
        profiles,
    ];
    let text = run_rone(&base);
    let mut json_args = base.clone();
    json_args.push("--json");
    let json = run_rone(&json_args);
    (text, json)
}

#[test]
fn ask_renders_answers_in_text_mode() {
    let (url, server) = start_mock_server();
    let config = empty_config();

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("department:"), "stdout: {stdout}");
    // The chosen option is marked and shown first, with its probability.
    assert!(stdout.contains("*sales"), "stdout: {stdout}");
    assert!(stdout.contains("97.70%"), "stdout: {stdout}");
    assert!(stdout.contains("needs_human:"), "stdout: {stdout}");
    assert!(stdout.contains("76.10%"), "stdout: {stdout}");
    // Answers that carry a confidence get their own confidence line (issue #17).
    assert!(stdout.contains("confidence: 97.70%"), "stdout: {stdout}");
    assert!(stdout.contains("confidence: 76.10%"), "stdout: {stdout}");
    drop(server);
}

#[test]
fn ask_text_mode_shows_request_latency() {
    let (url, server) = start_mock_server();
    let config = empty_config();

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    // A single latency line sits under the answers, e.g. "elapsed: 842 ms".
    let line = stdout
        .lines()
        .find(|l| l.starts_with("elapsed: "))
        .unwrap_or_else(|| panic!("no latency line in stdout: {stdout}"));
    assert!(
        line.ends_with(" ms") || line.ends_with(" s"),
        "stdout: {stdout}"
    );
    drop(server);
}

#[test]
fn ask_json_matches_the_pinned_mock_values() {
    let (url, server) = start_mock_server();
    let config = empty_config();

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--base-url",
        &url,
        "--model",
        "mock",
        "--json",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    let parsed: Value = serde_json::from_str(&stdout).expect("stdout is JSON");
    let dept = &parsed["department"];
    assert_eq!(dept["choice"], "sales");
    let confidence = dept["confidence"].as_f64().unwrap();
    assert!((confidence - 0.977).abs() < 1e-9);
    let probs = dept["probabilities"].as_object().unwrap();
    assert!((probs["sales"].as_f64().unwrap() - 0.977).abs() < 1e-9);
    assert!((probs["billing"].as_f64().unwrap() - 0.0115).abs() < 1e-9);
    assert!((probs["technical"].as_f64().unwrap() - 0.0115).abs() < 1e-9);
    let noul = parsed["needs_human"]["noul"].as_f64().unwrap();
    assert!((noul - 0.761).abs() < 1e-9);
    drop(server);
}

#[test]
fn severity_preset_renders_score_and_noul() {
    let (url, server) = start_mock_server();
    let config = empty_config();

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "severity",
        "--text",
        STATE,
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    // The score answer renders as a plain value, not raw JSON.
    assert!(stdout.contains("severity:"), "stdout: {stdout}");
    assert!(stdout.contains("score: Critical"), "stdout: {stdout}");
    assert!(!stdout.contains("{\"type\":\"score\""), "stdout: {stdout}");
    // The same `needs_human` question as the triage preset.
    assert!(stdout.contains("needs_human:"), "stdout: {stdout}");
    assert!(stdout.contains("76.10%"), "stdout: {stdout}");
    // Only `needs_human` carries a confidence: the score answer gets no line.
    assert!(stdout.contains("confidence: 76.10%"), "stdout: {stdout}");
    assert_eq!(stdout.matches("confidence:").count(), 1, "stdout: {stdout}");
    drop(server);
}

#[test]
fn ask_below_threshold_exits_3_with_a_warning() {
    let (url, server) = start_mock_server();
    let config = empty_config();

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--base-url",
        &url,
        "--model",
        "mock",
        "--min-confidence",
        "0.9",
    ]);

    // Answers are still printed, but the process signals the low confidence.
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stdout.contains("*sales"), "stdout: {stdout}");
    // `department` (0.977) passes; `needs_human` (0.761) is flagged.
    assert!(stderr.contains("needs_human"), "stderr: {stderr}");
    assert!(stderr.contains("0.76"), "stderr: {stderr}");
    assert!(!stderr.contains("'department'"), "stderr: {stderr}");
    drop(server);
}

#[test]
fn batch_renders_numbered_blocks_in_text_mode() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let file = batch_input_file("inputs-text.txt", &[STATE, STATE_2]);

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "batch",
        "--preset",
        "triage",
        "--file",
        file.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.starts_with(&format!("#1: {STATE}\n")),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains(&format!("#2: {STATE_2}")),
        "stdout: {stdout}"
    );
    // Every triage answer carries a confidence line: 2 questions × 2 inputs.
    assert_eq!(stdout.matches("confidence:").count(), 4, "stdout: {stdout}");
    drop(server);
}

#[test]
fn batch_json_exits_3_when_any_answer_is_below_threshold() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let file = batch_input_file("inputs-json.txt", &[STATE, STATE_2]);

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "batch",
        "--preset",
        "triage",
        "--file",
        file.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
        "--json",
        "--min-confidence",
        "0.9",
    ]);

    // The noul answer is always below 0.9 with the mock generator, so both
    // inputs are flagged.
    assert_eq!(code, 3, "stderr: {stderr}");
    let arr: Vec<Value> = serde_json::from_str(&stdout).expect("stdout is a JSON array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["input"], STATE);
    assert!(arr[0]["answers"].get("department").is_some());
    assert_eq!(arr[1]["input"], STATE_2);
    assert!(arr[1]["answers"].get("needs_human").is_some());
    assert!(stderr.contains("input #1"), "stderr: {stderr}");
    assert!(stderr.contains("input #2"), "stderr: {stderr}");
    drop(server);
}

#[test]
fn batch_stops_on_the_first_failure_and_exits_1() {
    let url = dead_url();
    let config = empty_config();
    let file = batch_input_file("inputs-dead-stop.txt", &["one", "two", "three"]);

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "batch",
        "--preset",
        "triage",
        "--file",
        file.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    // Without --continue-on-error the first failure ends the run: nothing is
    // rendered and the exit code stays 1, as for any other error.
    assert_eq!(code, 1, "stderr: {stderr}");
    assert_eq!(stdout, "", "nothing is rendered when the first input fails");
    assert!(
        stderr.starts_with("Error: input #1 failed"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!("failed to reach {url}/systemone")),
        "stderr: {stderr}"
    );
}

#[test]
fn batch_continue_on_error_renders_error_blocks_and_exits_4() {
    let url = dead_url();
    let config = empty_config();
    let file = batch_input_file("inputs-dead-continue.txt", &["one", "two"]);

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "batch",
        "--preset",
        "triage",
        "--file",
        file.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
        "--continue-on-error",
    ]);

    // Exit code 4: every input was attempted, the failures are rendered as
    // error blocks and reported through the exit code, not through stderr.
    assert_eq!(code, 4, "stderr: {stderr}");
    assert_eq!(
        stderr, "",
        "--continue-on-error reports through the exit code"
    );
    // Count the rendered block markers, not every "error:" occurrence: the
    // reqwest message itself contains "tcp connect error: Connection refused".
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("error:"))
            .count(),
        2,
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains(&format!("error: failed to reach {url}/systemone")),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("total:"), "stdout: {stdout}");
}

#[test]
fn batch_rejects_a_concurrency_below_one() {
    let url = dead_url();
    let config = empty_config();
    let file = batch_input_file("inputs-concurrency.txt", &["one"]);

    let (code, _stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "batch",
        "--preset",
        "triage",
        "--file",
        file.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
        "--concurrency",
        "0",
    ]);

    // Usage error: caught by the value parser before anything is sent.
    assert_eq!(code, 2, "stderr: {stderr}");
    assert!(stderr.contains("must be at least 1"), "stderr: {stderr}");
}

#[test]
fn eval_aborts_on_the_first_failing_case_and_exits_1() {
    let url = dead_url();
    let config = empty_config();
    let dataset = eval_dataset_file(
        "eval-dead.json",
        r#"[
            { "input": "one", "expected": { "department": "sales" } },
            { "input": "two", "expected": { "department": "sales" } }
        ]"#,
    );

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    // Eval keeps aborting on the first failure: no report, exit code 1.
    assert_eq!(code, 1, "stderr: {stderr}");
    assert_eq!(stdout, "", "no report is rendered when a case fails");
    assert!(
        stderr.starts_with("Error: case #1 failed"),
        "stderr: {stderr}"
    );
}

#[test]
fn ask_comparison_renders_one_block_per_profile() {
    let (url, server) = start_mock_server();
    let config = comparison_config(&url, "cmp-config-text.toml");

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--profile",
        "a,b",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    // Each profile gets its own labeled block.
    assert!(stdout.contains("--- a (mock) ---"), "stdout: {stdout}");
    assert!(stdout.contains("--- b (mock) ---"), "stdout: {stdout}");
    // The mock answers are a pure function of the input, so both profiles
    // pick the same option.
    assert_eq!(stdout.matches("*sales").count(), 2, "stdout: {stdout}");
    // Confidence lines render in both blocks, values included.
    assert_eq!(
        stdout.matches("confidence: 97.70%").count(),
        2,
        "stdout: {stdout}"
    );
    drop(server);
}

#[test]
fn ask_dry_run_prints_the_request_without_sending() {
    let config = empty_config();
    // No server is started: any connection attempt would fail, so a clean
    // exit proves nothing was sent.
    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--base-url",
        "http://127.0.0.1:9/v1",
        "--model",
        "mock",
        "--dry-run",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.starts_with("POST http://127.0.0.1:9/v1/systemone\n"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("\"model\": \"mock\""), "stdout: {stdout}");
    assert!(
        stdout.contains("\"state\": \"I was billed twice for the same invoice.\""),
        "stdout: {stdout}"
    );
    // The request is printed, not an answer: no rendering markers.
    assert!(!stdout.contains('%'), "stdout: {stdout}");
}

/// Dry-run prints the target URL with any embedded credentials masked, so a
/// base URL that carries a password never surfaces it in the printed request.
#[test]
fn ask_dry_run_masks_credentials_in_the_printed_url() {
    let config = empty_config();
    // No server is started; dry-run sends nothing, so the URL is only printed.
    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--base-url",
        "http://user:secret@127.0.0.1:9/v1",
        "--model",
        "mock",
        "--dry-run",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.starts_with("POST http://***@127.0.0.1:9/v1/systemone\n"),
        "stdout: {stdout}"
    );
    assert!(!stdout.contains("secret"), "stdout: {stdout}");
    assert!(!stdout.contains("user:"), "stdout: {stdout}");
}

#[test]
fn ask_dry_run_comparison_prints_one_block_per_profile() {
    let config = comparison_config("http://127.0.0.1:9/v1", "cmp-config-dry.toml");

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--profile",
        "a,b",
        "--dry-run",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        stdout
            .matches("POST http://127.0.0.1:9/v1/systemone\n")
            .count(),
        2,
        "stdout: {stdout}"
    );
    assert_eq!(
        stdout.matches("\"model\": \"mock\"").count(),
        2,
        "stdout: {stdout}"
    );
}

#[test]
fn ask_composed_presets_merges_questions_in_one_request() {
    let (url, server) = start_mock_server();
    let config = empty_config();

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage,severity",
        "--text",
        STATE,
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    // Every question of both presets is answered in a single request.
    assert!(stdout.contains("department:"), "stdout: {stdout}");
    assert!(stdout.contains("severity:"), "stdout: {stdout}");
    assert!(stdout.contains("score: Critical"), "stdout: {stdout}");
    // `needs_human` is defined identically in both presets: deduplicated,
    // answered once.
    assert_eq!(
        stdout.matches("needs_human:").count(),
        1,
        "stdout: {stdout}"
    );
    assert!(stdout.contains("76.10%"), "stdout: {stdout}");
    drop(server);
}

#[test]
fn ask_composed_presets_conflicting_definitions_are_an_error() {
    let config = empty_config();
    // No server is started: the error must come from the preset merge,
    // before any request.
    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage,escalation",
        "--text",
        STATE,
        "--base-url",
        "http://127.0.0.1:9/v1",
        "--model",
        "mock",
    ]);

    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stdout.is_empty(), "stdout: {stdout}");
    assert!(stderr.contains("needs_human"), "stderr: {stderr}");
    assert!(stderr.contains("escalation"), "stderr: {stderr}");
}

#[test]
fn ask_composed_presets_dry_run_prints_the_merged_request() {
    let config = empty_config();
    // No server is started: any connection attempt would fail, so a clean
    // exit proves nothing was sent.
    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage,severity",
        "--text",
        STATE,
        "--base-url",
        "http://127.0.0.1:9/v1",
        "--model",
        "mock",
        "--dry-run",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    // The single request carries the questions of both presets.
    assert!(stdout.contains("\"department\""), "stdout: {stdout}");
    assert!(stdout.contains("\"severity\""), "stdout: {stdout}");
    assert!(stdout.contains("\"needs_human\""), "stdout: {stdout}");
    // One request only, not one per preset.
    assert_eq!(
        stdout
            .matches("POST http://127.0.0.1:9/v1/systemone\n")
            .count(),
        1,
        "stdout: {stdout}"
    );
}

#[test]
fn ask_comparison_json_is_array_with_profile_and_model() {
    let (url, server) = start_mock_server();
    let config = comparison_config(&url, "cmp-config-json.toml");

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "ask",
        "--preset",
        "triage",
        "--text",
        STATE,
        "--profile",
        "a,b",
        "--json",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    let arr: Vec<Value> = serde_json::from_str(&stdout).expect("stdout is a JSON array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["profile"], "a");
    assert_eq!(arr[0]["model"], "mock");
    assert_eq!(arr[1]["profile"], "b");
    assert_eq!(arr[0]["answers"]["department"]["choice"], "sales");
    assert_eq!(arr[1]["answers"]["department"]["choice"], "sales");
    drop(server);
}

#[test]
fn models_lists_the_available_models() {
    let (url, server) = start_mock_server();
    let config = empty_config();

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "models",
        "--base-url",
        &url,
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    // The mock advertises a single model, `mock`.
    assert!(stdout.contains("mock"), "stdout: {stdout}");
    drop(server);
}

#[test]
fn eval_all_matches_renders_full_report() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let dataset = eval_dataset_file(
        "eval-all.json",
        r#"[
            { "input": "I was billed twice for the same invoice.",
              "expected": { "department": "sales", "needs_human": "yes" } },
            { "input": "My router keeps dropping the connection.",
              "expected": { "department": "technical", "needs_human": "yes" } }
        ]"#,
    );

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("eval: 2 inputs, 4 answers"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("department"), "stdout: {stdout}");
    assert!(stdout.contains("needs_human"), "stdout: {stdout}");
    assert!(stdout.contains("2/2"), "stdout: {stdout}");
    assert!(stdout.contains("100.0%"), "stdout: {stdout}");
    assert!(stdout.contains("all answers match"), "stdout: {stdout}");
    drop(server);
}

#[test]
fn eval_json_report_tallies_per_question_and_overall() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let dataset = eval_dataset_file(
        "eval-json.json",
        r#"[
            { "input": "I was billed twice for the same invoice.",
              "expected": { "department": "sales", "needs_human": "yes" } },
            { "input": "My router keeps dropping the connection.",
              "expected": { "department": "technical", "needs_human": "yes" } }
        ]"#,
    );

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
        "--json",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    let parsed: Value = serde_json::from_str(&stdout).expect("stdout is JSON");
    assert_eq!(parsed["inputs"], 2);
    assert_eq!(parsed["answers"], 4);
    let questions = parsed["questions"].as_array().unwrap();
    assert_eq!(questions.len(), 2);
    let dept = questions
        .iter()
        .find(|q| q["question"] == "department")
        .expect("department question");
    assert_eq!(dept["correct"], 2);
    assert_eq!(dept["total"], 2);
    assert_eq!(dept["accuracy"], 1.0);
    let noul = questions
        .iter()
        .find(|q| q["question"] == "needs_human")
        .expect("needs_human question");
    assert_eq!(noul["accuracy"], 1.0);
    assert!(parsed["misses"].as_array().unwrap().is_empty());
    assert_eq!(parsed["overall"]["correct"], 4);
    assert_eq!(parsed["overall"]["total"], 4);
    assert_eq!(parsed["overall"]["accuracy"], 1.0);
    drop(server);
}

#[test]
fn eval_misses_are_listed_with_expected_and_got() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let dataset = eval_dataset_file(
        "eval-miss.json",
        r#"[
            { "input": "I was billed twice for the same invoice.",
              "expected": { "department": "billing" } },
            { "input": "My router keeps dropping the connection.",
              "expected": { "department": "technical" } }
        ]"#,
    );

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    // A miss does not change the exit code: the report is the result.
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("eval: 2 inputs, 2 answers"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("1/2"), "stdout: {stdout}");
    assert!(stdout.contains("50.0%"), "stdout: {stdout}");
    assert!(stdout.contains("misses:"), "stdout: {stdout}");
    assert!(
        stdout.contains(&format!("  [1] {STATE:?}")),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("department: expected billing, got sales"),
        "stdout: {stdout}"
    );
    drop(server);
}

/// A dataset with one miss (STATE expects billing, the mock picks sales) and
/// one match (STATE_2 expects technical), so the overall accuracy is 50%.
fn half_accuracy_dataset(name: &str) -> PathBuf {
    eval_dataset_file(
        name,
        r#"[
            { "input": "I was billed twice for the same invoice.",
              "expected": { "department": "billing" } },
            { "input": "My router keeps dropping the connection.",
              "expected": { "department": "technical" } }
        ]"#,
    )
}

/// A dataset where no case carries an expected answer (`expected` defaults to
/// an empty map), so accuracy cannot be measured and there is nothing to match.
fn no_expected_dataset(name: &str) -> PathBuf {
    eval_dataset_file(
        name,
        r#"[
            { "input": "I was billed twice for the same invoice." },
            { "input": "My router keeps dropping the connection." }
        ]"#,
    )
}

#[test]
fn eval_comparison_renders_one_block_per_profile_and_summarises() {
    let (url, server) = start_mock_server();
    let config = comparison_config(&url, "eval-cmp-text.toml");
    let dataset = half_accuracy_dataset("eval-cmp-ds.json");

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--profile",
        "a,b",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    // Each profile gets its own labeled block, then a summary line each.
    assert!(stdout.contains("--- a (mock) ---"), "stdout: {stdout}");
    assert!(stdout.contains("--- b (mock) ---"), "stdout: {stdout}");
    assert!(stdout.contains("summary:"), "stdout: {stdout}");
    assert!(stdout.contains("  a: 50.0%"), "stdout: {stdout}");
    assert!(stdout.contains("  b: 50.0%"), "stdout: {stdout}");
    // The new metrics flow through end to end: the confusion matrix for the
    // choice question and the calibration bucket both answers land in.
    assert!(stdout.contains("confusion: department"), "stdout: {stdout}");
    assert!(
        stdout.contains("0.9-1.0:  1/2 correct (50.0%)"),
        "stdout: {stdout}"
    );
    drop(server);
}

#[test]
fn eval_comparison_json_is_an_array_of_profile_reports() {
    let (url, server) = start_mock_server();
    let config = comparison_config(&url, "eval-cmp-json.toml");
    let dataset = half_accuracy_dataset("eval-cmp-json-ds.json");

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--profile",
        "a,b",
        "--json",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    let entries: Vec<Value> = serde_json::from_str(&stdout).expect("stdout is a JSON array");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["profile"], "a");
    assert_eq!(entries[0]["model"], "mock");
    assert_eq!(entries[1]["profile"], "b");
    // Each report carries the tallies and the new metrics.
    assert_eq!(entries[0]["report"]["overall"]["accuracy"], 0.5);
    assert_eq!(
        entries[0]["report"]["confusion"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        entries[0]["report"]["calibration"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(entries[1]["report"]["overall"]["accuracy"], 0.5);
    drop(server);
}

#[test]
fn eval_comparison_first_profile_failure_keeps_the_other_reports() {
    let (url, server) = start_mock_server();
    let dead = dead_url();
    // `a` points at a dead endpoint; `b` and `c` at the mock.
    let config = three_profile_config(&dead, &url, &url, "eval-first-fail.toml");
    let dataset = half_accuracy_dataset("eval-first-fail-ds.json");

    let ((tcode, tstdout, tstderr), (jcode, jstdout, jstderr)) =
        run_eval_comparison(&config, &dataset, "a,b,c");

    // A failure exits 1, ahead of any accuracy gate.
    assert_eq!(tcode, 1, "stderr: {tstderr}");
    assert_eq!(jcode, 1, "stderr: {jstderr}");

    // Text: the profiles that ran keep their blocks and summary lines; the
    // failed one has no report block but is named in the summary as `failed`.
    assert!(tstdout.contains("--- b (mock) ---"), "stdout: {tstdout}");
    assert!(tstdout.contains("--- c (mock) ---"), "stdout: {tstdout}");
    assert!(!tstdout.contains("--- a (mock) ---"), "stdout: {tstdout}");
    assert!(tstdout.contains("summary:"), "stdout: {tstdout}");
    assert!(tstdout.contains("  b: 50.0%"), "stdout: {tstdout}");
    assert!(tstdout.contains("  c: 50.0%"), "stdout: {tstdout}");
    assert!(tstdout.contains("  a: failed"), "stdout: {tstdout}");
    // The error names the failed profile and the case that stopped it.
    assert!(tstderr.contains("profile 'a'"), "stderr: {tstderr}");
    assert!(tstderr.contains("case #1 failed"), "stderr: {tstderr}");

    // JSON: stdout stays a valid array; the failed profile becomes a
    // {profile, model, error} entry, the others keep their report.
    let entries: Vec<Value> = serde_json::from_str(&jstdout).expect("stdout is a JSON array");
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["profile"], "a");
    assert!(
        entries[0].get("report").is_none(),
        "failed profile has no report"
    );
    assert!(
        entries[0]["error"]
            .as_str()
            .unwrap()
            .contains("case #1 failed"),
        "error entry: {}",
        entries[0]["error"]
    );
    assert_eq!(entries[1]["profile"], "b");
    assert_eq!(entries[1]["report"]["overall"]["accuracy"], 0.5);
    assert_eq!(entries[2]["profile"], "c");
    assert_eq!(entries[2]["report"]["overall"]["accuracy"], 0.5);
    drop(server);
}

#[test]
fn eval_comparison_middle_profile_failure_keeps_the_other_reports() {
    let (url, server) = start_mock_server();
    let dead = dead_url();
    // `b` points at a dead endpoint; a profile after it must still run, so a
    // dead server does not mask the others.
    let config = three_profile_config(&url, &dead, &url, "eval-middle-fail.toml");
    let dataset = half_accuracy_dataset("eval-middle-fail-ds.json");

    let ((tcode, tstdout, tstderr), (jcode, jstdout, jstderr)) =
        run_eval_comparison(&config, &dataset, "a,b,c");

    assert_eq!(tcode, 1, "stderr: {tstderr}");
    assert_eq!(jcode, 1, "stderr: {jstderr}");

    // a and c ran; b failed. The failed profile is named in the summary.
    assert!(tstdout.contains("--- a (mock) ---"), "stdout: {tstdout}");
    assert!(tstdout.contains("--- c (mock) ---"), "stdout: {tstdout}");
    assert!(!tstdout.contains("--- b (mock) ---"), "stdout: {tstdout}");
    assert!(tstdout.contains("  a: 50.0%"), "stdout: {tstdout}");
    assert!(tstdout.contains("  c: 50.0%"), "stdout: {tstdout}");
    assert!(tstdout.contains("  b: failed"), "stdout: {tstdout}");
    assert!(tstderr.contains("profile 'b'"), "stderr: {tstderr}");
    assert!(tstderr.contains("case #1 failed"), "stderr: {tstderr}");

    let entries: Vec<Value> = serde_json::from_str(&jstdout).expect("stdout is a JSON array");
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["profile"], "a");
    assert_eq!(entries[0]["report"]["overall"]["accuracy"], 0.5);
    assert_eq!(entries[1]["profile"], "b");
    assert!(
        entries[1].get("report").is_none(),
        "failed profile has no report"
    );
    assert!(
        entries[1]["error"]
            .as_str()
            .unwrap()
            .contains("case #1 failed"),
        "error entry: {}",
        entries[1]["error"]
    );
    assert_eq!(entries[2]["profile"], "c");
    assert_eq!(entries[2]["report"]["overall"]["accuracy"], 0.5);
    drop(server);
}

#[test]
fn eval_comparison_last_profile_failure_keeps_the_other_reports() {
    let (url, server) = start_mock_server();
    let dead = dead_url();
    // `c` points at a dead endpoint; a and b run.
    let config = three_profile_config(&url, &url, &dead, "eval-last-fail.toml");
    let dataset = half_accuracy_dataset("eval-last-fail-ds.json");

    let ((tcode, tstdout, tstderr), (jcode, jstdout, jstderr)) =
        run_eval_comparison(&config, &dataset, "a,b,c");

    assert_eq!(tcode, 1, "stderr: {tstderr}");
    assert_eq!(jcode, 1, "stderr: {jstderr}");

    assert!(tstdout.contains("--- a (mock) ---"), "stdout: {tstdout}");
    assert!(tstdout.contains("--- b (mock) ---"), "stdout: {tstdout}");
    assert!(!tstdout.contains("--- c (mock) ---"), "stdout: {tstdout}");
    assert!(tstdout.contains("  a: 50.0%"), "stdout: {tstdout}");
    assert!(tstdout.contains("  b: 50.0%"), "stdout: {tstdout}");
    assert!(tstdout.contains("  c: failed"), "stdout: {tstdout}");
    assert!(tstderr.contains("profile 'c'"), "stderr: {tstderr}");
    assert!(tstderr.contains("case #1 failed"), "stderr: {tstderr}");

    let entries: Vec<Value> = serde_json::from_str(&jstdout).expect("stdout is a JSON array");
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["profile"], "a");
    assert_eq!(entries[1]["profile"], "b");
    assert_eq!(entries[2]["profile"], "c");
    assert!(
        entries[2].get("report").is_none(),
        "failed profile has no report"
    );
    assert!(
        entries[2]["error"]
            .as_str()
            .unwrap()
            .contains("case #1 failed"),
        "error entry: {}",
        entries[2]["error"]
    );
    drop(server);
}

#[test]
fn eval_failure_exit_code_outranks_the_min_accuracy_gate() {
    let (url, server) = start_mock_server();
    let dead = dead_url();
    // `a` is dead; b and c reach 50%, below the required 60%. The failure must
    // exit 1, not the accuracy gate's 5, and the accuracy gate must not run.
    let config = three_profile_config(&dead, &url, &url, "eval-priority.toml");
    let dataset = half_accuracy_dataset("eval-priority-ds.json");

    let (code, _stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--profile",
        "a,b,c",
        "--min-accuracy",
        "0.6",
    ]);

    assert_eq!(
        code, 1,
        "a failure outranks the accuracy gate: stderr: {stderr}"
    );
    assert!(stderr.contains("profile 'a'"), "stderr: {stderr}");
    // The accuracy gate is never reached, so its message is absent.
    assert!(
        !stderr.contains("below the required"),
        "accuracy gate should not run after a failure: {stderr}"
    );
    drop(server);
}

#[test]
fn eval_min_accuracy_below_threshold_exits_5_with_the_report() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let dataset = half_accuracy_dataset("eval-min-below.json");

    // Accuracy is 50%; requiring 60% fails the gate with exit code 5, but the
    // report is still printed so CI can show what regressed.
    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
        "--min-accuracy",
        "0.6",
    ]);

    assert_eq!(code, 5, "stderr: {stderr}");
    // Unrounded, so the achieved accuracy and the required minimum are never
    // printed equal while the first is still below the second.
    assert!(
        stderr.contains("accuracy 0.5 is below the required 0.6"),
        "stderr: {stderr}"
    );
    assert!(
        stdout.contains("eval: 2 inputs, 2 answers"),
        "the report is still printed: {stdout}"
    );
    drop(server);
}

#[test]
fn eval_min_accuracy_met_exactly_exits_0() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let dataset = half_accuracy_dataset("eval-min-exact.json");

    // Requiring exactly the achieved accuracy (50%) passes: the gate is `<`,
    // not `<=`, so meeting the threshold is not a failure.
    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
        "--min-accuracy",
        "0.5",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stderr, "", "a met threshold prints nothing on stderr");
    assert!(
        stdout.contains("eval: 2 inputs, 2 answers"),
        "stdout: {stdout}"
    );
    drop(server);
}

#[test]
fn eval_min_accuracy_never_contradicts_itself_on_a_repeating_fraction() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    // Two of three cases match the mock (the third expects billing but the mock
    // returns sales), so the accuracy is 2/3. A threshold of 0.6667 is
    // plausible, and rounding to four decimals would print the achieved
    // accuracy and the required minimum as the same 0.6667 even though the
    // first is below the second. Unrounded values stay distinct.
    let dataset = eval_dataset_file(
        "eval-min-two-thirds.json",
        r#"[
            { "input": "My router keeps dropping the connection.",
              "expected": { "department": "technical" } },
            { "input": "My invoice shows the wrong amount.",
              "expected": { "department": "billing" } },
            { "input": "I was billed twice for the same invoice.",
              "expected": { "department": "billing" } }
        ]"#,
    );

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
        "--min-accuracy",
        "0.6667",
    ]);

    assert_eq!(code, 5, "stderr: {stderr}");
    assert!(
        stderr.contains("accuracy 0.6666666666666666 is below the required 0.6667"),
        "stderr: {stderr}"
    );
    // The report is still printed even though the gate fails.
    assert!(!stdout.trim().is_empty(), "stdout should carry the report");
    drop(server);
}

#[test]
fn eval_min_accuracy_gate_says_once_per_run_and_keeps_json_valid_in_comparison() {
    let (url, server) = start_mock_server();
    let config = comparison_config(&url, "eval-cmp-gate-once.toml");
    let dataset = no_expected_dataset("eval-cmp-gate-once-ds.json");

    // The dataset carries no expected answer for either profile, so the gate
    // cannot be met. The message is said once for the whole run, not once per
    // profile, and the run exits 5.
    let base = vec![
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--profile",
        "a,b",
        "--min-accuracy",
        "0.6",
    ];
    let text = run_rone(&base);
    assert_eq!(text.0, 5, "stderr: {}", text.2);
    assert_eq!(
        text.2
            .matches("no expected answers: the accuracy gate cannot be met")
            .count(),
        1,
        "the gate message is said once, not per profile: {}",
        text.2
    );

    // --json: stdout stays a valid array (both profiles reported, each with an
    // overall total of 0) even though the gate still exits 5.
    let mut json_args = base.clone();
    json_args.push("--json");
    let json = run_rone(&json_args);
    assert_eq!(json.0, 5, "stderr: {}", json.2);
    let entries: Vec<Value> = serde_json::from_str(&json.1).expect("stdout is a JSON array");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["report"]["overall"]["total"], 0);
    assert_eq!(entries[1]["report"]["overall"]["total"], 0);
    drop(server);
}

#[test]
fn eval_resolves_every_profile_before_sending_anything() {
    // Profile `a` points at a dead endpoint. If profiles were resolved lazily
    // during execution, `a`'s dataset would be sent first and the run would
    // fail on the connection instead. Resolving every profile up front makes
    // the unknown name `typo` fail before anything is sent — so the error names
    // the profile, not the connection, and nothing is printed.
    let dead = dead_url();
    let config = comparison_config(&dead, "eval-cmp-badprofile.toml");
    let dataset = half_accuracy_dataset("eval-cmp-badprofile-ds.json");

    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--profile",
        "a,typo",
    ]);

    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(
        stderr.contains("unknown profile 'typo'"),
        "the unknown profile fails, not the dead connection: {stderr}"
    );
    assert!(stdout.is_empty(), "nothing ran, so no report: {stdout}");
}

#[test]
fn eval_report_says_no_expected_answers_when_dataset_has_none() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let dataset = no_expected_dataset("eval-noexp.json");

    // No case carries an expected answer, so there is nothing to match: the
    // report says so instead of claiming every answer matched.
    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
    ]);

    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("no expected answers"), "stdout: {stdout}");
    assert!(
        !stdout.contains("all answers match"),
        "nothing matched, so the report must not claim a match: {stdout}"
    );
    drop(server);
}

#[test]
fn eval_min_accuracy_with_no_expected_answers_exits_5() {
    let (url, server) = start_mock_server();
    let config = empty_config();
    let dataset = no_expected_dataset("eval-noexp-min.json");

    // The accuracy gate cannot be met when no case carries an expected answer:
    // exit 5 with a dedicated message, and the report is still printed.
    let (code, stdout, stderr) = run_rone(&[
        "--config",
        config.to_str().unwrap(),
        "eval",
        "--preset",
        "triage",
        "--file",
        dataset.to_str().unwrap(),
        "--base-url",
        &url,
        "--model",
        "mock",
        "--min-accuracy",
        "0.6",
    ]);

    assert_eq!(code, 5, "stderr: {stderr}");
    assert!(
        stderr.contains("no expected answers: the accuracy gate cannot be met"),
        "stderr: {stderr}"
    );
    assert!(
        stdout.contains("no expected answers"),
        "the report is still printed: {stdout}"
    );
    drop(server);
}

#[test]
fn eval_comparison_with_no_expected_answers_shows_na_in_summary() {
    let (url, server) = start_mock_server();
    let config = comparison_config(&url, "eval-noexp-cmp.toml");
    let dataset = no_expected_dataset("eval-noexp-cmp-ds.json");

    // Both profiles run the same dataset, which carries no expected answer, so
    // neither can be measured: the summary shows n/a for each.
    let (text, json) = run_eval_comparison(&config, &dataset, "a,b");

    assert_eq!(text.0, 0, "stderr: {}", text.2);
    assert!(text.1.contains("  a: n/a"), "stdout: {}", text.1);
    assert!(text.1.contains("  b: n/a"), "stdout: {}", text.1);
    assert!(
        text.1.contains("no expected answers"),
        "each block says there is nothing to match: {}",
        text.1
    );

    // JSON still reports both profiles, each with an overall total of 0.
    assert_eq!(json.0, 0, "stderr: {}", json.2);
    let entries: Vec<Value> = serde_json::from_str(&json.1).expect("stdout is a JSON array");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["report"]["overall"]["total"], 0);
    assert_eq!(entries[1]["report"]["overall"]["total"], 0);
    drop(server);
}
