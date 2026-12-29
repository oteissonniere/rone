//! The HTTP side of the binary: one client shared by the CLI, the MCP tools
//! and the embedded console.
//!
//! The library (`rone`) stays free of HTTP — everything that talks to a
//! `/v1/systemone` endpoint lives here. [`run_preset`] carries the whole
//! chain (build the request, send it, extract the answers, check the
//! confidence threshold), so the three façades cannot drift apart, and the
//! `reqwest::Client` is built once so its connection pool is shared.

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

/// Run one preset on one input: build the request, POST it to
/// `{base_url}/systemone`, extract the answers and check the confidence
/// threshold. This is the whole chain in one place — the CLI, the MCP tools
/// and the console call it instead of repeating it, so a change here applies
/// to all three.
pub(crate) async fn run_preset(
    target: &Target,
    state: &str,
    preset: &Preset,
    vars: &BTreeMap<String, String>,
) -> Result<RunOutcome> {
    let client = http()?;
    let request = build_request(&target.model, state, preset, vars)?;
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
    use super::{http, request_url};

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
}
