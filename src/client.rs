//! The HTTP side of the binary: one client shared by the CLI, the MCP tools
//! and the embedded console.
//!
//! The library (`rone`) stays free of HTTP — everything that talks to a
//! `/v1/systemone` endpoint lives here. [`run_request`] carries the send
//! chain (POST the request, extract the answers, check the confidence
//! threshold, retrying retryable failures), [`run_preset`] adds the build on
//! top for a single input, and [`run_all`] runs many inputs with bounded
//! concurrency. The three façades cannot drift apart, and the
//! `reqwest::Client` is built once so its connection pool is shared.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use rone::config::Target;
use rone::{Preset, below_threshold, build_request, extract_answers, parse_endpoint_response};

/// The User-Agent for the HTTP requests that need one: GitHub's API rejects
/// requests without it. [`get_json`] sets it; the `/v1/systemone` endpoint
/// does not require one, so [`run_preset`] does not set it.
pub(crate) const USER_AGENT: &str = concat!("rone/", env!("CARGO_PKG_VERSION"));

/// The process-wide reqwest client, built on first use. Building it once
/// means connections are reused across requests — this is what the
/// concurrent batch (#28) will rely on.
static CLIENT: OnceLock<Result<reqwest::Client, reqwest::Error>> = OnceLock::new();

/// The shared HTTP client, built on first call.
fn http() -> Result<&'static reqwest::Client> {
    CLIENT
        .get_or_init(|| reqwest::Client::builder().build())
        .as_ref()
        .map_err(|err| anyhow::anyhow!("failed to build the HTTP client: {err}"))
}

/// The full URL of the /v1/systemone endpoint for a base URL.
pub(crate) fn request_url(base_url: &str) -> String {
    format!("{}/systemone", base_url.trim_end_matches('/'))
}

/// The delay before the first retry. It doubles per attempt and is capped,
/// so a stubborn endpoint is given patience without waiting forever.
const RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
/// The longest wait between two attempts, however many retries are set.
const RETRY_MAX_DELAY: Duration = Duration::from_secs(4);

/// How long to wait before attempt number `attempt` (0 = the first retry).
fn retry_delay(attempt: u32) -> Duration {
    RETRY_BASE_DELAY
        .saturating_mul(2u32.saturating_pow(attempt))
        .min(RETRY_MAX_DELAY)
}

/// Whether a failed status is worth retrying: rate limiting or a server
/// error. Other client errors are the caller's fault, and retrying them
/// would only burn the retries.
fn retryable_status(status: reqwest::StatusCode) -> bool {
    status.as_u16() == 429 || status.is_server_error()
}

/// The result of running one preset on one input.
#[derive(Debug)]
pub(crate) struct RunOutcome {
    /// The answers extracted from the endpoint response.
    pub answers: BTreeMap<String, Value>,
    /// How long the request took, measured around the send.
    pub elapsed: Duration,
    /// The answers below the profile's confidence threshold, as
    /// (answer id, confidence) pairs; empty when no threshold is set.
    /// The façades format the warnings their own way.
    pub below: Vec<(String, Option<f64>)>,
}

/// Run one pre-built request through the endpoint: POST it to
/// `{base_url}/systemone`, extract the answers and check the confidence
/// threshold. The caller builds the request with [`rone::build_request`];
/// keeping the build outside lets a façade that already built the request
/// (the console's dry-run and its 400 classification) send the very same
/// request instead of building it twice.
///
/// `retries` is how many extra attempts a retryable failure gets: a network
/// error, a 429 or a 5xx is waited out ([`retry_delay`]) and attempted
/// again. Anything else — another client error, or the retries running out —
/// fails the request outright. The elapsed time includes the retry waits.
pub(crate) async fn run_request(
    target: &Target,
    request: &Value,
    retries: u32,
) -> Result<RunOutcome> {
    let client = http()?;
    let url = request_url(&target.base_url);
    let started = Instant::now();
    let mut attempt = 0;
    loop {
        let mut req = client.post(&url).json(&request);
        // An empty key means "no key": never send an empty Bearer header.
        if let Some(key) = target.api_key.as_deref().filter(|key| !key.is_empty()) {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        // The timeout is per request, so the shared client carries none of
        // its own and every profile controls its own patience.
        if let Some(seconds) = target.timeout {
            req = req.timeout(Duration::from_secs(seconds));
        }
        let sent = async {
            let resp = req
                .send()
                .await
                .with_context(|| format!("failed to reach {url}"))?;
            let status = resp.status();
            let body = resp
                .text()
                .await
                .with_context(|| format!("failed to read the response from {url}"))?;
            Ok::<(reqwest::StatusCode, String), anyhow::Error>((status, body))
        }
        .await;
        let (status, body) = match sent {
            Ok(sent) => sent,
            // A network error is retryable like a 5xx: the endpoint may be
            // briefly unreachable.
            Err(_) if attempt < retries => {
                tokio::time::sleep(retry_delay(attempt)).await;
                attempt += 1;
                continue;
            }
            Err(err) => return Err(err),
        };
        if !status.is_success() && retryable_status(status) && attempt < retries {
            tokio::time::sleep(retry_delay(attempt)).await;
            attempt += 1;
            continue;
        }
        let response =
            parse_endpoint_response(&url, status.is_success(), &status.to_string(), &body)?;
        let elapsed = started.elapsed();
        let answers = extract_answers(&response);
        let below = match target.min_confidence {
            Some(min) => below_threshold(&answers, min),
            None => Vec::new(),
        };
        return Ok(RunOutcome {
            answers,
            elapsed,
            below,
        });
    }
}

/// Run one preset on one input: build the request, then [`run_request`] it
/// with no retries. The single-input façades (`rone ask`, the MCP `ask`
/// tool) call this; the console and the batch run pre-build requests and
/// call [`run_request`] directly.
pub(crate) async fn run_preset(
    target: &Target,
    state: &str,
    preset: &Preset,
    vars: &BTreeMap<String, String>,
) -> Result<RunOutcome> {
    let request = build_request(&target.model, state, preset, vars)?;
    run_request(target, &request, 0).await
}

/// How a batch run is paced.
pub(crate) struct RunAllOpts {
    /// At most this many requests in flight at once; 1 means sequential.
    pub concurrency: usize,
    /// Extra attempts per input for retryable failures (see [`run_request`]).
    pub retries: u32,
    /// Stop starting new requests once one fails: later inputs come back as
    /// [`RunSlot::NotSent`] instead of being sent.
    pub stop_on_error: bool,
}

/// The fate of one input of a batch run.
#[derive(Debug)]
pub(crate) enum RunSlot {
    /// The request succeeded, after its retries if any.
    Done(RunOutcome),
    /// The request failed, after its retries. The façades report or mark it.
    Failed(anyhow::Error),
    /// Never sent: an earlier input failed and the run stopped early.
    NotSent,
}

/// Run many inputs through one preset with bounded concurrency.
///
/// Every request is built before the first send: the only build failure is
/// an unknown `{{variable}}`, which does not depend on the input, so it
/// surfaces once with its own message instead of being wrapped per input.
/// At most `opts.concurrency` requests are in flight at once, and requests
/// start in input order: permits are taken by the spawn loop, which walks the
/// inputs in order, so even a concurrency of 1 processes them strictly one
/// after another. When `opts.stop_on_error` is set, the first failure stops
/// new requests from starting and later inputs come back [`RunSlot::NotSent`].
/// One slot per input is returned, in input order whatever the completion
/// order.
pub(crate) async fn run_all(
    target: &Target,
    states: &[String],
    preset: &Preset,
    vars: &BTreeMap<String, String>,
    opts: &RunAllOpts,
) -> Result<Vec<RunSlot>> {
    let requests: Vec<Value> = states
        .iter()
        .map(|state| build_request(&target.model, state, preset, vars))
        .collect::<Result<Vec<Value>>>()?;

    let semaphore = Arc::new(tokio::sync::Semaphore::new(opts.concurrency.max(1)));
    let aborted = Arc::new(AtomicBool::new(false));
    let target = Arc::new(target.clone());
    let retries = opts.retries;
    let stop_on_error = opts.stop_on_error;
    let mut slots: Vec<Option<RunSlot>> = Vec::with_capacity(states.len());
    slots.resize_with(states.len(), Default::default);
    let mut set = tokio::task::JoinSet::new();
    for (index, request) in requests.into_iter().enumerate() {
        // Take the permit here in the spawn loop, so requests start in input
        // order even when the runtime polls the tasks out of order. The loop
        // blocks while all permits are in flight, which is the bound itself.
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        // A failure may have landed while this input waited for a permit:
        // never start a request after the abort.
        if stop_on_error && aborted.load(Ordering::Relaxed) {
            drop(permit);
            slots[index] = Some(RunSlot::NotSent);
            continue;
        }
        let aborted = aborted.clone();
        let target = target.clone();
        set.spawn(async move {
            let _permit = permit;
            match run_request(&target, &request, retries).await {
                Ok(run) => (index, RunSlot::Done(run)),
                Err(err) => {
                    if stop_on_error {
                        aborted.store(true, Ordering::Relaxed);
                    }
                    (index, RunSlot::Failed(err))
                }
            }
        });
    }
    while let Some(joined) = set.join_next().await {
        let (index, slot) = joined.context("a batch task panicked")?;
        slots[index] = Some(slot);
    }
    Ok(slots
        .into_iter()
        .map(|slot| slot.expect("every input got a slot"))
        .collect())
}

/// GET a JSON document, adding a Bearer header when an API key is set.
/// Used by the CLI for the GitHub upgrade check and `rone models`.
pub(crate) async fn get_json<T: serde::de::DeserializeOwned>(
    url: &str,
    api_key: Option<&str>,
    timeout: Option<u64>,
) -> Result<T> {
    let client = http()?;
    let mut request = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(timeout.unwrap_or(30)));
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    let status = response.status();
    if !status.is_success() {
        bail!("server returned {status}");
    }
    Ok(response.json().await?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use serde_json::{Value, json};

    use rone::config::Target;
    use rone::{Preset, QuestionDef, QuestionType};

    use super::{RunAllOpts, RunSlot, http, request_url, run_all, run_preset};

    /// A fake `/v1/systemone` endpoint on a random port. Every request is
    /// recorded — its headers and its `state` — and answered through
    /// `reply`: the state, and how many requests carrying that state have
    /// arrived so far (1 for the first), so a test can fail the first
    /// attempts and then succeed.
    struct FakeEndpoint {
        base_url: String,
        headers: Arc<Mutex<Vec<HeaderMap>>>,
        states: Arc<Mutex<Vec<String>>>,
    }

    async fn fake_endpoint<F>(reply: F) -> FakeEndpoint
    where
        F: Fn(&str, usize) -> (u16, Value) + Clone + Send + Sync + 'static,
    {
        let headers: Arc<Mutex<Vec<HeaderMap>>> = Arc::new(Mutex::new(Vec::new()));
        let states: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let attempts: Arc<Mutex<BTreeMap<String, usize>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let app = {
            let captured_headers = headers.clone();
            let captured_states = states.clone();
            let captured_attempts = attempts.clone();
            axum::Router::new().route(
                "/systemone",
                post(move |request_headers: HeaderMap, body: Json<Value>| {
                    let captured_headers = captured_headers.clone();
                    let captured_states = captured_states.clone();
                    let captured_attempts = captured_attempts.clone();
                    let reply = reply.clone();
                    async move {
                        captured_headers
                            .lock()
                            .expect("capture lock poisoned")
                            .push(request_headers);
                        let state = body
                            .0
                            .get("state")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        captured_states
                            .lock()
                            .expect("capture lock poisoned")
                            .push(state.clone());
                        let attempt = {
                            let mut counts = captured_attempts.lock().expect("lock poisoned");
                            let count = counts.entry(state.clone()).or_insert(0);
                            *count += 1;
                            *count
                        };
                        let (status, body) = reply(&state, attempt);
                        (
                            StatusCode::from_u16(status).expect("valid status"),
                            Json(body),
                        )
                    }
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake endpoint");
        let port = listener.local_addr().expect("local address").port();
        // Bound before spawn: the OS queues incoming connections until the
        // server starts accepting, so there is no race with the request.
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve the fake endpoint");
        });
        FakeEndpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            headers,
            states,
        }
    }

    /// A reply that always succeeds, echoing the state as the answer choice
    /// so a test can tell the inputs apart.
    fn echo_state(state: &str, _attempt: usize) -> (u16, Value) {
        (200, json!({ "answers": { "q1": { "choice": state } } }))
    }

    /// A reply that answers 500 for the state `boom`, and succeeds otherwise.
    fn fail_boom(state: &str, _attempt: usize) -> (u16, Value) {
        if state == "boom" {
            (500, json!({ "error": "boom" }))
        } else {
            (200, json!({ "answers": {} }))
        }
    }

    fn target(base_url: &str, api_key: Option<&str>, min_confidence: Option<f64>) -> Target {
        Target {
            base_url: base_url.to_string(),
            model: "mock".to_string(),
            min_confidence,
            api_key: api_key.map(str::to_string),
            timeout: None,
        }
    }

    /// One noul question, enough for a request to build.
    fn preset() -> Preset {
        Preset {
            questions: [(
                "q1".to_string(),
                QuestionDef {
                    kind: QuestionType::Noul,
                    instructions: "decide".to_string(),
                    options: Vec::new(),
                    criteria: Default::default(),
                    levels: Vec::new(),
                },
            )]
            .into(),
        }
    }

    #[test]
    fn request_url_appends_the_endpoint() {
        assert_eq!(
            request_url("http://127.0.0.1:8123/v1"),
            "http://127.0.0.1:8123/v1/systemone"
        );
    }

    #[test]
    fn request_url_strips_trailing_slashes() {
        assert_eq!(
            request_url("http://127.0.0.1:8123/v1///"),
            "http://127.0.0.1:8123/v1/systemone"
        );
    }

    #[test]
    fn http_client_is_built_once_and_shared() {
        let first = http().expect("the client builds");
        let second = http().expect("the client builds");
        assert!(std::ptr::eq(first, second), "the client must be shared");
    }

    #[test]
    fn retry_delay_doubles_and_is_capped() {
        assert_eq!(super::retry_delay(0), std::time::Duration::from_millis(500));
        assert_eq!(super::retry_delay(1), std::time::Duration::from_secs(1));
        assert_eq!(super::retry_delay(2), std::time::Duration::from_secs(2));
        assert_eq!(super::retry_delay(3), std::time::Duration::from_secs(4));
        assert_eq!(
            super::retry_delay(10),
            std::time::Duration::from_secs(4),
            "the delay is capped however high the attempt number"
        );
    }

    #[tokio::test]
    async fn run_preset_sends_no_bearer_header_for_an_empty_key() {
        let endpoint = fake_endpoint(echo_state).await;
        let target = target(&endpoint.base_url, Some(""), None);
        run_preset(&target, "state", &preset(), &Default::default())
            .await
            .expect("the run succeeds");
        let headers = endpoint.headers.lock().expect("capture lock poisoned");
        assert!(
            headers[0].get("authorization").is_none(),
            "an empty key must not send an empty Bearer header, got {:?}",
            headers[0].get("authorization")
        );
    }

    #[tokio::test]
    async fn run_preset_sends_the_key_as_a_bearer_header() {
        let endpoint = fake_endpoint(echo_state).await;
        let target = target(&endpoint.base_url, Some("secret"), None);
        run_preset(&target, "state", &preset(), &Default::default())
            .await
            .expect("the run succeeds");
        let headers = endpoint.headers.lock().expect("capture lock poisoned");
        assert_eq!(
            headers[0]
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer secret")
        );
    }

    #[tokio::test]
    async fn run_preset_reports_answers_below_the_threshold() {
        let endpoint = fake_endpoint(|_, _| {
            (
                200,
                json!({
                    "answers": { "q1": { "confidence": 0.5 }, "q2": { "confidence": 0.9 } }
                }),
            )
        })
        .await;
        let target = target(&endpoint.base_url, None, Some(0.8));
        let run = run_preset(&target, "state", &preset(), &Default::default())
            .await
            .expect("the run succeeds");
        assert_eq!(
            run.below,
            vec![("q1".to_string(), Some(0.5))],
            "only q1 is below 0.8; q2 is above"
        );
    }

    #[tokio::test]
    async fn run_all_returns_one_slot_per_input_in_input_order() {
        let endpoint = fake_endpoint(echo_state).await;
        let target = target(&endpoint.base_url, None, None);
        let states: Vec<String> = (0..6).map(|i| format!("input {i}")).collect();
        let slots = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 4,
                retries: 0,
                stop_on_error: false,
            },
        )
        .await
        .expect("the run succeeds");
        assert_eq!(slots.len(), states.len());
        for (index, slot) in slots.iter().enumerate() {
            match slot {
                RunSlot::Done(run) => {
                    let expected = format!("input {index}");
                    let choice = run
                        .answers
                        .get("q1")
                        .and_then(|answer| answer.get("choice"))
                        .and_then(Value::as_str);
                    assert_eq!(
                        choice,
                        Some(expected.as_str()),
                        "slots keep the input order whatever the completion order"
                    );
                }
                _ => panic!("input {index} should have succeeded"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_all_starts_requests_in_input_order_at_concurrency_one() {
        // Multi-threaded on purpose: when tasks take their permit themselves
        // they race for it, so only permits taken by the spawn loop — which
        // walks the inputs in order — pin the arrival order here.
        let endpoint = fake_endpoint(echo_state).await;
        let target = target(&endpoint.base_url, None, None);
        let states: Vec<String> = (0..20).map(|i| format!("input {i}")).collect();
        run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 1,
                retries: 0,
                stop_on_error: false,
            },
        )
        .await
        .expect("the run succeeds");
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert_eq!(
            *seen, states,
            "at concurrency 1 the requests must reach the endpoint in input order"
        );
    }

    #[tokio::test]
    async fn run_all_stops_early_when_an_input_fails_and_stopping_is_on() {
        let endpoint = fake_endpoint(fail_boom).await;
        let target = target(&endpoint.base_url, None, None);
        let states: Vec<String> = ["a", "boom", "c", "d"].map(str::to_string).into();
        let slots = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 1,
                retries: 0,
                stop_on_error: true,
            },
        )
        .await
        .expect("the run succeeds");
        assert!(matches!(slots[0], RunSlot::Done(_)));
        assert!(matches!(slots[1], RunSlot::Failed(_)));
        assert!(
            matches!(slots[2], RunSlot::NotSent),
            "c must not be sent after the failure"
        );
        assert!(
            matches!(slots[3], RunSlot::NotSent),
            "d must not be sent after the failure"
        );
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert_eq!(
            seen.len(),
            2,
            "only a and boom reached the endpoint, got {seen:?}"
        );
    }

    #[tokio::test]
    async fn run_all_keeps_going_past_a_failure_when_stopping_is_off() {
        let endpoint = fake_endpoint(fail_boom).await;
        let target = target(&endpoint.base_url, None, None);
        let states: Vec<String> = ["a", "boom", "c"].map(str::to_string).into();
        let slots = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 1,
                retries: 0,
                stop_on_error: false,
            },
        )
        .await
        .expect("the run succeeds");
        assert!(matches!(slots[0], RunSlot::Done(_)));
        assert!(matches!(slots[1], RunSlot::Failed(_)));
        assert!(matches!(slots[2], RunSlot::Done(_)));
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert_eq!(
            *seen,
            vec!["a".to_string(), "boom".to_string(), "c".to_string()],
            "every input is sent when the run does not stop on error"
        );
    }

    #[tokio::test]
    async fn run_all_retries_retryable_statuses_until_they_succeed() {
        // "flaky" answers 500 twice, then succeeds: two retries carry it.
        let endpoint = fake_endpoint(|state, attempt| {
            if state == "flaky" && attempt < 3 {
                (500, json!({ "error": "try again" }))
            } else {
                (200, json!({ "answers": {} }))
            }
        })
        .await;
        let target = target(&endpoint.base_url, None, None);
        let states = vec!["flaky".to_string()];
        let slots = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 1,
                retries: 2,
                stop_on_error: false,
            },
        )
        .await
        .expect("the run succeeds");
        assert!(matches!(slots[0], RunSlot::Done(_)));
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert_eq!(
            seen.len(),
            3,
            "three attempts: the two 500s, then the success"
        );
    }

    #[tokio::test]
    async fn run_all_stops_retrying_when_the_retries_run_out() {
        let endpoint = fake_endpoint(|_, _| (500, json!({ "error": "always" }))).await;
        let target = target(&endpoint.base_url, None, None);
        let states = vec!["doomed".to_string()];
        let slots = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 1,
                retries: 1,
                stop_on_error: false,
            },
        )
        .await
        .expect("the run succeeds");
        assert!(matches!(slots[0], RunSlot::Failed(_)));
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert_eq!(seen.len(), 2, "the first attempt plus one retry");
    }

    #[tokio::test]
    async fn run_all_does_not_retry_a_client_error() {
        let endpoint = fake_endpoint(|_, _| (400, json!({ "error": "bad input" }))).await;
        let target = target(&endpoint.base_url, None, None);
        let states = vec!["bad".to_string()];
        let slots = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 1,
                retries: 3,
                stop_on_error: false,
            },
        )
        .await
        .expect("the run succeeds");
        assert!(matches!(slots[0], RunSlot::Failed(_)));
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert_eq!(
            seen.len(),
            1,
            "a 400 is the caller's fault: one attempt only"
        );
    }

    #[tokio::test]
    async fn run_all_fails_before_sending_on_an_unknown_variable() {
        let endpoint = fake_endpoint(echo_state).await;
        let target = target(&endpoint.base_url, None, None);
        let states = vec!["a".to_string()];
        let mut broken = preset();
        broken.questions.get_mut("q1").expect("q1").instructions = "decide {{missing}}".to_string();
        let error = run_all(
            &target,
            &states,
            &broken,
            &Default::default(),
            &RunAllOpts {
                concurrency: 2,
                retries: 0,
                stop_on_error: false,
            },
        )
        .await
        .expect_err("the unknown variable must fail the build");
        assert!(
            format!("{error:#}").contains("unknown variable '{missing}'"),
            "the error keeps the build message, got {error:#}"
        );
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert!(seen.is_empty(), "nothing may be sent when a build fails");
    }
}
