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
use std::error::Error as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use rone::config::Target;
use rone::{
    BatchEntry, Preset, below_threshold, build_request, extract_answers, mask_url_credentials,
    parse_endpoint_response,
};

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
/// The longest wait a server's `Retry-After` header can impose, so a large
/// header cannot stall a batch run.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(10);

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

/// The batch's stop signal for one run: a flag saying an earlier input has
/// failed, plus a notifier so a request waiting out a retry delay can be
/// cut short instead of sleeping through the whole delay.
pub(crate) struct BatchSignal {
    stopped: AtomicBool,
    notify: tokio::sync::Notify,
}

impl BatchSignal {
    fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// Whether a failure has landed and the run is stopping.
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Raise the flag and wake anything waiting on it. Returns whether this
    /// call is the first, so only the first failure triggers the wake-up.
    fn trigger(&self) -> bool {
        let was = self.stopped.swap(true, Ordering::AcqRel);
        self.notify.notify_waiters();
        !was
    }

    /// Wait up to `delay`, returning true as soon as the run stops instead
    /// of sleeping the whole delay.
    async fn wait(&self, delay: Duration) -> bool {
        // Register the waiter before checking the flag: a failure landing in
        // between would still wake us instead of being missed.
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.stopped() {
            return true;
        }
        tokio::select! {
            _ = &mut notified => true,
            _ = tokio::time::sleep(delay) => self.stopped(),
        }
    }
}

/// Whether the batch has asked a request that is still retrying to stop,
/// because an earlier input has already failed.
fn stopped(abort: Option<&BatchSignal>) -> bool {
    abort.is_some_and(|signal| signal.stopped())
}

/// Wait out a retry delay. Returns true when the delay elapsed without the
/// batch stopping, so the retry goes ahead; false when the run stopped
/// mid-wait and the retry must be dropped.
async fn await_retry(abort: Option<&BatchSignal>, delay: Duration) -> bool {
    match abort {
        Some(signal) => !signal.wait(delay).await,
        None => {
            tokio::time::sleep(delay).await;
            true
        }
    }
}

/// Whether a send failure is worth retrying: a connection that could not be
/// established, or a connection the server cut before the answer was
/// complete — both are transient endpoint problems. A timeout or a
/// malformed URL is the caller's problem, and retrying it would only burn
/// the retries.
fn retryable_send_error(err: &reqwest::Error) -> bool {
    if err.is_connect() {
        return true;
    }
    // A mid-response cut surfaces as a plain request error; walk the source
    // chain to find it.
    let mut source = err.source();
    while let Some(cause) = source {
        if cause
            .to_string()
            .contains("connection closed before message completed")
        {
            return true;
        }
        source = cause.source();
    }
    false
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
/// `retries` is how many extra attempts a retryable failure gets: a
/// connection error, a connection the server cut before the answer was
/// complete, a 429 or a 5xx is waited out ([`retry_delay`], or the server's
/// `Retry-After` when it sends one, capped) and attempted again. Anything
/// else — a timeout, a malformed URL, another client error, or the retries
/// running out — fails the request outright. `abort` lets a batch cut a
/// request short once an earlier input has failed: a retry wait is
/// interrupted and the attempt dropped instead of sleeping through it. The
/// elapsed time includes the retry waits.
pub(crate) async fn run_request(
    target: &Target,
    request: &Value,
    retries: u32,
    abort: Option<&BatchSignal>,
) -> Result<RunOutcome> {
    let client = http()?;
    let url = request_url(&target.base_url);
    // Error messages quote the URL, so it is shown with its credentials
    // masked; the request itself still uses the real URL.
    let display_url = mask_url_credentials(&url);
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
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(err) => {
                // Connection problems are retried, like a 5xx: the endpoint
                // may be briefly unreachable or cut the connection before
                // the answer is complete. A timeout or a malformed URL is
                // the caller's problem, and retrying it would only burn the
                // retries.
                if attempt < retries
                    && retryable_send_error(&err)
                    && !stopped(abort)
                    && await_retry(abort, retry_delay(attempt)).await
                {
                    attempt += 1;
                    continue;
                }
                // A reqwest error repeats the request URL in its message. Drop
                // it so the error quotes only the masked display URL we control;
                // reqwest already moves URL credentials to an auth header, so the
                // URL it would print carries none, but keeping a single masked URL
                // is clearer and stays safe if that ever changes.
                return Err(anyhow::Error::new(err.without_url())
                    .context(format!("failed to reach {display_url}")));
            }
        };
        let status = resp.status();
        // A rate limit or server error is worth another attempt; honour the
        // server's Retry-After when it sends one, capped so a long header
        // cannot stall the run.
        if !status.is_success() && retryable_status(status) && attempt < retries && !stopped(abort)
        {
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok());
            let delay = retry_after
                .map(|seconds| Duration::from_secs(seconds).min(RETRY_AFTER_MAX))
                .unwrap_or_else(|| retry_delay(attempt));
            // The wait is cut short when the batch stops; an interrupted
            // retry falls through to the parse below, which fails the input
            // exactly like running the retries out would.
            if await_retry(abort, delay).await {
                attempt += 1;
                continue;
            }
        }
        let body = match resp.text().await {
            Ok(body) => body,
            Err(err) => {
                // Same as above: the error may carry the URL, so strip it and
                // quote the masked display URL in the context.
                return Err(anyhow::Error::new(err.without_url())
                    .context(format!("failed to read the response from {display_url}")));
            }
        };
        // A failure quotes the response body in its error message, and some
        // endpoints echo the API key back ("Incorrect API key provided: …").
        // Redact it so the key never surfaces in a CLI error, an MCP result or
        // the console. A success is parsed as JSON and never quoted, so its
        // body is left untouched.
        let body = if status.is_success() {
            body
        } else if let Some(key) = target.api_key.as_deref().filter(|key| !key.is_empty()) {
            redact_key_in_body(&body, key)
        } else {
            body
        };
        let response = match parse_endpoint_response(
            &display_url,
            status.is_success(),
            &status.to_string(),
            &body,
        ) {
            Ok(response) => response,
            Err(err) => {
                // Parsing decodes the JSON escapes, so a key the server echoed
                // back in a unicode escape (backslash u 002F) or partial-escape
                // form is reconstructed inside the message, past the raw-body
                // redaction above. Mask the key in the final message too, in
                // its raw and serde_json-escaped spellings.
                return Err(
                    match target.api_key.as_deref().filter(|key| !key.is_empty()) {
                        Some(key) => redact_error_key(err, key),
                        None => err,
                    },
                );
            }
        };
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

/// Replace every spelling of an API key in a response body with `***`, so an
/// endpoint that echoes the key back cannot leak it into an error message.
/// Both the raw key and its JSON-escaped spelling are replaced, because a
/// server may embed the key inside a JSON string and escape `/` as `\/`, `"`
/// as `\"` and `\` as `\\` (PHP's JSON encoder escapes `/` by default).
fn redact_key_in_body(body: &str, key: &str) -> String {
    body.replace(key, "***")
        .replace(&escape_json_specials(key), "***")
}

/// The key with the characters JSON escapes inside a string (`\`, `"`, `/`)
/// written in their escaped form, so an escaped copy of the key can be found
/// and redacted.
fn escape_json_specials(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for c in key.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '/' => out.push_str("\\/"),
            _ => out.push(c),
        }
    }
    out
}

/// Mask an API key out of an error message. [`parse_endpoint_response`] decodes
/// the response JSON, which reconstructs a key the server echoed back in a
/// unicode escape (backslash u 002F) or partial-escape form, so the raw-body redaction
/// cannot see it. Both the raw key and the key as serde_json writes it (`"` and
/// `\` escaped, `/` left alone) are replaced.
fn redact_error_key(err: anyhow::Error, key: &str) -> anyhow::Error {
    let message = format!("{err:#}");
    let redacted = message
        .replace(key, "***")
        .replace(&escape_serde_json(key), "***");
    anyhow::anyhow!("{redacted}")
}

/// The key with the characters serde_json escapes inside a string (`"` and `\`)
/// written in their escaped form, so an escaped copy of the key can be found and
/// redacted. serde_json leaves `/` unescaped, unlike some other encoders.
fn escape_serde_json(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for c in key.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(c),
        }
    }
    out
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
    run_request(target, &request, 0, None).await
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

/// What a whole batch run produced: one slot per input, and which input's
/// failure stopped the run when it stops on error.
#[derive(Debug)]
pub(crate) struct BatchRun {
    /// One slot per input, in input order.
    pub slots: Vec<RunSlot>,
    /// The input number (0-based) of the failure that stopped the run — the
    /// first failure in time, not necessarily the lowest-numbered one, since
    /// failures land out of order. Set only in stop mode when something
    /// failed. The error itself stays in that input's slot.
    pub cause: Option<usize>,
}

/// Run many inputs through one preset with bounded concurrency.
///
/// Every request is built before the first send: the only build failure is
/// an unknown `{{variable}}`, which does not depend on the input, so it
/// surfaces once with its own message instead of being wrapped per input.
/// At most `opts.concurrency` requests are in flight at once, and requests
/// start in input order: permits are taken by the spawn loop, which walks the
/// inputs in order, so even a concurrency of 1 processes them strictly one
/// after another. When `opts.stop_on_error` is set, the first failure in
/// time stops new requests from starting, interrupts the retry waits of the
/// requests still in flight, and is recorded as [`BatchRun::cause`]; later
/// inputs come back [`RunSlot::NotSent`]. One slot per input is returned, in
/// input order whatever the completion order.
pub(crate) async fn run_all(
    target: &Target,
    states: &[String],
    preset: &Preset,
    vars: &BTreeMap<String, String>,
    opts: &RunAllOpts,
) -> Result<BatchRun> {
    let requests: Vec<Value> = states
        .iter()
        .map(|state| build_request(&target.model, state, preset, vars))
        .collect::<Result<Vec<Value>>>()?;

    // Bound the permits by the number of inputs: a huge --concurrency would
    // otherwise ask the runtime for usize::MAX permits and panic. One permit
    // per input is enough since each input is one request.
    let concurrency = opts.concurrency.clamp(1, states.len().max(1));
    let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));
    let signal = Arc::new(BatchSignal::new());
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
        if stop_on_error && signal.stopped() {
            drop(permit);
            slots[index] = Some(RunSlot::NotSent);
            continue;
        }
        let signal = signal.clone();
        let target = target.clone();
        set.spawn(async move {
            let _permit = permit;
            match run_request(&target, &request, retries, Some(&*signal)).await {
                Ok(run) => (index, RunSlot::Done(run)),
                Err(err) => {
                    // Stop the run: the flag also interrupts the retry waits
                    // of the requests still in flight. The join loop below
                    // picks the cause out in completion order.
                    if stop_on_error {
                        signal.trigger();
                    }
                    (index, RunSlot::Failed(err))
                }
            }
        });
    }
    // join_next hands back completed tasks in completion order, so the first
    // failure seen is the first in time — the one that stopped the run.
    let mut cause: Option<usize> = None;
    while let Some(joined) = set.join_next().await {
        let (index, slot) = joined.context("a batch task panicked")?;
        if stop_on_error && cause.is_none() && matches!(slot, RunSlot::Failed(_)) {
            cause = Some(index);
        }
        slots[index] = Some(slot);
    }
    Ok(BatchRun {
        slots: slots
            .into_iter()
            .map(|slot| slot.expect("every input got a slot"))
            .collect(),
        cause,
    })
}

/// What a batch run produced, ready to render and to drive the exit code.
///
/// Built by [`collect_batch`] from what [`run_all`] returns, so the CLI and
/// the MCP server tally the outcomes identically: the same counts, the same
/// warnings, the same first failure. The entries keep their original 1-based
/// number in [`BatchEntry::index`], so a partial render still labels each
/// input as it was sent.
pub(crate) struct BatchReport {
    /// One entry per input, in input order, each carrying its original number.
    pub entries: Vec<BatchEntry>,
    /// The confidence warnings, one per answer below the threshold, formatted
    /// for the console. The façades print them to stderr.
    pub warnings: Vec<String>,
    /// How many inputs were answered.
    pub done: usize,
    /// How many inputs failed.
    pub failed: usize,
    /// How many inputs were never sent (the run stopped early).
    pub not_sent: usize,
    /// The failure the run reports and exits on, with its error, if any. In
    /// a stop-mode run this is the failure that stopped the run — the first
    /// in time, which need not be the lowest-numbered failed input. In a
    /// continue run, the first failed input by number.
    pub first_failure: Option<(usize, anyhow::Error)>,
}

/// Tally what a batch run produced into a report the façades render.
///
/// Each slot becomes one [`BatchEntry`] tagged with its input number. Done
/// slots contribute their answers and, when a threshold is set, one warning
/// per answer below it; failed slots carry the error message and feed
/// [`BatchReport::first_failure`]; not-sent slots record why they were never
/// tried. In stop mode the reported failure is [`BatchRun::cause`] — the one
/// that stopped the run, whichever input number it carries — so the façades
/// blame the right input instead of the lowest-numbered failure. The counts
/// always add up to the number of inputs, so a façade can report every
/// outcome instead of hiding some.
pub(crate) fn collect_batch(
    run: BatchRun,
    states: &[String],
    min_confidence: Option<f64>,
) -> BatchReport {
    let BatchRun { slots, cause } = run;
    let mut entries: Vec<BatchEntry> = Vec::with_capacity(slots.len());
    let mut warnings: Vec<String> = Vec::new();
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut not_sent = 0usize;
    let mut first_failure: Option<(usize, anyhow::Error)> = None;
    for (i, slot) in slots.into_iter().enumerate() {
        let number = i + 1;
        match slot {
            RunSlot::Done(run) => {
                done += 1;
                if let Some(min) = min_confidence {
                    for (id, conf) in &run.below {
                        match conf {
                            Some(c) => warnings.push(format!(
                                "warning: input #{number}: answer '{id}': confidence {c:.2} is below threshold {min:.2}"
                            )),
                            None => warnings.push(format!(
                                "warning: input #{number}: answer '{id}': no confidence reported, threshold is {min:.2}"
                            )),
                        }
                    }
                }
                entries.push(BatchEntry {
                    index: number,
                    input: states[i].clone(),
                    answers: run.answers,
                    elapsed: run.elapsed,
                    error: None,
                });
            }
            RunSlot::Failed(err) => {
                failed += 1;
                let message = format!("{err:#}");
                // Stop mode: the cause (first in time) is the reported
                // failure. Continue mode: the first failed input by number.
                if cause == Some(i) || (cause.is_none() && first_failure.is_none()) {
                    first_failure = Some((number, err));
                }
                entries.push(BatchEntry {
                    index: number,
                    input: states[i].clone(),
                    answers: BTreeMap::new(),
                    elapsed: Duration::ZERO,
                    error: Some(message),
                });
            }
            RunSlot::NotSent => {
                not_sent += 1;
                entries.push(BatchEntry {
                    index: number,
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
    BatchReport {
        entries,
        warnings,
        done,
        failed,
        not_sent,
        first_failure,
    }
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
    // A reqwest error repeats the request URL, and for a malformed URL (unencoded
    // credentials, or no scheme) that can carry the password. Strip it and quote
    // only the masked display URL we control, like [`run_request`] does.
    let display_url = mask_url_credentials(url);
    let response = request.send().await.map_err(|err| {
        anyhow::Error::new(err.without_url()).context(format!("failed to reach {display_url}"))
    })?;
    let status = response.status();
    if !status.is_success() {
        bail!("server returned {status}");
    }
    Ok(response.json().await?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use axum::Json;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use rone::config::Target;
    use rone::{Preset, QuestionDef, QuestionType, build_request};

    use super::{
        BatchReport, BatchRun, RunAllOpts, RunOutcome, RunSlot, collect_batch,
        escape_json_specials, http, redact_key_in_body, request_url, run_all, run_preset,
        run_request,
    };

    /// A fake `/v1/systemone` endpoint on a random port. Every request is
    /// recorded — its headers and its `state` — and answered through
    /// `reply`: the state, and how many requests carrying that state have
    /// arrived so far (1 for the first), so a test can fail the first
    /// attempts and then succeed. `reply` also returns the response headers
    /// to set (name, value pairs), so a test can send `Retry-After` and the
    /// like.
    struct FakeEndpoint {
        base_url: String,
        headers: Arc<Mutex<Vec<HeaderMap>>>,
        states: Arc<Mutex<Vec<String>>>,
    }

    async fn fake_endpoint_with_headers<F>(reply: F) -> FakeEndpoint
    where
        F: Fn(&str, usize) -> (u16, Vec<(String, String)>, Value) + Clone + Send + Sync + 'static,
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
                        let (status, extra_headers, body) = reply(&state, attempt);
                        let mut response = Json(body).into_response();
                        *response.status_mut() =
                            StatusCode::from_u16(status).expect("valid status");
                        for (name, value) in extra_headers {
                            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                                .expect("valid header name");
                            let value = reqwest::header::HeaderValue::from_str(&value)
                                .expect("valid header value");
                            response.headers_mut().insert(name, value);
                        }
                        response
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

    /// A fake endpoint whose replies carry no extra headers.
    async fn fake_endpoint<F>(reply: F) -> FakeEndpoint
    where
        F: Fn(&str, usize) -> (u16, Value) + Clone + Send + Sync + 'static,
    {
        fake_endpoint_with_headers(move |state, attempt| {
            let (status, body) = reply(state, attempt);
            (status, Vec::new(), body)
        })
        .await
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

    /// A key the server quotes back in its error is redacted to `***`.
    #[tokio::test]
    async fn run_request_redacts_the_key_a_server_echoes_back() {
        // Some endpoints reject a key by quoting it ("Incorrect API key
        // provided: …"). The key must never surface in the error — a failure
        // reaches the CLI, the MCP `ask` result and the console — so it is
        // redacted to `***` before the body is quoted.
        let endpoint = fake_endpoint(|_, _| {
            (
                401,
                json!({ "error": { "message": "Incorrect API key provided: FAKEKEY-echo-456" } }),
            )
        })
        .await;
        let target = target(&endpoint.base_url, Some("FAKEKEY-echo-456"), None);
        let request =
            build_request(&target.model, "state", &preset(), &Default::default()).expect("build");
        let error = run_request(&target, &request, 0, None)
            .await
            .expect_err("the 401 fails the request");
        let message = format!("{error:#}");
        assert!(
            !message.contains("FAKEKEY-echo-456"),
            "the echoed key must be redacted, got {message}"
        );
        assert!(
            message.contains("***"),
            "the redaction marker is shown, got {message}"
        );
    }

    /// The key is redacted in every spelling a server may put in a body: the
    /// raw key, and its JSON-escaped form (`/` → `\/`, `"` → `\"`, `\` → `\\`).
    #[test]
    fn redact_key_in_body_redacts_raw_and_escaped_forms() {
        let key = "sk/\"\\abc";
        let escaped = escape_json_specials(key);
        // The escaped form is what a JSON encoder emits for these characters.
        assert_eq!(escaped, "sk\\/\\\"\\\\abc");
        // A body carrying both spellings, as a server that quotes the key back
        // might.
        let body = format!("bad key {key} and {escaped}");
        let redacted = redact_key_in_body(&body, key);
        assert!(!redacted.contains(key), "the raw key leaks: {redacted}");
        assert!(
            !redacted.contains(&escaped),
            "the escaped key leaks: {redacted}"
        );
        assert!(
            redacted.matches("***").count() >= 2,
            "both spellings are redacted: {redacted}"
        );
    }

    /// A server that quotes the key back with `/` escaped as `\/` — what PHP's
    /// JSON encoder does by default — is redacted too. serde_json never emits
    /// `\/`, so the body is sent raw to exercise the escaped spelling.
    #[tokio::test]
    async fn run_request_redacts_a_key_escaped_with_a_slash() {
        let key = "sk/secret";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a raw server");
        let port = listener.local_addr().expect("local address").port();
        // The body writes the key's `/` as `\/`.
        let body = "{\"error\":\"bad key sk\\/secret\"}";
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                // Drain the request so the client is not reset mid-send.
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });
        let target = target(&format!("http://127.0.0.1:{port}"), Some(key), None);
        let request =
            build_request(&target.model, "state", &preset(), &Default::default()).expect("build");
        let error = run_request(&target, &request, 0, None)
            .await
            .expect_err("the 401 fails the request");
        let message = format!("{error:#}");
        assert!(
            !message.contains("sk/secret"),
            "the raw key leaks: {message}"
        );
        assert!(
            !message.contains("sk\\/secret"),
            "the escaped key leaks: {message}"
        );
        assert!(
            message.contains("***"),
            "the redaction marker is shown, got {message}"
        );
    }

    /// A server that writes the key's `/` and `+` as unicode escapes defeats
    /// the raw-body redaction: parsing decodes the escapes, so the final
    /// message carries the raw key again. Masking the final message catches it.
    #[tokio::test]
    async fn run_request_redacts_a_key_sent_as_unicode_escapes() {
        let key = "sk/a+b";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a raw server");
        let port = listener.local_addr().expect("local address").port();
        // The body writes the key's `/` and `+` as unicode escapes.
        let body = r#"{"error":{"message":"Incorrect API key provided: sk\u002Fa\u002Bb"}}"#;
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                // Drain the request so the client is not reset mid-send.
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });
        let target = target(&format!("http://127.0.0.1:{port}"), Some(key), None);
        let request =
            build_request(&target.model, "state", &preset(), &Default::default()).expect("build");
        let error = run_request(&target, &request, 0, None)
            .await
            .expect_err("the 401 fails the request");
        let message = format!("{error:#}");
        assert!(!message.contains("sk/a+b"), "the raw key leaks: {message}");
        assert!(
            message.contains("***"),
            "the redaction marker is shown, got {message}"
        );
    }

    /// A server that escapes only the quote inside the key, leaving the `/`
    /// raw, defeats the raw-body redaction (which looks for the fully-escaped
    /// spelling). Parsing decodes the quote, so the final message carries the
    /// key in serde_json's own spelling; masking that catches it.
    #[tokio::test]
    async fn run_request_redacts_a_key_with_only_the_quote_escaped() {
        let key = "sk/a\"b";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a raw server");
        let port = listener.local_addr().expect("local address").port();
        // The body escapes the quote but leaves the `/` raw.
        let body = r#"{"error":{"message":"Incorrect API key provided: sk/a\"b"}}"#;
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                // Drain the request so the client is not reset mid-send.
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });
        let target = target(&format!("http://127.0.0.1:{port}"), Some(key), None);
        let request =
            build_request(&target.model, "state", &preset(), &Default::default()).expect("build");
        let error = run_request(&target, &request, 0, None)
            .await
            .expect_err("the 401 fails the request");
        let message = format!("{error:#}");
        assert!(!message.contains("sk/a\"b"), "the raw key leaks: {message}");
        assert!(
            !message.contains("sk/a\\\"b"),
            "the escaped key leaks: {message}"
        );
        assert!(
            message.contains("***"),
            "the redaction marker is shown, got {message}"
        );
    }

    /// A connection failure to a URL with embedded credentials must not leak
    /// the password: reqwest prints "for url (http://user:password@host)" in
    /// its errors, so the URL is stripped and the masked host is quoted.
    #[tokio::test]
    async fn run_request_masks_url_credentials_in_a_connection_error() {
        // Bind then drop the listener to get a port nothing listens on.
        let port = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind a port");
            listener.local_addr().expect("local address").port()
        };
        let target = target(
            &format!("http://user:secretpw@127.0.0.1:{port}"),
            None,
            None,
        );
        let request =
            build_request(&target.model, "state", &preset(), &Default::default()).expect("build");
        let error = run_request(&target, &request, 0, None)
            .await
            .expect_err("nothing listens on that port");
        let message = format!("{error:#}");
        assert!(
            !message.contains("secretpw"),
            "the password leaks: {message}"
        );
        assert!(
            message.contains("***@127.0.0.1"),
            "the masked host is shown, got {message}"
        );
    }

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
        let BatchRun { slots, .. } = run_all(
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
        let BatchRun { slots, .. } = run_all(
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
        let BatchRun { slots, .. } = run_all(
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
        let BatchRun { slots, .. } = run_all(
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
        let BatchRun { slots, .. } = run_all(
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
        let BatchRun { slots, .. } = run_all(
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

    #[tokio::test]
    async fn run_all_with_concurrency_keeps_input_numbers_and_counts_every_outcome() {
        // Input #2 fails while the others may succeed or be dropped: with
        // stop_on_error the run stops, but the tally must still number every
        // input and count the failure, never hide it behind the first one.
        let endpoint = fake_endpoint(fail_boom).await;
        let target = target(&endpoint.base_url, None, None);
        let states: Vec<String> = ["a", "boom", "c", "d"].map(str::to_string).into();
        let run = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 4,
                retries: 0,
                stop_on_error: true,
            },
        )
        .await
        .expect("the run succeeds");
        let report = collect_batch(run, &states, None);
        // The counts always add up to the number of inputs.
        assert_eq!(
            report.done + report.failed + report.not_sent,
            states.len(),
            "every input is counted: done {}, failed {}, not sent {}",
            report.done,
            report.failed,
            report.not_sent
        );
        let (index, _) = report.first_failure.expect("a failure is reported");
        assert_eq!(index, 2, "input #2 (boom) is the failure");
        // The entries keep their original numbers even though the run stopped.
        let indices: Vec<usize> = report.entries.iter().map(|entry| entry.index).collect();
        assert_eq!(indices, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn run_all_clamps_a_huge_concurrency_to_the_input_count() {
        // A concurrency of usize::MAX must not ask the runtime for that many
        // permits and panic; it is clamped to the number of inputs.
        let endpoint = fake_endpoint(echo_state).await;
        let target = target(&endpoint.base_url, None, None);
        let states: Vec<String> = ["a", "b", "c"].map(str::to_string).into();
        let BatchRun { slots, .. } = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: usize::MAX,
                retries: 0,
                stop_on_error: false,
            },
        )
        .await
        .expect("a huge concurrency is clamped, not a panic");
        assert_eq!(slots.len(), states.len());
        assert!(slots.iter().all(|slot| matches!(slot, RunSlot::Done(_))));
    }

    #[tokio::test]
    async fn run_all_honours_the_retry_after_header() {
        // "limited" answers 429 twice with a Retry-After: 1 header before
        // succeeding: the header's one-second waits replace the 500 ms
        // backoff, so the run waits at least two seconds.
        let endpoint = fake_endpoint_with_headers(|state, attempt| {
            if state == "limited" && attempt < 3 {
                (
                    429,
                    vec![("retry-after".to_string(), "1".to_string())],
                    json!({ "error": "slow down" }),
                )
            } else {
                (200, Vec::new(), json!({ "answers": {} }))
            }
        })
        .await;
        let target = target(&endpoint.base_url, None, None);
        let states = vec!["limited".to_string()];
        let BatchRun { slots, .. } = run_all(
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
        let elapsed = match &slots[0] {
            RunSlot::Done(run) => run.elapsed,
            _ => panic!("the input should have succeeded"),
        };
        assert!(
            elapsed >= Duration::from_secs(2),
            "the two Retry-After waits add up, got {elapsed:?}"
        );
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert_eq!(
            seen.len(),
            3,
            "three attempts: the two 429s, then the success"
        );
    }

    #[tokio::test]
    async fn run_all_drops_a_retry_wait_when_another_input_fails() {
        // "bad" fails at once (a 400, never retried) while "slow" gets a 429
        // with a five-second Retry-After: in stop mode the failure must cut
        // the wait short instead of sleeping through it.
        let endpoint = fake_endpoint_with_headers(|state, _attempt| {
            if state == "bad" {
                (400, Vec::new(), json!({ "error": "bad input" }))
            } else {
                (
                    429,
                    vec![("retry-after".to_string(), "5".to_string())],
                    json!({ "error": "slow down" }),
                )
            }
        })
        .await;
        let target = target(&endpoint.base_url, None, None);
        let states: Vec<String> = ["bad", "slow"].map(str::to_string).into();
        let started = Instant::now();
        let run = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 2,
                retries: 3,
                stop_on_error: true,
            },
        )
        .await
        .expect("the run succeeds");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "the five-second wait must be cut short, got {elapsed:?}"
        );
        assert!(matches!(run.slots[0], RunSlot::Failed(_)));
        // The 400 is the cause that stopped the run, not the interrupted 429.
        assert_eq!(run.cause, Some(0));
        // "slow" was sent exactly once: its retry was dropped, not attempted.
        let seen = endpoint.states.lock().expect("capture lock poisoned");
        assert_eq!(
            seen.iter().filter(|state| *state == "slow").count(),
            1,
            "slow was sent exactly once, got {seen:?}"
        );
    }

    #[tokio::test]
    async fn run_all_reports_the_cause_that_stopped_the_run() {
        // Input #2 fails at once (a 400, never retried) while inputs #1 and
        // #3 burn their retries on 500s: the run must stop on the 400 and
        // report it as the cause. The 400 is deliberately not the
        // lowest-numbered failure, so reporting the smallest failing input
        // instead of the first in time would fail this test.
        let endpoint = fake_endpoint(|state, _attempt| {
            if state == "bad" {
                (400, json!({ "error": "bad input" }))
            } else {
                (500, json!({ "error": "server error" }))
            }
        })
        .await;
        let target = target(&endpoint.base_url, None, None);
        let states: Vec<String> = ["flaky", "bad", "doomed"].map(str::to_string).into();
        let run = run_all(
            &target,
            &states,
            &preset(),
            &Default::default(),
            &RunAllOpts {
                concurrency: 3,
                retries: 3,
                stop_on_error: true,
            },
        )
        .await
        .expect("the run succeeds");
        assert_eq!(run.cause, Some(1), "the 400 stopped the run, not the 500s");
        let report = collect_batch(run, &states, None);
        let (index, err) = report.first_failure.expect("a failure is reported");
        assert_eq!(index, 2, "the cause is input #2, the 400");
        assert!(
            format!("{err:#}").contains("400"),
            "the cause message mentions the 400, got {err:#}"
        );
    }

    #[tokio::test]
    async fn run_request_does_not_retry_a_timeout() {
        // A server that accepts the connection and never answers: the request
        // times out, and a timeout is never retried — one attempt, one
        // connection, and the failure comes back fast.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the silent server");
        let addr = listener.local_addr().expect("local address");
        let accepted: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            // Hold every connection open without ever answering, counting them.
            let mut held: Vec<tokio::net::TcpStream> = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::Relaxed);
                held.push(stream);
            }
            drop(held);
        });
        let mut target = target(&format!("http://{addr}"), None, None);
        target.timeout = Some(1);
        let request = build_request(&target.model, "state", &preset(), &Default::default())
            .expect("the request builds");
        let started = Instant::now();
        let error = run_request(&target, &request, 3, None)
            .await
            .expect_err("the timeout must fail the request");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a timeout is not retried, got {:?}",
            started.elapsed()
        );
        assert_eq!(
            accepted.load(Ordering::Relaxed),
            1,
            "only one connection is made"
        );
        assert!(
            format!("{error:#}").contains("failed to reach"),
            "got {error:#}"
        );
    }

    #[tokio::test]
    async fn run_request_retries_a_connection_closed_mid_response() {
        // The server accepts, then drops the connection before answering: a
        // mid-response cut is a transient failure, so it gets the retry.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the cutting server");
        let addr = listener.local_addr().expect("local address");
        let accepted: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            for _ in 0..2 {
                match listener.accept().await {
                    Ok((mut stream, _)) => {
                        counter.fetch_add(1, Ordering::Relaxed);
                        // Read the request, then drop the stream unanswered.
                        let mut buffer = [0u8; 4096];
                        let _ = stream.read(&mut buffer).await;
                        drop(stream);
                    }
                    Err(_) => break,
                }
            }
        });
        let target = target(&format!("http://{addr}"), None, None);
        let request = build_request(&target.model, "state", &preset(), &Default::default())
            .expect("the request builds");
        let error = run_request(&target, &request, 1, None)
            .await
            .expect_err("the cut fails the request once the retry is used");
        assert_eq!(
            accepted.load(Ordering::Relaxed),
            2,
            "the cut is retried: two connections"
        );
        assert!(
            format!("{error:#}").contains("failed to reach"),
            "got {error:#}"
        );
    }

    #[test]
    fn collect_batch_tallies_outcomes_and_keeps_input_numbers() {
        // Build the slots by hand so the tally is checked without a network.
        let states: Vec<String> = ["a", "boom", "c"].map(str::to_string).into();
        let outcome = RunOutcome {
            answers: BTreeMap::from([("q1".to_string(), json!({ "choice": "a" }))]),
            elapsed: std::time::Duration::from_millis(5),
            below: vec![("q1".to_string(), Some(0.4))],
        };
        let slots = vec![
            RunSlot::Done(outcome),
            RunSlot::Failed(anyhow::anyhow!("boom")),
            RunSlot::NotSent,
        ];
        let BatchReport {
            entries,
            warnings,
            done,
            failed,
            not_sent,
            first_failure,
        } = collect_batch(BatchRun { slots, cause: None }, &states, Some(0.8));
        assert_eq!(done, 1);
        assert_eq!(failed, 1);
        assert_eq!(not_sent, 1);
        // Each entry keeps its 1-based input number.
        let indices: Vec<usize> = entries.iter().map(|entry| entry.index).collect();
        assert_eq!(indices, vec![1, 2, 3]);
        // The failure is reported with its input number and message.
        let (index, err) = first_failure.expect("a failure is reported");
        assert_eq!(index, 2);
        assert!(format!("{err:#}").contains("boom"));
        // The below-threshold answer becomes a warning tagged with its number.
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("input #1") && warnings[0].contains("below threshold 0.80"),
            "got {:?}",
            warnings[0]
        );
        // The failed and not-sent entries carry an error; the done one does not.
        assert!(entries[0].error.is_none());
        assert!(entries[1].error.is_some());
        assert_eq!(
            entries[2].error.as_deref(),
            Some("not sent: an earlier input failed and the batch stopped")
        );
    }
}
