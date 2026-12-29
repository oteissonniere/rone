//! The HTTP side of the binary: one client shared by the CLI, the MCP tools
//! and the embedded console.
//!
//! The library (`rone`) stays free of HTTP — everything that talks to a
//! `/v1/systemone` endpoint lives here. [`run_request`] carries the send
//! chain (POST the request, extract the answers, check the confidence
//! threshold) and [`run_preset`] adds the build on top, so the three façades
//! cannot drift apart; the `reqwest::Client` is built once so its connection
//! pool is shared.

use std::collections::BTreeMap;
use std::sync::OnceLock;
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

/// The result of running one preset on one input.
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
pub(crate) async fn run_request(target: &Target, request: &Value) -> Result<RunOutcome> {
    let client = http()?;
    let url = request_url(&target.base_url);
    let mut req = client.post(&url).json(&request);
    // An empty key means "no key": never send an empty Bearer header.
    if let Some(key) = target.api_key.as_deref().filter(|key| !key.is_empty()) {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    // The timeout is per request, so the shared client carries none of its
    // own and every profile controls its own patience.
    if let Some(seconds) = target.timeout {
        req = req.timeout(Duration::from_secs(seconds));
    }
    let started = Instant::now();
    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to reach {url}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .with_context(|| format!("failed to read the response from {url}"))?;
    let response = parse_endpoint_response(&url, status.is_success(), &status.to_string(), &body)?;
    let elapsed = started.elapsed();
    let answers = extract_answers(&response);
    let below = match target.min_confidence {
        Some(min) => below_threshold(&answers, min),
        None => Vec::new(),
    };
    Ok(RunOutcome {
        answers,
        elapsed,
        below,
    })
}

/// Run one preset on one input: build the request, then [`run_request`] it.
/// The single-input façades (`rone ask`, the MCP `ask` tool) call this; the
/// console and the batch run pre-build requests and call [`run_request`]
/// directly.
pub(crate) async fn run_preset(
    target: &Target,
    state: &str,
    preset: &Preset,
    vars: &BTreeMap<String, String>,
) -> Result<RunOutcome> {
    let request = build_request(&target.model, state, preset, vars)?;
    run_request(target, &request).await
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
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use serde_json::json;

    use rone::config::Target;
    use rone::{Preset, QuestionDef, QuestionType};

    use super::{http, request_url, run_preset};

    /// A fake `/v1/systemone` endpoint on a random port: every request is
    /// answered with the canned `body`, and the headers it carried are
    /// captured so a test can assert what was sent.
    async fn fake_endpoint(body: serde_json::Value) -> (String, Arc<Mutex<Vec<HeaderMap>>>) {
        let captured: Arc<Mutex<Vec<HeaderMap>>> = Arc::new(Mutex::new(Vec::new()));
        let app = {
            let captured = captured.clone();
            let body = body.clone();
            axum::Router::new().route(
                "/systemone",
                post(move |headers: HeaderMap| {
                    let captured = captured.clone();
                    let body = body.clone();
                    async move {
                        captured
                            .lock()
                            .expect("capture lock poisoned")
                            .push(headers);
                        (StatusCode::OK, Json(body))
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
        (format!("http://127.0.0.1:{port}"), captured)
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

    #[tokio::test]
    async fn run_preset_sends_no_bearer_header_for_an_empty_key() {
        let (base_url, captured) = fake_endpoint(json!({ "answers": {} })).await;
        let target = target(&base_url, Some(""), None);
        run_preset(&target, "state", &preset(), &Default::default())
            .await
            .expect("the run succeeds");
        let headers = captured.lock().expect("capture lock poisoned");
        assert!(
            headers[0].get("authorization").is_none(),
            "an empty key must not send an empty Bearer header, got {:?}",
            headers[0].get("authorization")
        );
    }

    #[tokio::test]
    async fn run_preset_sends_the_key_as_a_bearer_header() {
        let (base_url, captured) = fake_endpoint(json!({ "answers": {} })).await;
        let target = target(&base_url, Some("secret"), None);
        run_preset(&target, "state", &preset(), &Default::default())
            .await
            .expect("the run succeeds");
        let headers = captured.lock().expect("capture lock poisoned");
        assert_eq!(
            headers[0]
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer secret")
        );
    }

    #[tokio::test]
    async fn run_preset_reports_answers_below_the_threshold() {
        let (base_url, _captured) = fake_endpoint(json!({
            "answers": { "q1": { "confidence": 0.5 }, "q2": { "confidence": 0.9 } }
        }))
        .await;
        let target = target(&base_url, None, Some(0.8));
        let run = run_preset(&target, "state", &preset(), &Default::default())
            .await
            .expect("the run succeeds");
        assert_eq!(
            run.below,
            vec![("q1".to_string(), Some(0.5))],
            "only q1 is below 0.8; q2 is above"
        );
    }
}
