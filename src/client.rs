//! The HTTP side of the binary: one client shared by the CLI, the MCP tools
//! and the embedded console.
//!
//! The library (`rone`) stays free of HTTP — everything that talks to a
//! `/v1/systemone` endpoint lives here, so the send path (endpoint URL, auth
//! header, timeout, response parsing) exists once and cannot drift between
//! callers. The rest of the chain — building the request, extracting answers,
//! threshold checks — still lives with each caller.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use rone::parse_endpoint_response;

/// The User-Agent for the HTTP requests that need one: GitHub's API rejects
/// requests without it. [`send`] does not set it; [`get_json`] does.
pub(crate) const USER_AGENT: &str = concat!("rone/", env!("CARGO_PKG_VERSION"));

/// The full URL of the /v1/systemone endpoint for a base URL.
pub(crate) fn request_url(base_url: &str) -> String {
    format!("{}/systemone", base_url.trim_end_matches('/'))
}

/// POST the built request to `{base_url}/systemone`, adding a Bearer header
/// when a profile carries an API key and applying the profile timeout.
/// The response is parsed with [`rone::parse_endpoint_response`], so the
/// error wording is the same everywhere.
pub(crate) async fn send(
    base_url: &str,
    request: &Value,
    api_key: Option<&str>,
    timeout: Option<u64>,
) -> Result<Value> {
    let url = request_url(base_url);
    let mut builder = reqwest::Client::builder();
    if let Some(seconds) = timeout {
        builder = builder.timeout(Duration::from_secs(seconds));
    }
    let client = builder.build().context("failed to build the HTTP client")?;
    let mut req = client.post(&url).json(request);
    if let Some(key) = api_key {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to reach {url}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .with_context(|| format!("failed to read the response from {url}"))?;
    parse_endpoint_response(&url, status.is_success(), &status.to_string(), &body)
}

/// GET a JSON document, adding a Bearer header when an API key is set.
/// Used by the CLI for the GitHub upgrade check and `rone models`.
pub(crate) async fn get_json<T: serde::de::DeserializeOwned>(
    url: &str,
    api_key: Option<&str>,
    timeout: Option<u64>,
) -> Result<T> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout.unwrap_or(30)))
        .build()?;
    let mut request = client.get(url).header("User-Agent", USER_AGENT);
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
