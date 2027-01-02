//! Embedded web server backing the `serve` subcommand (see specs/web-server.md).
//!
//! Serves one self-contained console page and a small JSON API:
//! - `GET /` — dashboard (vanilla HTML/JS in src/console/, embedded at compile time; English by
//!   default, French via the EN|FR switcher, choice kept in `localStorage`)
//! - `GET /api/state` — rone version, configured profiles, available presets
//! - `GET /api/profiles` — configured profiles (live snapshot)
//! - `GET /api/presets` — preset names (live snapshot)
//! - `GET /api/presets/{name}` — live preset with its raw TOML source
//! - `POST /api/presets` — create or replace a preset, user directory only
//! - `DELETE /api/presets/{name}` — remove a user preset (bundled ones are read-only)
//! - `POST /api/profiles` — upsert a profile in the user config file
//! - `DELETE /api/profiles/{name}` — remove a profile from the user config file
//! - `POST /api/test` — run one request through the same pipeline as `rone ask`,
//!   with optional dry-run and measured latency
//! - `POST /api/login` — check a typed token and set the HttpOnly login cookie
//! - `POST /api/logout` — clear that cookie
//! - `POST /mcp` — MCP server over Streamable HTTP: the same tools as
//!   `rone mcp` on stdio (`list_presets`, `list_profiles`, `ask`, `batch`),
//!   one JSON-RPC message per request, answered as `application/json`
//! - `GET /mcp` — `405`: no server-initiated stream is offered (every tool is
//!   request/response)
//! - `DELETE /mcp` — `200`: the server keeps no sessions, so terminating one
//!   is a no-op
//!
//! Guards: binding a non-loopback address requires a token (`--token` or the
//! `RONE_SERVE_TOKEN` environment variable); every `/api/*` and `/mcp` route
//! then checks the `Authorization: Bearer <token>` header. Without a token
//! (open loopback access), requests must target the loopback host and, when
//! they carry an `Origin`, come from the console's own origin — so another
//! web page cannot drive the server. Writes always target the user
//! config location, never the versioned repository files; presets bundled
//! with rone are read-only (a local copy shadows them instead).

use std::collections::BTreeMap;
use std::path::{Path as StdPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use crate::client::run_request;
use crate::mcp;
use axum::{
    Router,
    extract::{Path, Request, State},
    http::{
        HeaderMap, HeaderName, StatusCode,
        header::{ALLOW, CONTENT_TYPE, HOST, ORIGIN, SET_COOKIE},
        request::Parts,
    },
    middleware::{self, Next},
    response::{Html, IntoResponse, Json, Response},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use anyhow::{Context, Result, bail};

use rone::config::{
    Config, Profile, config_home, load_config, resolve_config_path, resolve_target,
};
use rone::{
    build_request, find_preset, level_label, list_presets, load_preset_file,
    load_preset_with_source, mask_url_credentials, parse_preset, preset_dirs, read_state,
    score_levels, validate, validate_preset_name,
};

/// What the console currently shows: the active config and preset names.
/// Writers update it after each successful change so later reads stay fresh.
struct Snapshot {
    /// The config in effect since startup, or since the last profile write.
    pub config: Option<Config>,
    /// Preset names known to the console.
    pub presets: Vec<String>,
}

/// Shared state of the embedded server.
#[derive(Clone)]
struct AppState {
    pub snap: Arc<Mutex<Snapshot>>,
    /// True when a non-loopback address is bound and `/api/*` demands the token.
    auth_required: bool,
    /// Bearer token required on every `/api/*` route, if any.
    pub token: Option<String>,
    /// The explicit `--config` path, if any: decides which config file is in
    /// effect, and so whether profile writes to the user file are visible.
    config_path: Option<PathBuf>,
}

/// Marker trait so the auth extractor can read `AppState` from the router state.
trait ServeState {
    fn app(&self) -> &AppState;
}

impl ServeState for AppState {
    fn app(&self) -> &AppState {
        self
    }
}

/// Rejection returned when a required token is missing or wrong.
struct AuthRejected;

impl IntoResponse for AuthRejected {
    fn into_response(self) -> axum::response::Response {
        (
            StatusCode::UNAUTHORIZED,
            "invalid or missing bearer token\n",
        )
            .into_response()
    }
}

/// Name of the cookie that stores the login token in the browser.
const COOKIE_NAME: &str = "rone_token";

/// Extract `rone_token` from a `Cookie` header value, if present and non-empty.
fn cookie_token(cookie_header: Option<&str>) -> Option<String> {
    cookie_header.and_then(|header| {
        header.split(';').map(str::trim).find_map(|part| {
            part.strip_prefix("rone_token=")
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
    })
}

/// Whether the required bearer token is satisfied by an `Authorization` header
/// or the login cookie, or whether no token is configured at all (loopback:
/// open access).
fn token_satisfied(expected: Option<&str>, header: Option<&str>, cookie: Option<&str>) -> bool {
    match expected {
        None => true,
        Some(exp) => header == Some(format!("Bearer {exp}").as_str()) || cookie == Some(exp),
    }
}

/// Extractor enforcing the bearer token on API routes when one is set — as a
/// `Authorization: Bearer <token>` header or in the login cookie.
struct BearerAuth;

impl<S> axum::extract::FromRequestParts<S> for BearerAuth
where
    S: ServeState + Send + Sync,
{
    type Rejection = AuthRejected;

    fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        let expected_token = state.app().token.clone();
        let header = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let cookie = cookie_token(parts.headers.get("cookie").and_then(|v| v.to_str().ok()));
        Box::pin(async move {
            if token_satisfied(
                expected_token.as_deref(),
                header.as_deref(),
                cookie.as_deref(),
            ) {
                Ok(BearerAuth)
            } else {
                Err(AuthRejected)
            }
        })
    }
}

// Console assets, embedded at compile time so the binary stays self-contained.
// The shell (`index.html`) carries three assembly markers — `__RONE_CSS__`,
// `__RONE_FORMAT__` and `__RONE_JS__`, distinct from the `{{name}}` variables
// used inside the page — replaced once with the stylesheet, the pure formatting
// helpers and the application script.
const CONSOLE_HTML: &str = include_str!("console/index.html");
const CONSOLE_CSS: &str = include_str!("console/style.css");
const CONSOLE_FORMAT: &str = include_str!("console/format.js");
const CONSOLE_JS: &str = include_str!("console/app.js");

/// The console page served at `/`, assembled from the embedded assets.
static INDEX_HTML: LazyLock<String> = LazyLock::new(|| {
    CONSOLE_HTML
        .replace("__RONE_CSS__", CONSOLE_CSS)
        .replace("__RONE_FORMAT__", CONSOLE_FORMAT)
        .replace("__RONE_JS__", CONSOLE_JS)
});

/// Whether `host` points at the local machine: the exact name `localhost`,
/// or a literal loopback IP address (`127.0.0.0/8`, `::1`, bracketed or not).
/// The address is parsed, never prefix-matched: `127.evil.com` is a foreign
/// name that may resolve to loopback, not a loopback host.
fn is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// The host part of a `Host` header or URL authority (`host`, `host:port`,
/// `[v6]`, `[v6]:port`), without the port.
fn authority_host(authority: &str) -> &str {
    if authority.starts_with('[') {
        return authority
            .find(']')
            .map_or(authority, |end| &authority[..=end]);
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    }
}

/// Whether a request may be served when no token protects the console (open
/// loopback access). Two browser attacks are refused:
/// - DNS rebinding: the `Host` header must name the local machine, not a
///   foreign name that happens to resolve to it;
/// - cross-site requests: an `Origin` header, when present, must be the
///   console's own origin (the same authority as `Host`).
///
/// Non-browser clients send no `Origin` and are not affected.
fn open_access_allowed(host: Option<&str>, origin: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    if !is_loopback(authority_host(host)) {
        return false;
    }
    match origin {
        None => true,
        Some(origin) => origin
            .split_once("://")
            .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host)),
    }
}

/// Middleware in front of every route: with a token configured, the token
/// (header or SameSite cookie) is the protection; without one, only requests
/// that [`open_access_allowed`] accepts go through.
async fn origin_guard(State(app): State<AppState>, request: Request, next: Next) -> Response {
    if app.token.is_none() {
        let header = |name| {
            request
                .headers()
                .get(name)
                .and_then(|value: &axum::http::HeaderValue| value.to_str().ok())
        };
        let host = header(HOST).or_else(|| request.uri().authority().map(|a| a.as_str()));
        if !open_access_allowed(host, header(ORIGIN)) {
            return (
                StatusCode::FORBIDDEN,
                "request refused: without a token, rone serve only answers its own loopback origin\n",
            )
                .into_response();
        }
    }
    next.run(request).await
}

/// The JSON document for one profile. API keys are deliberately excluded,
/// and any credentials embedded in the base URL are masked, so the console
/// never surfaces secrets.
fn profile_json(name: &str, profile: &Profile, default_profile: Option<&str>) -> Value {
    json!({
        "name": name,
        "base_url": mask_url_credentials(&profile.base_url),
        "model": profile.model,
        "min_confidence": profile.min_confidence,
        "timeout": profile.timeout,
        "default": default_profile.is_some_and(|d| d == name),
    })
}

/// Build the `/api/state` payload.
fn build_state(config: Option<&Config>, presets: &[String], auth_required: bool) -> Value {
    let profiles = config.map_or(Vec::new(), |c| {
        c.profiles
            .iter()
            .map(|(name, p)| profile_json(name, p, c.default_profile.as_deref()))
            .collect()
    });
    let user_copies = existing_user_preset_dir()
        .map(|dir| preset_names_in_dir(&dir))
        .unwrap_or_default();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "profiles": profiles,
        "default_profile": config.and_then(|c| c.default_profile.clone()),
        "presets": presets,
        "user_copies": user_copies,
        "auth_required": auth_required,
    })
}

/// The `/api/state` payload rebuilt from the live snapshot, so writes made by
/// the console show up on the next read.
fn state_payload(snap: &Snapshot, auth_required: bool) -> Value {
    build_state(snap.config.as_ref(), &snap.presets, auth_required)
}

/// JSON error body shared by the write routes. Handlers pass the whole cause
/// chain of an error (`{err:#}`), so the console says why a preset or profile
/// was rejected — the TOML line, the offending value — not only which step
/// failed.
fn error_response(status: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message})))
}

/// Re-read the preset names after a successful preset change so later reads
/// reflect disk state; keeps the previous list if the re-read fails.
fn refresh_presets(app: &AppState) {
    if let Ok(names) = list_presets() {
        app.snap.lock().expect("snapshot lock poisoned").presets = names;
    }
}

/// Validate a new preset source with the exact same rules as file presets:
/// TOML parsing plus [`validate`].
fn build_new_preset(name: &str, source: &str) -> Result<()> {
    validate_preset_name(name)?;
    let preset = parse_preset(source)?;
    validate(&preset)?;
    Ok(())
}

/// The directory where console-created presets live: `<config_home>/rone/presets`.
fn user_preset_dir() -> Result<PathBuf> {
    let home =
        config_home().ok_or_else(|| anyhow::anyhow!("no user config directory available"))?;
    let dir = home.join("rone").join("presets");
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    Ok(dir)
}

/// The user preset directory as it exists right now, without creating anything:
/// the read path must not have I/O side effects.
fn existing_user_preset_dir() -> Option<PathBuf> {
    let dir = config_home()?.join("rone").join("presets");
    dir.is_dir().then_some(dir)
}

/// The preset names found in a directory (`*.toml` files), sorted.
fn preset_names_in_dir(dir: &StdPath) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| {
                    let stem = entry.ok()?.file_name().into_string().ok()?;
                    stem.strip_suffix(".toml").map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Write a validated preset source as `<dir>/<name>.toml`.
fn write_preset_file(dir: &StdPath, name: &str, source: &str) -> Result<()> {
    let path = dir.join(format!("{name}.toml"));
    std::fs::write(&path, source).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// The directory that would hide a user-directory preset called `name`: a
/// directory earlier than `user_dir` in the search chain (the working
/// directory's `presets/`) that already holds `<name>.toml`. Writing the user
/// copy would then change nothing, since the earlier file keeps being loaded.
fn shadowing_dir(chain: &[PathBuf], user_dir: &StdPath, name: &str) -> Option<PathBuf> {
    let file = format!("{name}.toml");
    chain
        .iter()
        .take_while(|dir| dir.as_path() != user_dir)
        .find(|dir| dir.join(&file).is_file())
        .cloned()
}

/// Outcome of deleting a preset from the user directory only.
#[derive(Debug, Clone, Copy, PartialEq)]
enum DeleteOutcome {
    /// The file existed in the user directory and was removed.
    Removed,
    /// No user copy, but a read-only bundled/executable copy exists.
    ReadOnly,
    /// The preset is unknown everywhere.
    NotFound,
}

/// Delete `<user_dir>/<name>.toml` if present; otherwise report whether the
/// name resolves elsewhere in the search chain (read-only) or nowhere.
fn delete_user_preset(user_dir: &StdPath, chain: &[PathBuf], name: &str) -> Result<DeleteOutcome> {
    let path = user_dir.join(format!("{name}.toml"));
    if path.is_file() {
        std::fs::remove_file(&path)
            .with_context(|| format!("failed to delete {}", path.display()))?;
        return Ok(DeleteOutcome::Removed);
    }
    let file_name = format!("{name}.toml");
    if chain.iter().any(|dir| dir.join(&file_name).is_file()) {
        return Ok(DeleteOutcome::ReadOnly);
    }
    Ok(DeleteOutcome::NotFound)
}

/// Body of `POST /api/presets`: name and raw TOML source of a new preset.
#[derive(Deserialize)]
struct PresetBody {
    name: String,
    source: String,
}

/// Body of `POST /api/profiles`: upsert one profile into the user config.
/// Omitted fields keep the existing profile's values (built-in defaults for a
/// new profile); `min_confidence` and `timeout` can be cleared with an
/// explicit `null`; `default: true` also makes this profile the default one.
/// A `base_url` different from the stored one erases the stored API key unless
/// a new `api_key` is supplied; an unchanged or omitted `base_url` keeps it.
#[derive(Deserialize)]
struct ProfileBody {
    name: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    model: Option<String>,
    /// Absent keeps the existing value, `null` clears it, a number sets it.
    #[serde(default, deserialize_with = "present")]
    min_confidence: Option<Option<f64>>,
    #[serde(default)]
    api_key: Option<String>,
    /// Absent keeps the existing value, `null` clears it, a number sets it.
    #[serde(default, deserialize_with = "present")]
    timeout: Option<Option<u64>>,
    #[serde(default)]
    default: bool,
}

/// Deserialize a field that was present in the body, `null` included: with
/// `#[serde(default)]`, an absent field stays `None` (keep), while `null`
/// becomes `Some(None)` (clear) and a value `Some(Some(value))` (set).
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Validate a profile name: bare TOML key characters only.
fn valid_profile_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid profile name '{name}'");
    }
    Ok(())
}

/// Whether a URL string carries the mask marker, meaning it is not a real URL
/// but a masked display value the console echoed back.
fn looks_masked(url: &str) -> bool {
    url.contains("***@")
}

/// Whether `given` is the masked display form of the stored `base_url`
/// (ignoring a trailing slash), meaning the console echoed the masked URL back
/// unchanged instead of submitting a new one.
fn is_masked_echo(given: &str, stored: &str) -> bool {
    given.trim_end_matches('/') == mask_url_credentials(stored).trim_end_matches('/')
}

/// Refuse a `base_url` that is a masked display value rather than a real URL.
/// The console fills the edit form from the masked URL, so re-submitting it
/// unchanged is the stored profile's own masked form and is accepted (it will
/// be resolved back to the real URL). Any other masked value — a mask pasted
/// from elsewhere, or a mask for a profile that does not exist — is rejected so
/// a mask is never stored. Called before `upsert_profile`.
fn reject_masked_base_url(config: &Config, body: &ProfileBody) -> Result<(), (StatusCode, String)> {
    let given = match &body.base_url {
        Some(url) if looks_masked(url) => url,
        _ => return Ok(()),
    };
    match config.profiles.get(&body.name) {
        Some(prev) if is_masked_echo(given, &prev.base_url) => Ok(()),
        _ => Err((
            StatusCode::BAD_REQUEST,
            "base_url looks masked (…@); submit the real URL".to_string(),
        )),
    }
}

/// Insert or replace one profile in a config; `default: true` also makes it
/// the default profile. Fields omitted from the body keep the existing
/// profile's values, falling back to the built-in defaults when there is
/// nothing to keep. `min_confidence` and `timeout` are cleared by an explicit
/// `null`.
///
/// The stored API key belongs to the `base_url` it was saved with. Giving a
/// `base_url` that differs from the stored one erases the key unless the body
/// carries a new one, so a key is never sent to a server it was not meant for.
/// Keeping the same `base_url`, or omitting it, keeps the key. Returns the
/// stored profile and whether a previously stored key was erased.
fn upsert_profile(config: &mut Config, body: &ProfileBody) -> (Profile, bool) {
    use rone::config::{DEFAULT_BASE_URL, DEFAULT_MODEL};
    let existing = config.profiles.get(&body.name);
    let existing_key = existing.and_then(|p| p.api_key.as_ref().cloned());
    // Resolve the base_url the console sends. The edit form is filled from the
    // masked URL, so re-submitting it unchanged must resolve back to the stored
    // URL and keep the key. A masked value that is not the stored profile's own
    // masked form is never stored: fall back to the stored URL as a safety net.
    let given_base_url = body.base_url.clone().map(|given| {
        if !looks_masked(&given) {
            return given;
        }
        existing.map(|p| p.base_url.clone()).unwrap_or(given)
    });
    // The base_url changed only when the body gives one that differs from the
    // stored profile's. An omitted base_url, or the same one, changes nothing.
    // A trailing slash is not a difference: "…/v1" and "…/v1/" name the same
    // server, so they must not erase the key.
    let base_url_changed = match (&given_base_url, existing) {
        (Some(given), Some(prev)) => {
            given.trim_end_matches('/') != prev.base_url.trim_end_matches('/')
        }
        _ => false,
    };
    let api_key_erased = base_url_changed && body.api_key.is_none() && existing_key.is_some();
    let api_key = match body.api_key.clone() {
        Some(key) => Some(key),
        None if base_url_changed => None,
        None => existing_key,
    };
    let profile = Profile {
        base_url: given_base_url
            .or_else(|| existing.map(|p| p.base_url.clone()))
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
        model: body
            .model
            .clone()
            .or_else(|| existing.map(|p| p.model.clone()))
            .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
        min_confidence: match body.min_confidence {
            Some(given) => given,
            None => existing.and_then(|p| p.min_confidence),
        },
        api_key,
        timeout: match body.timeout {
            Some(given) => given,
            None => existing.and_then(|p| p.timeout),
        },
    };
    config.profiles.insert(body.name.clone(), profile.clone());
    if body.default {
        config.default_profile = Some(body.name.clone());
    }
    (profile, api_key_erased)
}

/// Remove one profile from a config; when it is the default, `default_profile`
/// is cleared too. Returns whether the profile was present.
fn remove_profile(config: &mut Config, name: &str) -> bool {
    let removed = config.profiles.remove(name).is_some();
    if removed && config.default_profile.as_deref() == Some(name) {
        config.default_profile = None;
    }
    removed
}

/// The user config file: `<config_home>/rone/rone.toml`.
fn user_config_path() -> Result<PathBuf> {
    let home =
        config_home().ok_or_else(|| anyhow::anyhow!("no user config directory available"))?;
    Ok(home.join("rone").join("rone.toml"))
}

/// Whether two paths name the same file (symlinks and relative paths
/// resolved when the files exist).
fn same_file(a: &StdPath, b: &StdPath) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Check that a profile write to the user config file would take effect:
/// `effective` is the config file rone actually loads. When it is another
/// file (`--config`, `$RONE_CONFIG`, `./rone.toml`), a write to the user file
/// would be invisible, so it is refused with an explanation instead.
fn check_profile_write(effective: Option<&StdPath>, user: &StdPath) -> Result<()> {
    match effective {
        Some(path) if !same_file(path, user) => bail!(
            "profiles are loaded from {}, which takes precedence over the user config file {}: \
             edit that file directly",
            path.display(),
            user.display()
        ),
        _ => Ok(()),
    }
}

/// Apply one change to the user config file and refresh the snapshot.
///
/// The change is applied to the user file as it is on disk right now — never
/// to the startup snapshot, which may come from another file and would
/// overwrite the user's own profiles. The snapshot lock is held for the whole
/// read-modify-write, so concurrent edits cannot lose each other's changes.
fn edit_user_config(
    app: &AppState,
    edit: impl FnOnce(&mut Config) -> Result<(), (StatusCode, String)>,
) -> Result<(), (StatusCode, String)> {
    let internal = |err: anyhow::Error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"));
    let mut snap = app.snap.lock().expect("snapshot lock poisoned");
    let path = user_config_path().map_err(internal)?;
    let effective = resolve_config_path(app.config_path.as_deref());
    check_profile_write(effective.as_deref(), &path)
        .map_err(|err| (StatusCode::CONFLICT, format!("{err:#}")))?;
    let mut config = if path.is_file() {
        read_user_config(&path).map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
    } else {
        Config::default()
    };
    edit(&mut config)?;
    // A value the config rules reject is the caller's mistake (400), not a
    // server failure: checked before anything is written.
    validate_config(&config).map_err(|err| (StatusCode::BAD_REQUEST, format!("{err:#}")))?;
    save_config_file(&path, &config).map_err(internal)?;
    snap.config = Some(config);
    Ok(())
}

/// Read the user config file for an edit. The error is written for an HTTP
/// client: a TOML syntax error is reported by its line number only, never
/// with the parser's own message, which quotes the offending source line or
/// value — possibly an `api_key`.
fn read_user_config(path: &StdPath) -> Result<Config, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    Config::parse(&content).map_err(|err| {
        match err.chain().find_map(|cause| cause.downcast_ref::<toml::de::Error>()) {
            Some(toml_err) => {
                let line = toml_err.span().map_or(String::new(), |span| {
                    let before = &content[..span.start.min(content.len())];
                    format!(" (line {})", before.matches('\n').count() + 1)
                });
                format!(
                    "the user config file {} is not valid TOML{line}; fix it before editing profiles",
                    path.display()
                )
            }
            // Validation messages name a profile and a setting, no secret.
            None => format!("in the user config file {}: {err:#}", path.display()),
        }
    })
}

/// Run a config through the standard validation (`Config::parse` on its TOML
/// form): confidence ranges, `default_profile` naming an existing profile.
fn validate_config(config: &Config) -> Result<()> {
    let content = toml::to_string(config).context("failed to serialize config")?;
    Config::parse(&content).map(|_| ())
}

/// Write the config file contents to `path`, creating the file if absent.
///
/// On Unix the file is created with mode `0600` and an already-existing file
/// is tightened to `0600` as well, so a plain-text `api_key` is never left
/// world-readable. The permissions are tightened *before* the contents are
/// written, so the secret is never briefly world-readable. `OpenOptions::mode`
/// only takes effect when the file is created, hence the explicit
/// `set_permissions`. Other platforms keep the default file permissions.
#[cfg(unix)]
fn write_config_file(path: &StdPath, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // Tighten before writing: an older rone may have left the file
    // world-readable, and the secret must not sit in a readable file even for an
    // instant. `mode` above only applies on create, so set them explicitly.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

/// Write the config file contents to `path` with the platform's default
/// permissions. See [`write_config_file`] for the Unix `0600` behaviour.
#[cfg(not(unix))]
fn write_config_file(path: &StdPath, content: &str) -> std::io::Result<()> {
    std::fs::write(path, content)
}

/// Serialize a config to TOML, re-parse it through the standard validation
/// (`Config::parse`), and write it to `path`, creating parent directories
/// when needed. The file is written with mode `0600` on Unix (see
/// [`write_config_file`]).
fn save_config_file(path: &StdPath, config: &Config) -> Result<()> {
    let content = toml::to_string(config).context("failed to serialize config")?;
    Config::parse(&content).with_context(|| "the edited config failed validation")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    write_config_file(path, &content)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// Start the embedded web server for `rone serve`.
///
/// Defaults: host `127.0.0.1`, port 8123. Binding a non-loopback address
/// requires a token; every `/api/*` route then demands it as a Bearer header.
pub async fn serve(
    config_path: Option<PathBuf>,
    host: Option<String>,
    port: Option<u16>,
    token: Option<String>,
) -> Result<()> {
    let host = host.unwrap_or_else(|| "127.0.0.1".to_string());
    let port = port.unwrap_or(8123);
    let auth_required = !is_loopback(&host);

    if auth_required && token.as_deref().unwrap_or("").is_empty() {
        bail!(
            "refusing to bind non-loopback host '{host}' without a token: pass --token or set RONE_SERVE_TOKEN"
        );
    }

    let config = load_config(config_path.as_deref())?;
    let presets = list_presets()?;
    let app = AppState {
        snap: Arc::new(Mutex::new(Snapshot {
            config,
            presets: presets.clone(),
        })),
        auth_required,
        token,
        config_path,
    };

    // Bind by (host, port) so names (`localhost`) and bare IPv6 addresses
    // (`::1`, or bracketed `[::1]`) work, not only `ip:port` literals.
    let bind_host = host.trim_start_matches('[').trim_end_matches(']');
    let listener = tokio::net::TcpListener::bind((bind_host, port))
        .await
        .with_context(|| format!("cannot bind {host}:{port} (is the port already in use?)"))?;

    let n_profiles = {
        let snap = app.snap.lock().expect("snapshot lock poisoned");
        snap.config.as_ref().map_or(0, |c| c.profiles.len())
    };
    let suffix = if auth_required {
        " — token required on /api/* and /mcp"
    } else {
        ""
    };
    eprintln!(
        "serving on http://{} ({n_profiles} profile(s), {} preset(s)){}",
        listener.local_addr()?,
        presets.len(),
        suffix,
    );

    axum::serve(listener, build_router(app)).await?;
    Ok(())
}

/// The console router: dashboard, JSON API and the MCP endpoint. Every
/// `/api/*` and `/mcp` route passes through [`BearerAuth`], which only
/// enforces a token when one is configured.
fn build_router(app: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/state", get(api_state))
        .route("/api/profiles", get(api_profiles).post(api_upsert_profile))
        .route("/api/presets", get(api_presets).post(api_create_preset))
        .route(
            "/api/presets/{name}",
            get(api_preset).delete(api_delete_preset),
        )
        .route("/api/profiles/{name}", delete(api_delete_profile))
        .route("/api/test", post(api_test))
        .route("/api/login", post(api_login))
        .route("/api/logout", post(api_logout))
        .route("/mcp", post(mcp_post).get(mcp_get).delete(mcp_delete))
        .layer(middleware::from_fn_with_state(app.clone(), origin_guard))
        .with_state(app)
}

/// `GET /`: the embedded console page.
async fn index() -> Html<&'static str> {
    Html(INDEX_HTML.as_str())
}

/// `GET /api/state`: version, profiles, presets (token-checked when required).
async fn api_state(State(app): State<AppState>, _auth: BearerAuth) -> Json<Value> {
    let snap = app.snap.lock().expect("snapshot lock poisoned");
    Json(state_payload(&snap, app.auth_required))
}

/// `GET /api/profiles`: the profiles of the live snapshot.
async fn api_profiles(State(app): State<AppState>, _auth: BearerAuth) -> Json<Value> {
    let snap = app.snap.lock().expect("snapshot lock poisoned");
    let s = state_payload(&snap, app.auth_required);
    Json(json!({
        "profiles": s["profiles"].clone(),
        "default_profile": s["default_profile"].clone(),
    }))
}

/// `GET /api/presets`: the preset names of the live snapshot.
async fn api_presets(State(app): State<AppState>, _auth: BearerAuth) -> Json<Value> {
    let snap = app.snap.lock().expect("snapshot lock poisoned");
    let user_copies = existing_user_preset_dir()
        .map(|dir| preset_names_in_dir(&dir))
        .unwrap_or_default();
    Json(json!({"presets": snap.presets.clone(), "user_copies": user_copies}))
}

/// The `/api/presets/{name}` payload: parsed preset plus raw TOML source,
/// loaded live so the console edits a file that really exists on disk.
/// The file is the one the preset search chain resolves — the very file
/// `rone ask`, the Test Lab and the MCP tools load — so the editor never shows
/// a copy that is not the one in use. `user_copy` tells whether that file
/// lives in the user directory (editable, deletable) or elsewhere (read-only).
fn preset_payload(name: &str) -> Result<Value> {
    preset_payload_for(name, &preset_dirs(), existing_user_preset_dir().as_deref())
}

/// The [`preset_payload`] rule, split out for testing with an explicit search
/// chain and user directory.
fn preset_payload_for(name: &str, chain: &[PathBuf], user_dir: Option<&StdPath>) -> Result<Value> {
    validate_preset_name(name)?;
    let Some(path) = find_preset(name, chain) else {
        bail!("preset '{name}' not found");
    };
    let (preset, source) = load_preset_file(&path)?;
    let user_copy = user_dir.is_some_and(|dir| path.parent() == Some(dir));
    Ok(json!({
        "name": name,
        "preset": preset,
        "source": source,
        "user_copy": user_copy,
    }))
}

/// `GET /api/presets/{name}`: 404 for an unknown name, 400 otherwise
/// (token-checked when required).
async fn api_preset(Path(name): Path<String>, _auth: BearerAuth) -> (StatusCode, Json<Value>) {
    match preset_payload(&name) {
        Ok(payload) => (StatusCode::OK, Json(payload)),
        Err(err) => {
            let message = format!("{err:#}");
            let status = if message == format!("preset '{name}' not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            error_response(status, &message)
        }
    }
}

/// `POST /api/presets`: create or replace a preset in the user preset
/// directory only. Returns 400 for an invalid name or source, 409 when a
/// preset of that name in the working directory would keep hiding the user
/// copy, 500 for I/O errors. (token-checked when required)
async fn api_create_preset(
    State(app): State<AppState>,
    _auth: BearerAuth,
    Json(body): Json<PresetBody>,
) -> (StatusCode, Json<Value>) {
    if let Err(err) = build_new_preset(&body.name, &body.source) {
        return error_response(StatusCode::BAD_REQUEST, &format!("{err:#}"));
    }
    let dir = match user_preset_dir() {
        Ok(dir) => dir,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
    };
    if let Some(shadow) = shadowing_dir(&preset_dirs(), &dir, &body.name) {
        return error_response(
            StatusCode::CONFLICT,
            &format!(
                "preset '{}' also exists in {}, which takes precedence over the user presets \
                 directory: edit that file, or save under another name",
                body.name,
                shadow.display()
            ),
        );
    }
    match write_preset_file(&dir, &body.name, &body.source) {
        Ok(()) => {
            refresh_presets(&app);
            (
                StatusCode::OK,
                Json(json!({ "name": body.name, "written": true })),
            )
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
    }
}

/// `DELETE /api/presets/{name}`: remove the user copy of a preset. Presets
/// that exist only bundled with rone are read-only (403); an unknown name
/// returns 404. (token-checked when required)
async fn api_delete_preset(
    State(app): State<AppState>,
    Path(name): Path<String>,
    _auth: BearerAuth,
) -> (StatusCode, Json<Value>) {
    if let Err(err) = validate_preset_name(&name) {
        return error_response(StatusCode::BAD_REQUEST, &format!("{err:#}"));
    }
    match user_preset_dir() {
        Ok(dir) => match delete_user_preset(&dir, &preset_dirs(), &name) {
            Ok(DeleteOutcome::Removed) => {
                refresh_presets(&app);
                (
                    StatusCode::OK,
                    Json(json!({ "name": name, "deleted": true })),
                )
            }
            Ok(DeleteOutcome::ReadOnly) => error_response(
                StatusCode::FORBIDDEN,
                &format!("preset '{name}' is bundled with rone and is read-only"),
            ),
            Ok(DeleteOutcome::NotFound) => {
                error_response(StatusCode::NOT_FOUND, &format!("preset '{name}' not found"))
            }
            Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
        },
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
    }
}

/// `POST /api/profiles`: create or replace a profile in the user config file
/// (`<config_home>/rone/rone.toml`) — the console manages the user's own
/// configuration, never versioned files. Returns 400 for an invalid name, a
/// malformed `env:` api_key reference, or values that fail config validation,
/// 409 when another config file is in effect (the write would be invisible),
/// 500 for I/O errors. The response reports `api_key_erased` when a stored key
/// was dropped because the `base_url` moved to another server. (token-checked
/// when required)
async fn api_upsert_profile(
    State(app): State<AppState>,
    _auth: BearerAuth,
    Json(body): Json<ProfileBody>,
) -> (StatusCode, Json<Value>) {
    if let Err(err) = valid_profile_name(&body.name) {
        return error_response(StatusCode::BAD_REQUEST, &format!("{err:#}"));
    }
    // Refuse a malformed `env:` reference at save time: a secret pasted right
    // after `env:` would otherwise be stored and only fail on the first call.
    if let Err(err) = body
        .api_key
        .as_deref()
        .map(rone::config::validate_api_key)
        .unwrap_or(Ok(()))
    {
        return error_response(StatusCode::BAD_REQUEST, &format!("{err:#}"));
    }
    let mut key_erased = false;
    let result = edit_user_config(&app, |config| {
        reject_masked_base_url(config, &body)?;
        let (_, erased) = upsert_profile(config, &body);
        key_erased = erased;
        Ok(())
    });
    match result {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({
                "name": body.name,
                "saved": true,
                "api_key_erased": key_erased
            })),
        ),
        Err((status, message)) => error_response(status, &message),
    }
}

/// `DELETE /api/profiles/{name}`: remove a profile from the user config file;
/// when it was the default, `default_profile` is cleared. Returns 404 when
/// the profile is not in that file, 409 when another config file is in
/// effect. (token-checked when required)
async fn api_delete_profile(
    State(app): State<AppState>,
    Path(name): Path<String>,
    _auth: BearerAuth,
) -> (StatusCode, Json<Value>) {
    let result = edit_user_config(&app, |config| {
        if remove_profile(config, &name) {
            Ok(())
        } else {
            Err((StatusCode::NOT_FOUND, format!("profile '{name}' not found")))
        }
    });
    match result {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "name": name, "deleted": true })),
        ),
        Err((status, message)) => error_response(status, &message),
    }
}

/// Body of `POST /api/login`: the token typed in the console login form.
#[derive(Deserialize)]
struct LoginBody {
    /// The bearer token to check against the server's configured token.
    token: String,
}

/// Set-Cookie header storing a validated token (or clearing the cookie).
fn cookie_header(token: &str) -> String {
    format!("{COOKIE_NAME}={token}; Path=/; SameSite=Strict; HttpOnly")
}

/// `POST /api/login`: check the typed token; on success set an HttpOnly
/// `rone_token` cookie so later requests are authenticated without the header.
async fn api_login(
    State(app): State<AppState>,
    Json(body): Json<LoginBody>,
) -> (StatusCode, HeaderMap, Json<Value>) {
    let mut headers = HeaderMap::new();
    match app.token.as_deref() {
        Some(expected) if body.token == expected => {
            headers.insert(SET_COOKIE, cookie_header(&body.token).parse().unwrap());
            (StatusCode::OK, headers, Json(json!({ "ok": true })))
        }
        Some(_) => (
            StatusCode::UNAUTHORIZED,
            headers,
            Json(json!({ "error": "invalid token" })),
        ),
        None => (
            StatusCode::UNAUTHORIZED,
            headers,
            Json(json!({ "error": "no token configured: loopback access is already open" })),
        ),
    }
}

/// `POST /api/logout`: clear the login cookie.
async fn api_logout() -> (StatusCode, HeaderMap, Json<Value>) {
    let mut headers = HeaderMap::new();
    headers.insert(
        SET_COOKIE,
        format!("{COOKIE_NAME}=; Path=/; Max-Age=0; SameSite=Strict; HttpOnly")
            .parse()
            .unwrap(),
    );
    (StatusCode::OK, headers, Json(json!({ "ok": true })))
}

/// The header a Streamable HTTP client sends to state its MCP protocol version.
const MCP_PROTOCOL_VERSION: HeaderName = HeaderName::from_static("mcp-protocol-version");

/// Resolve the protocol version for one JSON-RPC message.
///
/// `initialize` carries the version in its body, so the header is not
/// consulted; the server answers with its own version there. Otherwise the
/// `MCP-Protocol-Version` header decides: absent means the 2025-03-26 baseline
/// (text only), and a version this server does not support is an error the
/// caller turns into a `400`.
///
/// Resolving a single message (rather than a whole batch) lets a batch mix an
/// `initialize` with other calls without the `initialize` forcing the version
/// on the rest of the batch.
fn mcp_message_version(headers: &HeaderMap, message: &Value) -> Result<String, String> {
    if message.get("method").and_then(Value::as_str) == Some("initialize") {
        return Ok(mcp::PROTOCOL_VERSION.to_string());
    }
    match headers
        .get(MCP_PROTOCOL_VERSION)
        .and_then(|header| header.to_str().ok())
    {
        None => Ok(mcp::DEFAULT_HEADER_VERSION.to_string()),
        Some(version) if mcp::supports_version(version) => Ok(version.to_string()),
        Some(version) => Err(format!("Unsupported MCP-Protocol-Version: {version}")),
    }
}

/// `POST /mcp`: the MCP server over Streamable HTTP.
///
/// One JSON-RPC message (or a batch, kept for 2024-11-05 clients) per request,
/// sent as `application/json` (anything else gets `415`) and answered as
/// `application/json` with the same [`mcp::handle`] the stdio transport uses. Notifications get `202 Accepted` with no body; a body that
/// is not valid JSON gets `400` with a `-32700` parse error. The server is
/// stateless — no `Mcp-Session-Id` is issued, which the spec allows — so no
/// session state is kept between requests.
///
/// The protocol version comes from the `MCP-Protocol-Version` header (an
/// `initialize` request carries it in its body instead). Absent, it defaults to
/// the 2025-03-26 baseline; a version this server does not support gets `400`
/// with a `-32600` error. Each message in a batch resolves its own version, so
/// an `initialize` beside an `ask` does not force the `ask` onto the structured
/// version. See [`mcp_message_version`].
async fn mcp_post(
    State(app): State<AppState>,
    _auth: BearerAuth,
    headers: HeaderMap,
    body: String,
) -> Response {
    // Only `application/json` is accepted: a browser cannot send it
    // cross-site without a preflight, unlike a form or `text/plain` body.
    let is_json = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "Content-Type must be application/json" },
            })),
        )
            .into_response();
    }

    // Snapshot the config without holding the lock across the (possibly slow)
    // tool call: profile writes stay non-blocking while a request is in flight.
    let config = {
        let snap = app.snap.lock().expect("snapshot lock poisoned");
        snap.config.clone()
    };

    let value: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") },
                })),
            )
                .into_response();
        }
    };

    // The protocol version decides whether `outputSchema` and
    // `structuredContent` are sent. Each message resolves its own version: an
    // `initialize` pins it from its body, the others read the
    // `MCP-Protocol-Version` header, and an unsupported version is a `-32600`
    // error rather than a silent fallback. Resolving per message keeps an
    // `initialize` beside an `ask` from forcing the `ask` onto the structured
    // version.
    if let Some(items) = value.as_array() {
        // Resolve every message's version first, so an unsupported header fails
        // the whole batch before any tool runs.
        let mut prepared: Vec<(&Value, String)> = Vec::with_capacity(items.len());
        for item in items {
            match mcp_message_version(&headers, item) {
                Ok(version) => prepared.push((item, version)),
                Err(message) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": { "code": -32600, "message": message },
                        })),
                    )
                        .into_response();
                }
            }
        }
        // JSON-RPC batch: answer the requests, drop the notifications, and
        // report `202` when nothing in the batch expects a response.
        let mut responses = Vec::new();
        for (item, version) in prepared {
            if let Some(resp) = mcp::handle(&item.to_string(), config.as_ref(), &version).await {
                responses.push(resp);
            }
        }
        if responses.is_empty() {
            return StatusCode::ACCEPTED.into_response();
        }
        return Json(Value::Array(responses)).into_response();
    }

    let version = match mcp_message_version(&headers, &value) {
        Ok(version) => version,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": message },
                })),
            )
                .into_response();
        }
    };

    match mcp::handle(&body, config.as_ref(), &version).await {
        Some(resp) => Json(resp).into_response(),
        // `handle` returns None only for notifications (no `id`), which the
        // spec answers with 202 and no body.
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// `GET /mcp`: the spec lets a server skip the standalone SSE stream. Every
/// tool here is request/response, so the endpoint answers `405`.
async fn mcp_get() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "POST, DELETE")]).into_response()
}

/// `DELETE /mcp`: the server keeps no sessions, so terminating one is a no-op.
async fn mcp_delete() -> StatusCode {
    StatusCode::OK
}

/// Body of `POST /api/test`: one request through the exact same pipeline as
/// `rone ask` — load preset, resolve profile, build request, send or not.
#[derive(Deserialize)]
struct TestBody {
    /// Name of a known preset (bundled, local or user).
    preset: String,
    /// The ticket text sent as the request state.
    text: String,
    /// Profile from the loaded config; omitted means the default profile.
    #[serde(default)]
    profile: Option<String>,
    /// Build and display the request without sending it.
    #[serde(default)]
    dry_run: bool,
    /// Variables substituted for the preset's `{{name}}` placeholders, like
    /// `--var NAME=VALUE` on the command line.
    #[serde(default)]
    vars: BTreeMap<String, String>,
}

/// `POST /api/test`: run the same request chain as `rone ask` for one preset —
/// load it, resolve the profile, build the request, then either return it
/// untouched (`dry_run`) or send it to `/v1/systemone`, extract the answers and
/// report the measured latency with low-confidence warnings. The response also
/// carries `instructions` (question id → instruction text) and `levels`
/// (score question id → level labels) so the console can explain what each
/// row asks and how score values map to labels. 400 on invalid input, 404 on
/// an unknown preset, 502 when the endpoint is unreachable.
async fn api_test(
    State(app): State<AppState>,
    _auth: BearerAuth,
    Json(body): Json<TestBody>,
) -> (StatusCode, Json<Value>) {
    let config = app
        .snap
        .lock()
        .expect("snapshot lock poisoned")
        .config
        .clone();

    let known = match list_presets() {
        Ok(k) => k,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
    };
    if !known.iter().any(|name| name == &body.preset) {
        return error_response(
            StatusCode::NOT_FOUND,
            &format!("preset '{}' not found", body.preset),
        );
    }

    let preset = match load_preset_with_source(&body.preset) {
        Ok((preset, _source)) => preset,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
    };
    if let Err(err) = validate(&preset) {
        return error_response(StatusCode::BAD_REQUEST, &format!("{err:#}"));
    }
    let state = match read_state(&Some(body.text), &None) {
        Ok(state) => state,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    };
    let target = match resolve_target(
        config.as_ref(),
        body.profile.as_deref(),
        None,
        None,
        None,
        None,
        None,
    ) {
        Ok(target) => target,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    };
    // Build once here: a dry-run answer returns the request, and a build
    // error is a 400 (bad input), not a 502. The send below runs this same
    // request, so there is no second build to disagree with the first.
    let request = match build_request(&target.model, &state, &preset, &body.vars) {
        Ok(request) => request,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    };

    if body.dry_run {
        return (
            StatusCode::OK,
            Json(json!({
                "preset": body.preset,
                "model": target.model,
                "dry_run": true,
                "request": request,
            })),
        );
    }

    // No retries: a single console test fails fast so the editor sees the error.
    let run = match run_request(&target, &request, 0, None).await {
        Ok(run) => run,
        Err(err) => return error_response(StatusCode::BAD_GATEWAY, &format!("{err:#}")),
    };
    let elapsed_ms = run.elapsed.as_secs_f64() * 1000.0;

    let mut warnings: Vec<String> = Vec::new();
    if let Some(min) = target.min_confidence {
        for (id, confidence) in &run.below {
            match confidence {
                Some(confidence) => warnings.push(format!(
                    "answer '{id}': confidence {confidence:.2} is below threshold {min:.2}",
                )),
                None => warnings.push(format!(
                    "answer '{id}': no confidence reported, threshold is {min:.2}",
                )),
            }
        }
    }

    let levels: BTreeMap<String, Vec<String>> = score_levels(&preset)
        .into_iter()
        .map(|(id, lvls)| (id, lvls.iter().map(|l| level_label(l)).collect()))
        .collect();
    // Question instructions, so the console's QUESTION column can show what
    // each question asks instead of a bare id (issue #26).
    let instructions: BTreeMap<&str, &str> = preset
        .questions
        .iter()
        .map(|(id, q)| (id.as_str(), q.instructions.as_str()))
        .collect();

    (
        StatusCode::OK,
        Json(json!({
            "preset": body.preset,
            "model": target.model,
            "dry_run": false,
            "answers": run.answers,
            "levels": levels,
            "instructions": instructions,
            "elapsed_ms": elapsed_ms,
            "warnings": warnings,
        })),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use rone::config::{Config, DEFAULT_BASE_URL, DEFAULT_MODEL, Profile};
    use serde_json::Value;

    use super::{
        AppState, DeleteOutcome, INDEX_HTML, LoginBody, ProfileBody, Snapshot, StatusCode,
        TestBody, api_login, api_logout, api_presets, api_profiles, api_test, api_upsert_profile,
        authority_host, build_new_preset, check_profile_write, cookie_token, delete_user_preset,
        open_access_allowed, preset_payload, preset_payload_for, remove_profile, save_config_file,
        shadowing_dir, token_satisfied, upsert_profile,
    };

    /// An in-memory server state for unit tests (no token, loopback mode).
    fn app_state(config: Option<Config>, presets: Vec<String>) -> AppState {
        AppState {
            snap: Arc::new(Mutex::new(Snapshot { config, presets })),
            auth_required: false,
            token: None,
            config_path: None,
        }
    }

    /// A profile upsert body with only the given fields set.
    fn body(name: &str, default: bool) -> ProfileBody {
        ProfileBody {
            name: name.to_string(),
            base_url: None,
            model: None,
            min_confidence: Some(Some(0.8)),
            api_key: Some("env:FOO".to_string()),
            timeout: Some(Some(30)),
            default,
        }
    }

    #[test]
    fn no_token_configured_gives_open_access() {
        assert!(token_satisfied(None, None, None));
        assert!(token_satisfied(None, Some("Bearer anything"), None));
    }

    #[test]
    fn missing_or_wrong_token_is_rejected() {
        assert!(!token_satisfied(Some("secret"), None, None));
        assert!(!token_satisfied(Some("secret"), Some("Bearer wrong"), None));
        assert!(!token_satisfied(Some("secret"), Some("secret"), None));
    }

    /// An in-memory server state as bound on a non-loopback host with a token.
    fn app_with_token(token: &str) -> AppState {
        AppState {
            snap: Arc::new(Mutex::new(Snapshot {
                config: None,
                presets: Vec::new(),
            })),
            auth_required: true,
            token: Some(token.to_string()),
            config_path: None,
        }
    }

    #[test]
    fn cookie_token_reads_the_login_cookie() {
        assert!(cookie_token(None).is_none());
        assert_eq!(
            cookie_token(Some("a=1; rone_token=s3cret")),
            Some("s3cret".to_string())
        );
        assert_eq!(cookie_token(Some("rone_token=")), None);
    }

    #[test]
    fn token_satisfied_accepts_the_header_or_the_cookie() {
        assert!(!token_satisfied(Some("secret"), None, None));
        assert!(token_satisfied(Some("secret"), Some("Bearer secret"), None));
        assert!(token_satisfied(Some("secret"), None, Some("secret")));
        assert!(token_satisfied(
            None,
            Some("Bearer whatever"),
            Some("whatever")
        ));
    }

    #[tokio::test]
    async fn api_login_sets_the_http_only_cookie_on_success() {
        let app = app_with_token("s3cret");
        let (status, headers, body) = api_login(
            axum::extract::State(app),
            axum::extract::Json(LoginBody {
                token: "s3cret".into(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.0["ok"], true);
        let cookie = headers.get("set-cookie").unwrap().to_str().unwrap();
        assert!(cookie.starts_with("rone_token=s3cret"));
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    }

    #[tokio::test]
    async fn api_login_rejects_a_wrong_token() {
        let app = app_with_token("s3cret");
        let (status, _headers, body) = api_login(
            axum::extract::State(app),
            axum::extract::Json(LoginBody {
                token: "wrong".into(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body.0["error"], "invalid token");
    }

    #[tokio::test]
    async fn api_login_without_configured_token_explains_open_access() {
        let app = app_state(None, Vec::new());
        let (status, _headers, body) = api_login(
            axum::extract::State(app),
            axum::extract::Json(LoginBody { token: "x".into() }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body.0["error"],
            "no token configured: loopback access is already open"
        );
    }

    #[tokio::test]
    async fn api_logout_clears_the_cookie() {
        let (status, headers, body) = api_logout().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.0["ok"], true);
        assert!(
            headers
                .get("set-cookie")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Max-Age=0")
        );
    }

    /// `cargo test` runs with the repository root as working directory, so the
    /// bundled `presets/` files are resolvable here.
    #[test]
    fn preset_payload_serves_the_triage_preset() {
        let payload = preset_payload("triage").unwrap();
        assert_eq!(payload["name"], "triage");

        let questions = payload["preset"]["questions"].as_object().unwrap();
        assert_eq!(
            questions.keys().cloned().collect::<Vec<_>>(),
            vec!["department".to_string(), "needs_human".to_string()]
        );
        assert_eq!(questions["department"]["type"], "choice");
        assert_eq!(
            questions["department"]["options"].as_array().unwrap().len(),
            3
        );
        assert_eq!(questions["needs_human"]["type"], "noul");

        let source = payload["source"].as_str().unwrap();
        assert!(source.starts_with("# Example preset"));
        assert!(source.contains("[questions.needs_human]\ntype = \"noul\""));
    }

    #[test]
    fn preset_payload_unknown_name_is_not_found() {
        let err = preset_payload("does-not-exist").unwrap_err().to_string();
        assert_eq!(err, "preset 'does-not-exist' not found");
    }

    const SHADOW_SOURCE: &str = "[questions.q]\ntype = \"noul\"\ninstructions = \"Is it urgent?\"";

    /// A working-directory `presets/` and a user preset directory under a
    /// fresh temp root, in search-chain order (working directory first).
    fn preset_chain(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("rone-chain-{tag}-{}", std::process::id()));
        let (cwd, user) = (root.join("cwd/presets"), root.join("user/rone/presets"));
        for dir in [&cwd, &user] {
            std::fs::create_dir_all(dir).unwrap();
        }
        (root, cwd, user)
    }

    /// The editor shows the user copy when it is the file the chain resolves.
    #[test]
    fn preset_payload_serves_the_user_copy_when_it_is_the_one_in_use() {
        let (root, cwd, user) = preset_chain("user");
        std::fs::write(user.join("triage.toml"), SHADOW_SOURCE).unwrap();

        let payload = preset_payload_for("triage", &[cwd, user.clone()], Some(&user)).unwrap();
        assert_eq!(payload["user_copy"], true);
        assert_eq!(payload["name"], "triage");
        assert_eq!(payload["source"].as_str().unwrap(), SHADOW_SOURCE);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A working-directory preset comes first in the chain: it is the file
    /// `ask` and the Test Lab load, so it is the one the editor must show —
    /// read-only — even when a user copy of the same name exists.
    #[test]
    fn preset_payload_follows_the_chain_over_a_hidden_user_copy() {
        let (root, cwd, user) = preset_chain("hidden");
        let in_use = "[questions.q]\ntype = \"noul\"\ninstructions = \"In use\"";
        std::fs::write(cwd.join("triage.toml"), in_use).unwrap();
        std::fs::write(user.join("triage.toml"), SHADOW_SOURCE).unwrap();
        let chain = [cwd.clone(), user.clone()];

        let payload = preset_payload_for("triage", &chain, Some(&user)).unwrap();
        assert_eq!(payload["user_copy"], false);
        assert_eq!(payload["source"].as_str().unwrap(), in_use);
        // Saving a user copy of that name would change nothing: reported.
        assert_eq!(shadowing_dir(&chain, &user, "triage"), Some(cwd));
        assert_eq!(shadowing_dir(&chain, &user, "other"), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A garbage preset file is rejected, not served: the disk may hold a
    /// half-written file mid-save.
    #[test]
    fn preset_payload_rejects_an_unusable_file() {
        let (root, cwd, user) = preset_chain("bad");
        std::fs::write(user.join("triage.toml"), "not \"toml\" at all").unwrap();

        let err = preset_payload_for("triage", &[cwd, user.clone()], Some(&user))
            .unwrap_err()
            .to_string();
        assert!(err.contains("triage.toml"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn preset_payload_rejects_names_that_escape_the_chain() {
        let (root, cwd, user) = preset_chain("escape");
        std::fs::write(root.join("cwd/secret.toml"), SHADOW_SOURCE).unwrap();
        let err = preset_payload_for("../secret", &[cwd, user.clone()], Some(&user))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "invalid preset name '../secret'");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Without a token, only the console's own loopback origin is served:
    /// no DNS rebinding (foreign Host), no cross-site request (foreign Origin).
    #[test]
    fn open_access_is_limited_to_the_loopback_origin() {
        assert_eq!(authority_host("localhost:8123"), "localhost");
        assert_eq!(authority_host("127.0.0.1"), "127.0.0.1");
        assert_eq!(authority_host("[::1]:8123"), "[::1]");

        assert!(open_access_allowed(Some("127.0.0.1:8123"), None));
        assert!(open_access_allowed(Some("localhost:8123"), None));
        assert!(open_access_allowed(Some("[::1]:8123"), None));
        assert!(open_access_allowed(
            Some("localhost:8123"),
            Some("http://localhost:8123")
        ));
        // Foreign Host (DNS rebinding) or missing Host.
        assert!(!open_access_allowed(Some("evil.example:8123"), None));
        // Names that merely look like a loopback address are foreign names.
        assert!(!open_access_allowed(Some("127.0.0.1.evil.com:8123"), None));
        assert!(!open_access_allowed(
            Some("127.evil.com:8123"),
            Some("http://127.evil.com:8123")
        ));
        assert!(!open_access_allowed(Some("localhost.evil.com:8123"), None));
        assert!(open_access_allowed(Some("127.0.0.2:8123"), None));
        assert!(super::is_loopback("::1") && super::is_loopback("[::1]"));
        assert!(!super::is_loopback("0.0.0.0") && !super::is_loopback("127.evil.com"));
        assert!(!open_access_allowed(None, None));
        // Foreign or opaque Origin, even on the right Host.
        assert!(!open_access_allowed(
            Some("127.0.0.1:8123"),
            Some("http://evil.example")
        ));
        assert!(!open_access_allowed(
            Some("127.0.0.1:8123"),
            Some("http://localhost:8123")
        ));
        assert!(!open_access_allowed(Some("127.0.0.1:8123"), Some("null")));
    }

    #[test]
    fn profile_writes_are_refused_when_another_config_file_is_in_effect() {
        let dir = temp_dir("write-target");
        let (user, other) = (dir.join("user.toml"), dir.join("other.toml"));
        std::fs::write(&user, "").unwrap();
        std::fs::write(&other, "").unwrap();

        // No config file yet, or the user file itself: the write is visible.
        check_profile_write(None, &user).unwrap();
        check_profile_write(Some(&user), &user).unwrap();
        // Another file wins: writing the user file would be invisible.
        let err = check_profile_write(Some(&other), &user)
            .unwrap_err()
            .to_string();
        assert!(err.contains("other.toml") && err.contains("takes precedence"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The console never builds inline handlers out of names: quotes are
    /// escaped and handlers read the name from a data attribute.
    #[test]
    fn console_escapes_quotes_and_keeps_names_out_of_inline_handlers() {
        assert!(INDEX_HTML.contains("'\"': '&quot;'"));
        assert!(INDEX_HTML.contains("\"'\": '&#39;'"));
        assert!(INDEX_HTML.contains("onclick=\"selectPreset(this.dataset.name)\""));
        assert!(INDEX_HTML.contains("onclick=\"deleteProfile(this.dataset.name)\""));
        assert!(INDEX_HTML.contains("onclick=\"setDefaultProfile(this.dataset.name)\""));
        assert!(!INDEX_HTML.contains("(\\'' + esc("));
    }

    #[tokio::test]
    async fn api_profiles_and_api_presets_expose_the_snapshot() {
        let presets = vec!["triage".to_string(), "sentiment".to_string()];
        let app = app_state(None, presets);
        let profiles = api_profiles(axum::extract::State(app.clone()), super::BearerAuth)
            .await
            .0;
        assert_eq!(profiles["profiles"].as_array().unwrap().len(), 0);
        assert!(profiles["default_profile"].is_null());

        let presets_json = api_presets(axum::extract::State(app), super::BearerAuth)
            .await
            .0;
        assert_eq!(
            presets_json["presets"],
            serde_json::json!(["triage", "sentiment"])
        );
    }

    /// A secret pasted right after `env:` is refused at save time with 400, so
    /// it is never stored; the error names the problem without echoing it.
    #[tokio::test]
    async fn api_upsert_profile_refuses_a_secret_pasted_after_env() {
        // Point the effective config at a temporary path that does not exist:
        // if the `env:` guard below ever stopped firing, check_profile_write
        // would answer 409 before any write, so the test fails without ever
        // touching the real user config file.
        let app = AppState {
            snap: Arc::new(Mutex::new(Snapshot {
                config: None,
                presets: Vec::new(),
            })),
            auth_required: false,
            token: None,
            config_path: Some(temp_dir("env-guard").join("rone.toml")),
        };
        let body: ProfileBody =
            serde_json::from_str(r#"{"name":"leak","api_key":"env:sk-secret-value"}"#).unwrap();
        let (status, payload) = api_upsert_profile(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = payload.0["error"].as_str().unwrap();
        assert!(message.contains("invalid variable name"), "{message}");
        assert!(!message.contains("sk-secret-value"), "{message}");
    }

    const VALID_SOURCE: &str = "[questions.q]\ntype = \"noul\"\ninstructions = \"Is it urgent?\"";

    #[test]
    fn build_new_preset_accepts_a_valid_source() {
        build_new_preset("triage", VALID_SOURCE).unwrap();
    }

    #[test]
    fn build_new_preset_rejects_invalid_names() {
        for name in ["", "a/b", ".hidden"] {
            let err = build_new_preset(name, VALID_SOURCE)
                .unwrap_err()
                .to_string();
            assert_eq!(err, format!("invalid preset name '{name}'"));
        }
    }

    #[test]
    fn build_new_preset_rejects_malformed_toml() {
        let err = build_new_preset("triage", "questions = oops")
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("failed to parse preset TOML"), "{err}");
    }

    /// The message a handler sends is the whole cause chain: a rejected
    /// preset names the TOML problem, a rejected profile the offending value.
    #[test]
    fn console_errors_carry_their_cause() {
        let err = build_new_preset("triage", "[questions.q]\ntype = \"nope\"").unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.starts_with("failed to parse preset TOML: "),
            "{message}"
        );
        assert!(message.contains("nope"), "{message}");

        let mut config = Config::default();
        let mut invalid = body("prod", false);
        invalid.min_confidence = Some(Some(1.5));
        upsert_profile(&mut config, &invalid);
        let err = super::validate_config(&config).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "profile 'prod': min_confidence 1.5 must be between 0 and 1"
        );
        // A valid config passes.
        upsert_profile(&mut config, &body("prod", true));
        super::validate_config(&config).unwrap();
    }

    /// A broken user config is reported by line number, without the source
    /// line the TOML parser would quote (it may hold an API key).
    #[test]
    fn a_broken_user_config_never_leaks_its_content() {
        let dir = temp_dir("broken-config");
        let path = dir.join("rone.toml");
        std::fs::write(&path, "[profiles.p]\napi_key = \"TOP-SECRET\" oops\n").unwrap();
        let message = super::read_user_config(&path).unwrap_err();
        assert!(!message.contains("TOP-SECRET"), "{message}");
        assert!(message.contains("not valid TOML (line 2)"), "{message}");

        std::fs::write(
            &path,
            "[profiles.p]\napi_key = \"TOP-SECRET\"\ntimeout = \"x\"\n",
        )
        .unwrap();
        let message = super::read_user_config(&path).unwrap_err();
        assert!(
            !message.contains("TOP-SECRET") && !message.contains("\"x\""),
            "{message}"
        );

        // A validation failure keeps its (harmless) reason.
        std::fs::write(&path, "[profiles.p]\nmin_confidence = 2.0\n").unwrap();
        let message = super::read_user_config(&path).unwrap_err();
        assert!(
            message.contains("min_confidence 2 must be between 0 and 1"),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_new_preset_rejects_empty_questions() {
        let err = build_new_preset("triage", "questions = {}")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "preset defines no questions");
    }

    #[test]
    fn build_new_preset_rejects_choice_without_options() {
        let source = "[questions.q]\ntype = \"choice\"\ninstructions = \"Pick one\"\noptions = []";
        let err = build_new_preset("triage", source).unwrap_err().to_string();
        assert_eq!(
            err,
            "question 'q': a choice question needs at least one option"
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rone-serve-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn delete_user_preset_removes_the_user_copy() {
        let user = temp_dir("del");
        let chain = vec![user.clone(), temp_dir("del-chain")];
        std::fs::write(user.join("triage.toml"), VALID_SOURCE).unwrap();
        assert_eq!(
            delete_user_preset(&user, &chain, "triage").unwrap(),
            DeleteOutcome::Removed
        );
        assert!(!user.join("triage.toml").is_file());
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn delete_user_preset_reports_bundled_presets_read_only() {
        let user = temp_dir("ro");
        let bundled = temp_dir("ro-bundled");
        std::fs::write(bundled.join("triage.toml"), VALID_SOURCE).unwrap();
        assert_eq!(
            delete_user_preset(&user, &[user.clone(), bundled.clone()], "triage").unwrap(),
            DeleteOutcome::ReadOnly
        );
        assert!(bundled.join("triage.toml").is_file());
        let _ = std::fs::remove_dir_all(&user);
        let _ = std::fs::remove_dir_all(&bundled);
    }

    #[test]
    fn delete_user_preset_unknown_name_is_not_found() {
        let user = temp_dir("nf");
        assert_eq!(
            delete_user_preset(&user, std::slice::from_ref(&user), "ghost").unwrap(),
            DeleteOutcome::NotFound
        );
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn upsert_profile_applies_builtin_defaults_and_default_flag() {
        let mut config = Config::default();
        upsert_profile(&mut config, &body("prod", true));
        let prod = &config.profiles["prod"];
        assert_eq!(prod.base_url, DEFAULT_BASE_URL);
        assert_eq!(prod.model, DEFAULT_MODEL);
        assert_eq!(prod.min_confidence, Some(0.8));
        assert_eq!(prod.api_key.as_deref(), Some("env:FOO"));
        assert_eq!(prod.timeout, Some(30));
        assert_eq!(config.default_profile.as_deref(), Some("prod"));

        // A later upsert without `default: true` must keep the existing default.
        upsert_profile(&mut config, &body("staging", false));
        assert_eq!(config.default_profile.as_deref(), Some("prod"));
        assert_eq!(config.profiles.len(), 2);
    }

    /// An absent field keeps the profile's value, an explicit `null` clears
    /// it; the API key is kept either way.
    #[test]
    fn upsert_profile_keeps_absent_fields_and_clears_null_ones() {
        let mut config = Config::default();
        upsert_profile(&mut config, &body("prod", false));

        let keep: ProfileBody = serde_json::from_str(r#"{"name":"prod","model":"m2"}"#).unwrap();
        upsert_profile(&mut config, &keep);
        let prod = &config.profiles["prod"];
        assert_eq!(prod.model, "m2");
        assert_eq!(prod.min_confidence, Some(0.8));
        assert_eq!(prod.timeout, Some(30));

        let clear: ProfileBody =
            serde_json::from_str(r#"{"name":"prod","min_confidence":null,"timeout":null}"#)
                .unwrap();
        upsert_profile(&mut config, &clear);
        let prod = &config.profiles["prod"];
        assert_eq!(prod.min_confidence, None);
        assert_eq!(prod.timeout, None);
        assert_eq!(prod.api_key.as_deref(), Some("env:FOO"));
        assert_eq!(prod.model, "m2");
    }

    /// A `base_url` identical to the stored one keeps the key and erases
    /// nothing — this is what the console's "default" button resends.
    #[test]
    fn upsert_profile_keeps_key_when_base_url_is_unchanged() {
        let mut config = Config::default();
        let seed: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"https://a.example","api_key":"env:KEY"}"#,
        )
        .unwrap();
        let (_, erased) = upsert_profile(&mut config, &seed);
        assert!(!erased);

        // Same base_url, no key in the body: keep, nothing erased.
        let same: ProfileBody =
            serde_json::from_str(r#"{"name":"work","base_url":"https://a.example"}"#).unwrap();
        let (_, erased) = upsert_profile(&mut config, &same);
        assert!(!erased);
        assert_eq!(config.profiles["work"].api_key.as_deref(), Some("env:KEY"));
    }

    /// An omitted `base_url` keeps the key and erases nothing.
    #[test]
    fn upsert_profile_keeps_key_when_base_url_is_omitted() {
        let mut config = Config::default();
        let seed: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"https://a.example","api_key":"env:KEY"}"#,
        )
        .unwrap();
        upsert_profile(&mut config, &seed);

        let omit: ProfileBody = serde_json::from_str(r#"{"name":"work"}"#).unwrap();
        let (_, erased) = upsert_profile(&mut config, &omit);
        assert!(!erased);
        assert_eq!(config.profiles["work"].base_url, "https://a.example");
        assert_eq!(config.profiles["work"].api_key.as_deref(), Some("env:KEY"));
    }

    /// A `base_url` that moves erases the stored key when the body carries no
    /// new one, and reports the erasure.
    #[test]
    fn upsert_profile_erases_key_when_base_url_moves_without_a_new_key() {
        let mut config = Config::default();
        let seed: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"https://a.example","api_key":"env:KEY"}"#,
        )
        .unwrap();
        upsert_profile(&mut config, &seed);

        let moved: ProfileBody =
            serde_json::from_str(r#"{"name":"work","base_url":"https://b.example"}"#).unwrap();
        let (profile, erased) = upsert_profile(&mut config, &moved);
        assert!(erased);
        assert_eq!(profile.base_url, "https://b.example");
        assert_eq!(config.profiles["work"].api_key, None);
    }

    /// A `base_url` that moves with a new key stores that key and erases
    /// nothing.
    #[test]
    fn upsert_profile_saves_new_key_when_base_url_moves_with_a_key() {
        let mut config = Config::default();
        let seed: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"https://a.example","api_key":"env:KEY"}"#,
        )
        .unwrap();
        upsert_profile(&mut config, &seed);

        let moved: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"https://b.example","api_key":"env:NEW"}"#,
        )
        .unwrap();
        let (_, erased) = upsert_profile(&mut config, &moved);
        assert!(!erased);
        assert_eq!(config.profiles["work"].base_url, "https://b.example");
        assert_eq!(config.profiles["work"].api_key.as_deref(), Some("env:NEW"));
    }

    /// A trailing slash is not a server change: "…/v1" and "…/v1/" name the
    /// same server, so the key is kept and nothing is reported as erased.
    #[test]
    fn upsert_profile_keeps_key_when_only_a_trailing_slash_differs() {
        let mut config = Config::default();
        let seed: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"https://a.example/v1","api_key":"env:KEY"}"#,
        )
        .unwrap();
        upsert_profile(&mut config, &seed);

        let slashed: ProfileBody =
            serde_json::from_str(r#"{"name":"work","base_url":"https://a.example/v1/"}"#).unwrap();
        let (_, erased) = upsert_profile(&mut config, &slashed);
        assert!(!erased);
        assert_eq!(config.profiles["work"].api_key.as_deref(), Some("env:KEY"));
    }

    /// The edit form is filled from the masked base URL, so re-submitting it
    /// unchanged (the ✎-then-save-without-changes flow) must resolve back to
    /// the stored URL and keep the key, not store the mask and not erase it.
    #[test]
    fn upsert_profile_resolves_a_masked_echo_and_keeps_the_key() {
        let mut config = Config::default();
        let seed: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"http://user:secret@a.example/v1","api_key":"env:KEY"}"#,
        )
        .unwrap();
        upsert_profile(&mut config, &seed);

        let echo: ProfileBody =
            serde_json::from_str(r#"{"name":"work","base_url":"http://***@a.example/v1"}"#)
                .unwrap();
        let (profile, erased) = upsert_profile(&mut config, &echo);
        assert!(!erased);
        // The stored URL is kept verbatim; the mask is never written.
        assert_eq!(profile.base_url, "http://user:secret@a.example/v1");
        assert_eq!(config.profiles["work"].api_key.as_deref(), Some("env:KEY"));
    }

    /// Changing only the model over a masked-echo base URL keeps the key and
    /// the stored URL, while the model still updates.
    #[test]
    fn upsert_profile_keeps_key_when_only_the_model_changes_over_a_masked_echo() {
        let mut config = Config::default();
        let seed: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"http://user:secret@a.example/v1","api_key":"env:KEY"}"#,
        )
        .unwrap();
        upsert_profile(&mut config, &seed);

        let echo_model: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"http://***@a.example/v1","model":"m-new"}"#,
        )
        .unwrap();
        let (profile, erased) = upsert_profile(&mut config, &echo_model);
        assert!(!erased);
        assert_eq!(profile.base_url, "http://user:secret@a.example/v1");
        assert_eq!(profile.model, "m-new");
        assert_eq!(config.profiles["work"].api_key.as_deref(), Some("env:KEY"));
    }

    /// `reject_masked_base_url` accepts a profile's own masked echo and refuses
    /// any other masked value, so a mask pasted from elsewhere or for a profile
    /// that does not exist is never stored.
    #[test]
    fn reject_masked_base_url_accepts_an_echo_and_refuses_other_masks() {
        let mut config = Config::default();
        let seed: ProfileBody = serde_json::from_str(
            r#"{"name":"work","base_url":"http://user:secret@a.example/v1","api_key":"env:KEY"}"#,
        )
        .unwrap();
        upsert_profile(&mut config, &seed);

        // The stored profile's own masked form is accepted (resolved back later).
        let echo: ProfileBody =
            serde_json::from_str(r#"{"name":"work","base_url":"http://***@a.example/v1"}"#)
                .unwrap();
        assert!(super::reject_masked_base_url(&config, &echo).is_ok());

        // A mask for a different URL is refused with 400.
        let other: ProfileBody =
            serde_json::from_str(r#"{"name":"work","base_url":"http://***@b.example/v1"}"#)
                .unwrap();
        let err = super::reject_masked_base_url(&config, &other).unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.contains("masked"), "{}", err.1);

        // A mask for a profile that does not exist is refused too.
        let ghost: ProfileBody =
            serde_json::from_str(r#"{"name":"ghost","base_url":"http://***@a.example/v1"}"#)
                .unwrap();
        assert!(super::reject_masked_base_url(&config, &ghost).is_err());

        // A real URL (no mask) is always accepted.
        let real: ProfileBody =
            serde_json::from_str(r#"{"name":"work","base_url":"http://user:secret@a.example/v1"}"#)
                .unwrap();
        assert!(super::reject_masked_base_url(&config, &real).is_ok());
    }

    /// The Test Lab substitutes `{{name}}` placeholders like `--var` does.
    #[tokio::test]
    async fn api_test_substitutes_variables() {
        let app = app_state(None, vec!["triage".to_string()]);
        let mut request = test_body("triage", TEST_STATE, None, true);
        request.vars = BTreeMap::from([("unused".to_string(), "x".to_string())]);
        let (status, json) = api_test(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(request),
        )
        .await;
        // Extra variables are harmless; the request is built as usual.
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json["request"]["questions"]["department"]["instructions"],
            "Who should handle this?"
        );
        // The body accepts a `vars` object.
        let parsed: TestBody =
            serde_json::from_str(r#"{"preset":"p","text":"t","vars":{"team":"support"}}"#).unwrap();
        assert_eq!(parsed.vars["team"], "support");
    }

    #[test]
    fn remove_profile_clears_the_default_and_reports_missing_names() {
        let mut config = Config::default();
        upsert_profile(&mut config, &body("prod", true));
        assert!(remove_profile(&mut config, "prod"));
        assert_eq!(config.default_profile, None);
        assert!(!remove_profile(&mut config, "ghost"));
    }

    #[test]
    fn save_config_file_round_trips_through_parse() {
        let dir = temp_dir("cfg").join("nested");
        let path = dir.join("rone.toml");
        let mut config = Config::default();
        upsert_profile(&mut config, &body("prod", true));

        save_config_file(&path, &config).unwrap();
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.contains(r#"api_key = "env:FOO""#));
        assert_eq!(Config::parse(&content).unwrap(), config);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// A freshly created config file is owner-only (`0600`), so a plain-text
    /// `api_key` is not world-readable.
    #[test]
    #[cfg(unix)]
    fn config_file_is_written_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("cfg-perm-new");
        let path = dir.join("rone.toml");
        let mut config = Config::default();
        upsert_profile(&mut config, &body("prod", true));

        save_config_file(&path, &config).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An already-existing world-readable config file is tightened to `0600`
    /// on the next write (an older rone may have left it readable).
    #[test]
    #[cfg(unix)]
    fn config_file_tightens_an_existing_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("cfg-perm-tighten");
        let path = dir.join("rone.toml");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut config = Config::default();
        upsert_profile(&mut config, &body("prod", true));

        save_config_file(&path, &config).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_json_never_surfaces_the_api_key() {
        let name = "prod";
        for key in ["env:RONE_KEY", "sk-secret"] {
            let p = super::profile_json(
                name,
                &Profile {
                    api_key: Some(key.to_string()),
                    ..Profile::default()
                },
                Some(name),
            );
            assert!(p.get("api_key").is_none());
        }
    }

    /// The base URL is shown with its credentials masked, so /api/state and
    /// /api/profiles never surface a password embedded in a profile URL.
    #[test]
    fn profile_json_masks_base_url_credentials() {
        let p = super::profile_json(
            "work",
            &Profile {
                base_url: "http://user:secret@a.example/v1".to_string(),
                api_key: Some("env:KEY".to_string()),
                ..Profile::default()
            },
            Some("work"),
        );
        assert_eq!(p["base_url"], "http://***@a.example/v1");
        assert!(p.get("api_key").is_none());
    }

    const TEST_STATE: &str = "I was billed twice for the same invoice.";

    fn test_body(preset: &str, text: &str, profile: Option<&str>, dry_run: bool) -> TestBody {
        TestBody {
            preset: preset.to_string(),
            text: text.to_string(),
            profile: profile.map(str::to_string),
            dry_run,
            vars: BTreeMap::new(),
        }
    }

    /// `cargo test` runs with the repository root as working directory, so the
    /// bundled `presets/` files are resolvable here.
    #[tokio::test]
    async fn api_test_dry_run_builds_the_same_request_as_ask() {
        let app = app_state(None, vec!["triage".to_string()]);
        let (_, json) = api_test(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(test_body("triage", TEST_STATE, None, true)),
        )
        .await;

        assert!(json["dry_run"].as_bool().unwrap());
        assert_eq!(json["model"], DEFAULT_MODEL);
        let request = &json["request"];
        assert_eq!(request["state"], TEST_STATE);
        let department = &request["questions"]["department"];
        assert_eq!(department["type"], "choice");
        assert_eq!(department["instructions"], "Who should handle this?");
        // The endpoint expects criteria as option -> description.
        assert_eq!(department["criteria"]["billing"], "billing issues");
        assert_eq!(department["criteria"]["technical"], "technical issues");
        assert_eq!(department["criteria"]["sales"], "sales issues");
        let needs_human = &request["questions"]["needs_human"];
        assert_eq!(needs_human["type"], "noul");
        assert!(needs_human.get("criteria").is_none());
    }

    #[tokio::test]
    async fn api_test_unknown_preset_is_404() {
        let app = app_state(None, vec!["triage".to_string()]);
        let (status, json) = api_test(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(test_body("ghost", TEST_STATE, None, true)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json["error"], "preset 'ghost' not found");
    }

    #[tokio::test]
    async fn api_test_empty_text_is_400() {
        let app = app_state(None, vec!["triage".to_string()]);
        let (status, json) = api_test(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(test_body("triage", "", None, true)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            json["error"],
            "empty input: provide text with --text, --file, or stdin"
        );
    }

    #[tokio::test]
    async fn api_test_unknown_profile_without_config_is_400() {
        let app = app_state(None, vec!["triage".to_string()]);
        let (status, json) = api_test(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(test_body("triage", TEST_STATE, Some("prod"), true)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            json["error"],
            "unknown profile 'prod': no rone.toml found (looked for $RONE_CONFIG, ./rone.toml and ~/.config/rone/rone.toml)"
        );
    }

    /// Serve the deterministic mock in-process on an ephemeral port and return
    /// it, so tests have no dependence on a binary being present on disk.
    async fn spawn_mock() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock listener");
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, rone::mock::mock_router())
                .await
                .expect("serve mock");
        });
        wait_for_port(port).await;
        port
    }

    /// Wait until something accepts connections on `port` (bounded to 5 s).
    async fn wait_for_port(port: u16) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match std::net::TcpStream::connect(("127.0.0.1", port)) {
                Ok(_) => return,
                Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                Err(_) => panic!("test server on port {port} did not start"),
            }
        }
    }

    /// Bind the console router on an ephemeral loopback port and return its
    /// base URL, like `serve()` does but with an injectable state.
    async fn spawn_server(
        config: Option<Config>,
        presets: Vec<String>,
        token: Option<String>,
    ) -> String {
        let app = AppState {
            snap: Arc::new(Mutex::new(Snapshot { config, presets })),
            auth_required: token.is_some(),
            token,
            config_path: None,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, super::build_router(app))
                .await
                .expect("serve test router");
        });
        wait_for_port(port).await;
        format!("http://127.0.0.1:{port}")
    }

    /// POST a JSON-RPC body to `/mcp`, returning the status and the parsed
    /// body (None when the response has no JSON body, e.g. 202/200 empty).
    async fn mcp_post_json(
        base: &str,
        token: Option<&str>,
        body: &str,
    ) -> (StatusCode, Option<Value>) {
        mcp_post_json_with_version(base, token, body, None).await
    }

    /// Like [`mcp_post_json`], but sends the `MCP-Protocol-Version` header when
    /// `version` is `Some`, so a test can pin the protocol version.
    async fn mcp_post_json_with_version(
        base: &str,
        token: Option<&str>,
        body: &str,
        version: Option<&str>,
    ) -> (StatusCode, Option<Value>) {
        let client = reqwest::Client::new();
        let mut request = client
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(version) = version {
            request = request.header("mcp-protocol-version", version);
        }
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.expect("POST /mcp");
        let status = response.status();
        let bytes = response.bytes().await.expect("read /mcp body");
        let value = serde_json::from_slice(&bytes).ok();
        (status, value)
    }

    /// Full round trip against the in-process mock: pinned answers, exactly one
    /// low-confidence warning, positive measured latency.
    #[tokio::test]
    async fn api_test_against_mock_pins_answers_and_latency() {
        let port = spawn_mock().await;

        let config = Config {
            default_profile: Some("mock".into()),
            profiles: BTreeMap::from([(
                "mock".to_string(),
                Profile {
                    base_url: format!("http://127.0.0.1:{port}/v1"),
                    model: DEFAULT_MODEL.to_string(),
                    min_confidence: Some(0.9),
                    api_key: None,
                    timeout: Some(5),
                },
            )]),
        };
        let app = app_state(Some(config), vec!["triage".to_string()]);
        let (status, json) = api_test(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(test_body("triage", TEST_STATE, Some("mock"), false)),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(!json["dry_run"].as_bool().unwrap());
        // Pinned mock values for this state + preset: department → sales.
        let answers = &json["answers"];
        assert_eq!(answers["department"]["choice"], "sales");
        assert_eq!(answers["department"]["confidence"].as_f64(), Some(0.977));
        assert_eq!(answers["needs_human"]["noul"].as_f64(), Some(0.761));
        // The response carries the question instructions for the console's
        // QUESTION column (issue #26).
        assert_eq!(
            json["instructions"]["needs_human"],
            serde_json::json!("A human must handle this.")
        );
        // Only `needs_human` sits under the 0.9 threshold, in preset order.
        assert_eq!(
            json["warnings"],
            serde_json::json!(["answer 'needs_human': confidence 0.76 is below threshold 0.90"])
        );
        assert!(json["elapsed_ms"].as_f64().unwrap() > 0.0);
    }

    /// The severity preset ships score levels, so the test response carries the
    /// extracted level labels for the console to render instead of raw indices.
    #[tokio::test]
    async fn api_test_severity_returns_score_levels() {
        let port = spawn_mock().await;

        let config = Config {
            default_profile: Some("mock".into()),
            profiles: BTreeMap::from([(
                "mock".to_string(),
                Profile {
                    base_url: format!("http://127.0.0.1:{port}/v1"),
                    model: DEFAULT_MODEL.to_string(),
                    min_confidence: None,
                    api_key: None,
                    timeout: Some(5),
                },
            )]),
        };
        let app = app_state(Some(config), vec!["severity".to_string()]);
        let (status, json) = api_test(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(test_body("severity", TEST_STATE, Some("mock"), false)),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        // The mock pins severity to index 4 for this state.
        assert_eq!(json["answers"]["severity"]["score"], serde_json::json!(4));
        // The level labels are sent so the console can render "Critical".
        assert_eq!(
            json["levels"]["severity"],
            serde_json::json!(["Minor", "Moderate", "Serious", "Severe", "Critical"])
        );
    }

    #[tokio::test]
    async fn api_test_unreachable_endpoint_is_502() {
        let config = Config {
            default_profile: Some("mock".into()),
            profiles: BTreeMap::from([(
                "mock".to_string(),
                Profile {
                    base_url: "http://127.0.0.1:1/v1".to_string(),
                    ..Profile::default()
                },
            )]),
        };
        let app = app_state(Some(config), vec!["triage".to_string()]);
        let (status, json) = api_test(
            axum::extract::State(app),
            super::BearerAuth,
            axum::extract::Json(test_body("triage", TEST_STATE, Some("mock"), false)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(
            json["error"]
                .as_str()
                .unwrap()
                .starts_with("failed to reach")
        );
    }

    /// The console ships in English by default and carries both language
    /// catalogs plus the EN|FR switcher (issue #7).
    #[test]
    fn index_html_is_english_by_default_with_both_catalogs() {
        assert!(INDEX_HTML.starts_with("<!doctype html>\n<html lang=\"en\">"));
        // Static markup is English and tagged for translation.
        assert!(INDEX_HTML.contains("data-i18n=\"h1\">Decision console<"));
        assert!(INDEX_HTML.contains("data-i18n=\"logout\">Log out<"));
        assert!(INDEX_HTML.contains("data-i18n-placeholder=\"api_key_placeholder\""));
        // The switcher and both catalogs are present.
        assert!(INDEX_HTML.contains("id=\"lang-en\""));
        assert!(INDEX_HTML.contains("id=\"lang-fr\""));
        assert!(INDEX_HTML.contains("const I18N = {"));
        assert!(INDEX_HTML.contains("  en: {"));
        assert!(INDEX_HTML.contains("  fr: {"));
        // The choice is persisted and applied on load.
        assert!(INDEX_HTML.contains("localStorage.getItem('rone_lang')"));
        assert!(INDEX_HTML.contains("localStorage.setItem('rone_lang', lang)"));
        assert!(INDEX_HTML.contains("applyLang();\nrefresh();"));
    }

    /// Issue #16: user-visible dynamic strings (example text, score label,
    /// elapsed unit, user badge, HTTP fallback, delete-profile label) live in
    /// the i18n catalogs instead of being hardcoded in the renderers.
    #[test]
    fn dynamic_strings_are_covered_by_i18n() {
        // Example text has EN and FR variants, switched with the language.
        assert!(INDEX_HTML.contains("const EXAMPLE_TEXT = {"));
        assert!(INDEX_HTML.contains("I was billed twice"));
        assert!(INDEX_HTML.contains("rembourser le doublon"));
        // Renderers reference the keys, not literals.
        assert!(INDEX_HTML.contains("t('word_score')"));
        assert!(INDEX_HTML.contains("t('unit_ms')"));
        assert!(INDEX_HTML.contains("t('chip_user')"));
        assert!(INDEX_HTML.contains("t('err_http')"));
        assert!(INDEX_HTML.contains("t('btn_delete_profile')"));
        // Both catalogs define the new keys (EN/FR differ where it matters).
        assert!(INDEX_HTML.contains("btn_delete_profile: 'Delete profile'"));
        assert!(INDEX_HTML.contains("btn_delete_profile: 'Supprimer le profil'"));
        assert!(INDEX_HTML.contains("lang_group_aria: 'Langue'"));
    }

    /// Issue #18: the answer column renders `noul` and `prob` answers instead
    /// of falling through to a dash, mirroring the CLI. The yes/no labels go
    /// through the i18n catalogs (EN `yes`/`no`, FR `oui`/`non`).
    #[test]
    fn answer_column_renders_noul_and_prob() {
        // The renderer branches on noul and prob, not just score/choice.
        assert!(INDEX_HTML.contains("a.noul != null"));
        assert!(INDEX_HTML.contains("a.prob != null"));
        // noul renders with the translated verdict label, prob with its percent.
        assert!(INDEX_HTML.contains("t('word_yes')"));
        // Both catalogs define the yes and no labels.
        assert!(INDEX_HTML.contains("word_yes: 'yes'"));
        assert!(INDEX_HTML.contains("word_yes: 'oui'"));
        assert!(INDEX_HTML.contains("word_no: 'no'"));
        assert!(INDEX_HTML.contains("word_no: 'non'"));
    }

    /// Issue #24: noul answers render the yes/no verdict with the verdict
    /// confidence (max(p, 1 - p)), not the raw yes probability — a confident
    /// "no" reads as confident in the console.
    #[test]
    fn noul_column_renders_verdict_and_confidence() {
        // The verdict branches on p >= 0.5.
        assert!(INDEX_HTML.contains("a.noul >= 0.5"));
        // The displayed value and confidence column both use max(p, 1 - p).
        assert!(INDEX_HTML.contains("Math.max(a.noul, 1 - a.noul)"));
    }

    /// Issue #25: non-integer score keys render the rounded level label plus
    /// the raw value instead of the bare float.
    #[test]
    fn score_column_labels_non_integer_keys() {
        assert!(INDEX_HTML.contains("Math.round(idx)"));
        assert!(INDEX_HTML.contains("idx.toFixed(2)"));
    }

    /// Issue #26: the QUESTION column shows the preset's instructions under
    /// the id instead of a bare id.
    #[test]
    fn question_column_shows_instructions() {
        assert!(INDEX_HTML.contains("r.instructions"));
        assert!(INDEX_HTML.contains("q-note"));
    }

    // -------------------------------------------------------------------
    // MCP over Streamable HTTP (`POST /mcp`) — stateless, no sessions.
    // -------------------------------------------------------------------

    /// `initialize` echoes a supported protocol version and reports the
    /// server info, falling back to the newest supported version otherwise.
    #[tokio::test]
    async fn mcp_initialize_pins_protocol_and_server_info() {
        let base = spawn_server(None, vec!["triage".to_string()], None).await;

        let (status, body) = mcp_post_json(
            &base,
            None,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = body.unwrap();
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 1);
        assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(
            body["result"]["capabilities"]["tools"],
            serde_json::json!({})
        );
        assert_eq!(body["result"]["serverInfo"]["name"], "rone");

        // An unsupported version falls back to the newest supported one.
        let (status, body) = mcp_post_json(
            &base,
            None,
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.unwrap()["result"]["protocolVersion"], "2025-06-18");
    }

    /// `tools/list` pins exactly the four tools, in order, with their
    /// required arguments.
    #[tokio::test]
    async fn mcp_tools_list_pins_the_four_tools() {
        let base = spawn_server(None, vec!["triage".to_string()], None).await;

        let (status, body) = mcp_post_json(
            &base,
            None,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tools = body.unwrap()["result"]["tools"]
            .as_array()
            .cloned()
            .unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["list_presets", "list_profiles", "ask", "batch"]);
        assert_eq!(
            tools[2]["inputSchema"]["required"],
            serde_json::json!(["preset", "state"])
        );
        assert_eq!(
            tools[3]["inputSchema"]["required"],
            serde_json::json!(["preset", "states"])
        );
    }

    /// A notification (no `id`) gets `202 Accepted` and an empty body.
    #[tokio::test]
    async fn mcp_notification_gets_202_and_no_body() {
        let base = spawn_server(None, vec![], None).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .body(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .send()
            .await
            .expect("POST notification");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(response.bytes().await.unwrap().is_empty());
    }

    /// A body that is not valid JSON gets `400` with a `-32700` parse error.
    #[tokio::test]
    async fn mcp_invalid_json_gets_400_parse_error() {
        let base = spawn_server(None, vec![], None).await;
        let (status, body) = mcp_post_json(&base, None, "this is not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.unwrap();
        assert_eq!(body["id"], Value::Null);
        assert_eq!(body["error"]["code"], -32700);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("Parse error:")
        );
    }

    /// An unknown method gets the JSON-RPC `-32601` error over HTTP 200.
    #[tokio::test]
    async fn mcp_unknown_method_gets_minus_32601() {
        let base = spawn_server(None, vec![], None).await;
        let (status, body) = mcp_post_json(
            &base,
            None,
            r#"{"jsonrpc":"2.0","id":9,"method":"bogus/method"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = body.unwrap();
        assert_eq!(body["id"], 9);
        assert_eq!(body["error"]["code"], -32601);
        assert_eq!(body["error"]["message"], "Method not found: bogus/method");
    }

    /// With a token configured, `/mcp` demands it like every `/api/*` route:
    /// missing or wrong → 401, correct → 200.
    #[tokio::test]
    async fn mcp_requires_the_token_when_one_is_configured() {
        let base = spawn_server(None, vec!["triage".to_string()], Some("secret".to_string())).await;
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

        let (status, _) = mcp_post_json(&base, None, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = mcp_post_json(&base, Some("wrong"), request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = mcp_post_json(&base, Some("secret"), request).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.unwrap()["result"]["tools"].is_array());
    }

    /// A cross-site page can only POST "simple" bodies (`text/plain`, forms)
    /// without a preflight, and always sends its `Origin`: both are refused
    /// before any tool runs.
    #[tokio::test]
    async fn mcp_refuses_cross_site_requests() {
        let base = spawn_server(None, vec!["triage".to_string()], None).await;
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let client = reqwest::Client::new();

        let plain = client
            .post(format!("{base}/mcp"))
            .header("content-type", "text/plain")
            .body(request)
            .send()
            .await
            .expect("POST text/plain");
        assert_eq!(plain.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        let foreign_origin = client
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .header("origin", "http://evil.example")
            .body(request)
            .send()
            .await
            .expect("POST with a foreign Origin");
        assert_eq!(foreign_origin.status(), StatusCode::FORBIDDEN);

        let rebound_host = client
            .get(format!("{base}/api/state"))
            .header("host", "evil.example")
            .send()
            .await
            .expect("GET with a foreign Host");
        assert_eq!(rebound_host.status(), StatusCode::FORBIDDEN);

        // The console's own origin still works.
        let own_origin = client
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json; charset=utf-8")
            .header("origin", &base)
            .body(request)
            .send()
            .await
            .expect("POST with the console origin");
        assert_eq!(own_origin.status(), StatusCode::OK);
    }

    /// `GET /mcp` answers `405` (no standalone SSE stream); `DELETE /mcp` is
    /// a no-op `200` because the server keeps no sessions.
    #[tokio::test]
    async fn mcp_get_is_405_and_delete_is_200() {
        let base = spawn_server(None, vec![], None).await;
        let client = reqwest::Client::new();

        let get = client
            .get(format!("{base}/mcp"))
            .send()
            .await
            .expect("GET /mcp");
        assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            get.headers().get("allow").and_then(|v| v.to_str().ok()),
            Some("POST, DELETE")
        );

        let delete = client
            .delete(format!("{base}/mcp"))
            .send()
            .await
            .expect("DELETE /mcp");
        assert_eq!(delete.status(), StatusCode::OK);
        assert!(delete.bytes().await.unwrap().is_empty());
    }

    /// A JSON-RPC batch (2024-11-05 clients) gets one response per request;
    /// notifications inside the batch are dropped.
    #[tokio::test]
    async fn mcp_batch_answers_requests_and_drops_notifications() {
        let base = spawn_server(None, vec!["triage".to_string()], None).await;
        let body = serde_json::json!([
            { "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } },
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "id": 3, "method": "ping" },
        ]);
        let (status, resp) = mcp_post_json(&base, None, &body.to_string()).await;
        assert_eq!(status, StatusCode::OK);
        let items = resp.unwrap().as_array().cloned().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], 1);
        assert_eq!(items[0]["result"]["serverInfo"]["name"], "rone");
        assert_eq!(items[1]["id"], 3);
        assert_eq!(items[1]["result"], serde_json::json!({}));
    }

    /// `tools/call ask` against the in-process mock: the rendered answer is
    /// pinned, the below-threshold warning comes first, and `isError` is true.
    #[tokio::test]
    async fn mcp_ask_against_mock_pins_the_rendered_answer() {
        let port = spawn_mock().await;

        let config = Config {
            default_profile: Some("mock".into()),
            profiles: BTreeMap::from([(
                "mock".to_string(),
                Profile {
                    base_url: format!("http://127.0.0.1:{port}/v1"),
                    model: DEFAULT_MODEL.to_string(),
                    min_confidence: Some(0.9),
                    api_key: None,
                    timeout: Some(5),
                },
            )]),
        };
        let base = spawn_server(Some(config), vec!["triage".to_string()], None).await;

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "ask",
                "arguments": { "preset": "triage", "state": TEST_STATE, "profile": "mock" }
            }
        });
        let (status, body) = mcp_post_json(&base, None, &request.to_string()).await;
        assert_eq!(status, StatusCode::OK);

        // Pinned mock values for this state: department → sales at 0.977,
        // needs_human at 0.761 — below the 0.9 threshold, so the call is
        // flagged and the warning is prepended.
        let result = &body.unwrap()["result"];
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with(
            "warning: answer 'needs_human': confidence 0.76 is below threshold 0.90\n"
        ));
        assert!(text.contains("department:"));
        assert!(text.contains("sales"));
        assert!(text.contains("97.70%"));
        assert!(text.contains("76.10%"));
    }

    /// With no `MCP-Protocol-Version` header the request is the 2025-03-26
    /// baseline: text only, so `tools/list` carries no `outputSchema`.
    #[tokio::test]
    async fn mcp_tools_list_without_header_has_no_output_schema() {
        let base = spawn_server(None, vec!["triage".to_string()], None).await;
        let (status, body) = mcp_post_json(
            &base,
            None,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tools = body.unwrap()["result"]["tools"]
            .as_array()
            .cloned()
            .unwrap();
        for tool in &tools {
            assert!(tool.get("outputSchema").is_none());
        }
    }

    /// The `MCP-Protocol-Version: 2025-06-18` header turns on structured
    /// output: `ask` and `batch` advertise an `outputSchema`, the `list_*`
    /// tools do not.
    #[tokio::test]
    async fn mcp_tools_list_with_structured_header_has_output_schema() {
        let base = spawn_server(None, vec!["triage".to_string()], None).await;
        let (status, body) = mcp_post_json_with_version(
            &base,
            None,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            Some("2025-06-18"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tools = body.unwrap()["result"]["tools"]
            .as_array()
            .cloned()
            .unwrap();
        assert!(tools[2].get("outputSchema").is_some());
        assert!(tools[3].get("outputSchema").is_some());
        assert!(tools[0].get("outputSchema").is_none());
        assert!(tools[1].get("outputSchema").is_none());
    }

    /// A header naming a version this server does not support is refused with
    /// `400` and a `-32600` error, not silently downgraded.
    #[tokio::test]
    async fn mcp_unsupported_protocol_header_gets_400() {
        let base = spawn_server(None, vec!["triage".to_string()], None).await;
        let (status, body) = mcp_post_json_with_version(
            &base,
            None,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            Some("1999-01-01"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.unwrap();
        assert_eq!(body["id"], Value::Null);
        assert_eq!(body["error"]["code"], -32600);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("Unsupported MCP-Protocol-Version:")
        );
    }

    /// `initialize` carries its version in the body, so an unsupported header
    /// is not consulted: the request still succeeds.
    #[tokio::test]
    async fn mcp_initialize_ignores_an_unsupported_header() {
        let base = spawn_server(None, vec!["triage".to_string()], None).await;
        let (status, body) = mcp_post_json_with_version(
            &base,
            None,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            Some("1999-01-01"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.unwrap()["result"]["protocolVersion"], "2025-06-18");
    }

    /// `tools/call ask` against the mock on the structured version: the text
    /// blocks are unchanged and `structuredContent` carries the answers and the
    /// below-threshold id. Without the header, the field is absent.
    #[tokio::test]
    async fn mcp_ask_structured_content_against_mock() {
        let port = spawn_mock().await;
        let config = Config {
            default_profile: Some("mock".into()),
            profiles: BTreeMap::from([(
                "mock".to_string(),
                Profile {
                    base_url: format!("http://127.0.0.1:{port}/v1"),
                    model: DEFAULT_MODEL.to_string(),
                    min_confidence: Some(0.9),
                    api_key: None,
                    timeout: Some(5),
                },
            )]),
        };
        let base = spawn_server(Some(config), vec!["triage".to_string()], None).await;
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "ask",
                "arguments": { "preset": "triage", "state": TEST_STATE, "profile": "mock" }
            }
        });
        let request = request.to_string();

        // Structured version: the field is present with the answers and the
        // below-threshold id.
        let (status, body) =
            mcp_post_json_with_version(&base, None, &request, Some("2025-06-18")).await;
        assert_eq!(status, StatusCode::OK);
        let result = &body.unwrap()["result"];
        let structured = &result["structuredContent"];
        let answers = structured["answers"].as_object().unwrap();
        let keys: Vec<&str> = answers.keys().map(String::as_str).collect();
        // The triage preset asks two questions: department (choice) and
        // needs_human (noul).
        assert_eq!(keys, vec!["department", "needs_human"]);
        let below = structured["below_threshold"].as_array().unwrap();
        assert_eq!(below.len(), 1);
        assert_eq!(below[0]["id"], "needs_human");
        let confidence = below[0]["confidence"].as_f64().unwrap();
        assert!(
            confidence < 0.9,
            "confidence {confidence} should be below threshold"
        );
        // A confidence below the threshold flags isError, yet the answers still
        // exist and stay in structuredContent for the client to use.
        assert_eq!(
            result["isError"],
            serde_json::Value::Bool(true),
            "a below-threshold answer should mark isError"
        );
        assert_eq!(
            structured["answers"].as_object().map(|o| o.len()),
            Some(2),
            "structuredContent keeps the answers even when isError is set"
        );

        // No header: the 2025-03-26 baseline omits the field, text only.
        let (status, body) = mcp_post_json(&base, None, &request).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.unwrap()["result"].get("structuredContent").is_none());
    }

    /// `tools/call batch` against the in-process mock: `structuredContent` is an
    /// object (not an array) carrying one row per input plus the tallies and
    /// the warnings, and it is present even without `json: true`.
    #[tokio::test]
    async fn mcp_batch_structured_content_is_an_object_with_tallies() {
        let port = spawn_mock().await;

        let config = Config {
            default_profile: Some("mock".into()),
            profiles: BTreeMap::from([(
                "mock".to_string(),
                Profile {
                    base_url: format!("http://127.0.0.1:{port}/v1"),
                    model: DEFAULT_MODEL.to_string(),
                    // No threshold: the warnings array stays empty.
                    min_confidence: None,
                    api_key: None,
                    timeout: Some(5),
                },
            )]),
        };
        let base = spawn_server(Some(config), vec!["triage".to_string()], None).await;

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "batch",
                "arguments": {
                    "preset": "triage",
                    "states": ["I was billed twice.", "My call dropped."]
                }
            }
        });
        let request = request.to_string();

        // Structured version: an object with one row per input and the tallies.
        let (status, body) =
            mcp_post_json_with_version(&base, None, &request, Some("2025-06-18")).await;
        assert_eq!(status, StatusCode::OK);
        let result = &body.unwrap()["result"];
        let structured = &result["structuredContent"];
        // Not an array: an envelope object, as the MCP spec requires.
        assert!(
            structured.is_object(),
            "structuredContent must be an object"
        );
        let rows = structured["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["index"], 1);
        assert_eq!(rows[1]["index"], 2);
        assert_eq!(structured["done"], 2);
        assert_eq!(structured["failed"], 0);
        assert_eq!(structured["not_sent"], 0);
        // No threshold set: the warnings array is present but empty.
        let warnings = structured["warnings"].as_array().unwrap();
        assert!(warnings.is_empty());

        // No header: the 2025-03-26 baseline omits the field, text only.
        let (status, body) = mcp_post_json(&base, None, &request).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.unwrap()["result"].get("structuredContent").is_none());
    }

    /// A batch with a confidence threshold: each row carries its own
    /// `below_threshold` list, shaped like `ask` returns, and together the rows'
    /// lists account for every warning line. The mock's noul answer is always
    /// below 0.95, so the warnings are never empty here. With no failure, the
    /// low confidence alone still flags `isError`, exactly like `ask`.
    #[tokio::test]
    async fn mcp_batch_structured_content_flags_below_threshold_per_entry() {
        let port = spawn_mock().await;

        let config = Config {
            default_profile: Some("mock".into()),
            profiles: BTreeMap::from([(
                "mock".to_string(),
                Profile {
                    base_url: format!("http://127.0.0.1:{port}/v1"),
                    model: DEFAULT_MODEL.to_string(),
                    // The noul answer is always below 0.95 with the mock, so
                    // every input has at least one below-threshold answer.
                    min_confidence: Some(0.95),
                    api_key: None,
                    timeout: Some(5),
                },
            )]),
        };
        let base = spawn_server(Some(config), vec!["triage".to_string()], None).await;

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "batch",
                "arguments": {
                    "preset": "triage",
                    "states": ["I was billed twice.", "My call dropped."]
                }
            }
        });
        let request = request.to_string();

        let (status, body) =
            mcp_post_json_with_version(&base, None, &request, Some("2025-06-18")).await;
        assert_eq!(status, StatusCode::OK);
        let result = &body.unwrap()["result"];
        // A below-threshold answer flags isError even when nothing fails,
        // exactly like ask. This batch has no failure, so the flag can only
        // come from the low confidence.
        assert_eq!(
            result["isError"],
            serde_json::Value::Bool(true),
            "a below-threshold answer should mark isError"
        );
        let structured = &result["structuredContent"];

        // A threshold is set, so the warnings are present and non-empty.
        let warnings = structured["warnings"].as_array().unwrap();
        assert!(
            !warnings.is_empty(),
            "the noul answer is always below 0.95, so a warning is expected"
        );

        let rows = structured["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);

        // Each row's below_threshold counts its flagged answers; together they
        // account for every warning line, so the two views cannot drift apart.
        let flagged: usize = rows
            .iter()
            .map(|row| row["below_threshold"].as_array().unwrap().len())
            .sum();
        assert_eq!(
            flagged,
            warnings.len(),
            "per-entry below_threshold must match the warnings"
        );

        // Every flagged entry carries an id and a confidence, and the mock's
        // noul answer (needs_human) is flagged on each input.
        for row in rows {
            let below = row["below_threshold"].as_array().unwrap();
            for entry in below {
                assert!(entry["id"].is_string(), "each flagged entry has an id");
                assert!(
                    entry.get("confidence").is_some(),
                    "each flagged entry carries a confidence"
                );
            }
            assert!(
                below
                    .iter()
                    .any(|entry| entry["id"].as_str() == Some("needs_human")),
                "the noul answer is always below the threshold"
            );
        }
    }

    /// A batch mixing `initialize` and `ask`: the `initialize` settles the
    /// version from its body, but an `ask` beside it follows the
    /// `MCP-Protocol-Version` header, not the batch's `initialize`. With a
    /// 2025-03-26 header the `ask` stays on the text-only baseline.
    #[tokio::test]
    async fn mcp_batch_with_initialize_does_not_upgrade_the_ask() {
        let port = spawn_mock().await;

        let config = Config {
            default_profile: Some("mock".into()),
            profiles: BTreeMap::from([(
                "mock".to_string(),
                Profile {
                    base_url: format!("http://127.0.0.1:{port}/v1"),
                    model: DEFAULT_MODEL.to_string(),
                    min_confidence: None,
                    api_key: None,
                    timeout: Some(5),
                },
            )]),
        };
        let base = spawn_server(Some(config), vec!["triage".to_string()], None).await;

        // An `initialize` in 2025-03-26 beside an `ask`, sent with a matching
        // 2025-03-26 header: the `ask` must stay on the text-only baseline.
        let body = serde_json::json!([
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" }
            },
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "ask",
                    "arguments": { "preset": "triage", "state": TEST_STATE }
                }
            },
        ]);
        let (status, body) =
            mcp_post_json_with_version(&base, None, &body.to_string(), Some("2025-03-26")).await;
        assert_eq!(status, StatusCode::OK);
        let items = body.unwrap().as_array().cloned().unwrap();

        // The initialize answers with the version its body asked for.
        let initialize = items
            .iter()
            .find(|item| item["id"] == 1)
            .expect("initialize response");
        assert_eq!(initialize["result"]["protocolVersion"], "2025-03-26");

        // The ask follows the header (2025-03-26), not the batch's initialize:
        // no structuredContent. The old code pinned the whole batch to
        // 2025-06-18 and would have added one here.
        let ask = items
            .iter()
            .find(|item| item["id"] == 2)
            .expect("ask response");
        assert!(
            ask["result"].get("structuredContent").is_none(),
            "the ask must follow the header version, not the batch's initialize"
        );
    }
}
