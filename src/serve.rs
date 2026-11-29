//! Embedded web server backing the `serve` subcommand (see specs/web-server.md).
//!
//! Serves one self-contained console page and a small JSON API:
//! - `GET /` — dashboard (vanilla HTML/JS, embedded in this file)
//! - `GET /api/state` — rone version, configured profiles, available presets
//! - `GET /api/profiles` — configured profiles (live snapshot)
//! - `GET /api/presets` — preset names (live snapshot)
//! - `GET /api/presets/{name}` — live preset with its raw TOML source
//! - `POST /api/presets` — create or replace a preset, user directory only
//! - `DELETE /api/presets/{name}` — remove a user preset (bundled ones are read-only)
//! - `POST /api/profiles` — upsert a profile in the user config file
//! - `DELETE /api/profiles/{name}` — remove a profile from the user config file
//!
//! Guards: binding a non-loopback address requires a token (`--token` or the
//! `RONE_SERVE_TOKEN` environment variable); every `/api/*` route then checks
//! the `Authorization: Bearer <token>` header. Writes always target the user
//! config location, never the versioned repository files; presets bundled
//! with rone are read-only (a local copy shadows them instead).

use std::net::SocketAddr;
use std::path::{Path as StdPath, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, request::Parts},
    response::{Html, IntoResponse, Json},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use anyhow::{Context, Result, bail};

use rone::config::{Config, Profile, config_home, load_config};
use rone::{list_presets, load_preset_with_source, parse_preset, preset_dirs, validate};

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

/// Extractor enforcing the bearer token on API routes when one is set.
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
        let provided = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        Box::pin(async move {
            if auth_ok(expected_token.as_deref(), provided.as_deref()) {
                Ok(BearerAuth)
            } else {
                Err(AuthRejected)
            }
        })
    }
}

/// Whether a provided `Authorization` header satisfies the required bearer
/// token, or whether no token is configured at all (loopback: open access).
fn auth_ok(expected: Option<&str>, provided: Option<&str>) -> bool {
    match expected {
        None => true,
        Some(exp) => provided == Some(&format!("Bearer {exp}")),
    }
}

/// The console page served at `/`.
const INDEX_HTML: &str = r#"<!doctype html>
<html lang="fr">
<head>
<meta charset="utf-8">
<title>Rone — console embarquée</title>
<style>
  body { font-family: ui-monospace, SFMono-Regular, monospace; max-width: 760px; margin: 1.5rem auto; color: #222; padding: 0 1rem; }
  h1 { font-size: 1.25rem; }
  h2 { font-size: 1rem; margin-top: 1.25rem; }
  table { border-collapse: collapse; width: 100%; }
  th, td { text-align: left; padding: .3rem .6rem; border-bottom: 1px solid #ddd; }
  .chip { display: inline-block; border: 1px solid #bbb; border-radius: .4rem; padding: .15rem .55rem; margin: 0 .3rem .3rem 0; }
  .muted { color: #777; font-size: .85rem; }
  input { font: inherit; padding: .25rem .4rem; }
</style>
</head>
<body>
<h1>Rone — console embarquée</h1>
<p id="err" class="muted"></p>
<div id="login" hidden>
  <label>Token <input id="token" type="password"></label>
  <button onclick="refresh()">Envoyer</button>
</div>
<div id="content"></div>
<script>
let TOKEN = localStorage.token || "";
async function refresh() {
  const headers = TOKEN ? { Authorization: "Bearer " + TOKEN } : {};
  const resp = await fetch("/api/state", { headers });
  if (!resp.ok) {
    document.getElementById("err").textContent = "HTTP " + resp.status;
    document.getElementById("login").hidden = false;
    return;
  }
  render(await resp.json());
}
function esc(s) { return String(s).replace(/[<>&]/g, c => ({ "<": "&lt;", ">": "&gt;", "&": "&amp;" }[c])); }
function dash(v) { return v == null ? "—" : esc(v); }
function render(s) {
  let html = '<p class="muted">rone v' + esc(s.version) + "</p>";
  html += "<h2>Profils</h2><table><tr><th>n.</th><th>base_url</th><th>model</th><th>min_confidence</th><th>timeout (s)</th></tr>";
  for (const p of s.profiles) {
    const mark = p.default ? " *" : "";
    html += "<tr><td>" + esc(p.name + mark) + "</td><td>" + esc(p.base_url)
      + "</td><td>" + esc(p.model) + "</td><td>" + dash(p.min_confidence)
      + "</td><td>" + dash(p.timeout) + "</td></tr>";
  }
  html += "</table>";
  if (s.default_profile) html += '<p class="muted">* = profil par défaut (' + esc(s.default_profile) + ")</p>";
  html += "<h2>Presets</h2>" + s.presets.map(x => '<span class="chip">' + esc(x) + "</span>").join("");
  document.getElementById("content").innerHTML = html;
  document.getElementById("login").hidden = true;
  document.getElementById("err").textContent = "";
}
document.getElementById("token").onchange = e => {
  TOKEN = e.target.value;
  localStorage.token = TOKEN;
  refresh();
};
refresh();
</script>
</body>
</html>"#;

/// Whether `host` points at the local machine.
fn is_loopback(host: &str) -> bool {
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

/// The JSON document for one profile. API keys are deliberately excluded:
/// the console must never surface them.
fn profile_json(name: &str, profile: &Profile, default_profile: Option<&str>) -> Value {
    json!({
        "name": name,
        "base_url": profile.base_url,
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
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "profiles": profiles,
        "default_profile": config.and_then(|c| c.default_profile.clone()),
        "presets": presets,
        "auth_required": auth_required,
    })
}

/// The `/api/state` payload rebuilt from the live snapshot, so writes made by
/// the console show up on the next read.
fn state_payload(snap: &Snapshot, auth_required: bool) -> Value {
    build_state(snap.config.as_ref(), &snap.presets, auth_required)
}

/// JSON error body shared by the write routes.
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

/// Validate a preset name: non-empty and a single file name, so it can never
/// escape the user preset directory.
fn valid_preset_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('.') || name.contains('/') || name.contains('\\') {
        bail!("invalid preset name '{name}'");
    }
    Ok(())
}

/// Validate a new preset source with the exact same rules as file presets:
/// TOML parsing plus [`validate`].
fn build_new_preset(name: &str, source: &str) -> Result<()> {
    valid_preset_name(name)?;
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

/// Write a validated preset source as `<dir>/<name>.toml`.
fn write_preset_file(dir: &StdPath, name: &str, source: &str) -> Result<()> {
    let path = dir.join(format!("{name}.toml"));
    std::fs::write(&path, source).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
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
/// Omitted fields fall back to the built-in profile defaults; `default: true`
/// also makes this profile the default one.
#[derive(Deserialize)]
struct ProfileBody {
    name: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    min_confidence: Option<f64>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    default: bool,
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

/// Insert or replace one profile in a config; `default: true` also makes it
/// the default profile.
fn upsert_profile(config: &mut Config, body: &ProfileBody) -> Profile {
    use rone::config::{DEFAULT_BASE_URL, DEFAULT_MODEL};
    let profile = Profile {
        base_url: body
            .base_url
            .clone()
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
        model: body
            .model
            .clone()
            .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
        min_confidence: body.min_confidence,
        api_key: body.api_key.clone(),
        timeout: body.timeout,
    };
    config.profiles.insert(body.name.clone(), profile.clone());
    if body.default {
        config.default_profile = Some(body.name.clone());
    }
    profile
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

/// Serialize a config to TOML, re-parse it through the standard validation
/// (`Config::parse`), and write it to `path`, creating parent directories
/// when needed.
fn save_config_file(path: &StdPath, config: &Config) -> Result<()> {
    let content = toml::to_string(config).context("failed to serialize config")?;
    Config::parse(&content).with_context(|| "the edited config failed validation")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// Start the embedded web server for `rone serve`.
///
/// Defaults: host `127.0.0.1`, port 8123. Binding a non-loopback address
/// requires a token; every `/api/*` route then demands it as a Bearer header.
pub async fn serve(host: Option<String>, port: Option<u16>, token: Option<String>) -> Result<()> {
    let host = host.unwrap_or_else(|| "127.0.0.1".to_string());
    let port = port.unwrap_or(8123);
    let auth_required = !is_loopback(&host);

    if auth_required && token.as_deref().unwrap_or("").is_empty() {
        bail!(
            "refusing to bind non-loopback host '{host}' without a token: pass --token or set RONE_SERVE_TOKEN"
        );
    }

    let config = load_config(None)?;
    let presets = list_presets()?;
    let app = AppState {
        snap: Arc::new(Mutex::new(Snapshot {
            config,
            presets: presets.clone(),
        })),
        auth_required,
        token,
    };

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .with_context(|| format!("invalid address '{host}:{port}'"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind {addr} — port déjà occupé ?"))?;

    let n_profiles = {
        let snap = app.snap.lock().expect("snapshot lock poisoned");
        snap.config.as_ref().map_or(0, |c| c.profiles.len())
    };
    let suffix = if auth_required {
        " — token requis sur /api/*"
    } else {
        ""
    };
    eprintln!(
        "serving on http://{host}:{port} ({n_profiles} profil(s), {} preset(s)){}",
        presets.len(),
        suffix,
    );

    let router = Router::new()
        .route("/", get(index))
        .route("/api/state", get(api_state))
        .route("/api/profiles", get(api_profiles))
        .route("/api/presets", get(api_presets).post(api_create_preset))
        .route(
            "/api/presets/{name}",
            get(api_preset).delete(api_delete_preset),
        )
        .route("/api/profiles", post(api_upsert_profile))
        .route("/api/profiles/{name}", delete(api_delete_profile));

    axum::serve(listener, router.with_state(app)).await?;
    Ok(())
}

/// `GET /`: the embedded console page.
async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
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
    Json(json!({"presets": snap.presets.clone()}))
}

/// The `/api/presets/{name}` payload: parsed preset plus raw TOML source,
/// loaded live so the console edits a file that really exists on disk.
fn preset_payload(name: &str) -> Result<Value> {
    let known = list_presets()?;
    if !known.iter().any(|n| n == name) {
        bail!("preset '{name}' not found");
    }
    let (preset, source) = load_preset_with_source(name)?;
    Ok(json!({
        "name": name,
        "preset": preset,
        "source": source,
    }))
}

/// `GET /api/presets/{name}`: 404 for an unknown name, 400 otherwise
/// (token-checked when required).
async fn api_preset(Path(name): Path<String>, _auth: BearerAuth) -> (StatusCode, Json<Value>) {
    match preset_payload(&name) {
        Ok(payload) => (StatusCode::OK, Json(payload)),
        Err(err) => {
            let message = err.to_string();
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
/// directory only. Returns 400 for an invalid name or source, 500 for I/O
/// errors. (token-checked when required)
async fn api_create_preset(
    State(app): State<AppState>,
    _auth: BearerAuth,
    Json(body): Json<PresetBody>,
) -> (StatusCode, Json<Value>) {
    if let Err(err) = build_new_preset(&body.name, &body.source) {
        return error_response(StatusCode::BAD_REQUEST, &err.to_string());
    }
    match user_preset_dir().and_then(|dir| write_preset_file(&dir, &body.name, &body.source)) {
        Ok(()) => {
            refresh_presets(&app);
            (
                StatusCode::OK,
                Json(json!({ "name": body.name, "written": true })),
            )
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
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
    if let Err(err) = valid_preset_name(&name) {
        return error_response(StatusCode::BAD_REQUEST, &err.to_string());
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
            Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        },
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

/// `POST /api/profiles`: create or replace a profile in the user config file
/// (`<config_home>/rone/rone.toml`), whatever config was loaded at startup —
/// the console manages the user's own configuration, never versioned files.
/// Returns 400 for an invalid name or values that fail config validation,
/// 500 for I/O errors. (token-checked when required)
async fn api_upsert_profile(
    State(app): State<AppState>,
    _auth: BearerAuth,
    Json(body): Json<ProfileBody>,
) -> (StatusCode, Json<Value>) {
    if let Err(err) = valid_profile_name(&body.name) {
        return error_response(StatusCode::BAD_REQUEST, &err.to_string());
    }
    let mut config = app
        .snap
        .lock()
        .expect("snapshot lock poisoned")
        .config
        .clone()
        .unwrap_or_default();
    upsert_profile(&mut config, &body);
    let path = match user_config_path() {
        Ok(p) => p,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    match save_config_file(&path, &config) {
        Ok(()) => {
            app.snap.lock().expect("snapshot lock poisoned").config = Some(config);
            (
                StatusCode::OK,
                Json(json!({ "name": body.name, "saved": true })),
            )
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

/// `DELETE /api/profiles/{name}`: remove a profile from the user config file;
/// when it was the default, `default_profile` is cleared. Returns 404 when
/// the profile is not part of the current snapshot. (token-checked when required)
async fn api_delete_profile(
    State(app): State<AppState>,
    Path(name): Path<String>,
    _auth: BearerAuth,
) -> (StatusCode, Json<Value>) {
    let config = match app
        .snap
        .lock()
        .expect("snapshot lock poisoned")
        .config
        .clone()
    {
        Some(c) if c.profiles.contains_key(&name) => c,
        _ => {
            return error_response(
                StatusCode::NOT_FOUND,
                &format!("profile '{name}' not found"),
            );
        }
    };
    let mut config = config;
    remove_profile(&mut config, &name);
    let path = match user_config_path() {
        Ok(p) => p,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    match save_config_file(&path, &config) {
        Ok(()) => {
            app.snap.lock().expect("snapshot lock poisoned").config = Some(config);
            (
                StatusCode::OK,
                Json(json!({ "name": name, "deleted": true })),
            )
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use rone::config::{Config, DEFAULT_BASE_URL, DEFAULT_MODEL, Profile};

    use super::{
        AppState, DeleteOutcome, ProfileBody, Snapshot, api_presets, api_profiles, auth_ok,
        build_new_preset, delete_user_preset, preset_payload, remove_profile, save_config_file,
        upsert_profile,
    };

    /// An in-memory server state for unit tests (no token, loopback mode).
    fn app_state(config: Option<Config>, presets: Vec<String>) -> AppState {
        AppState {
            snap: Arc::new(Mutex::new(Snapshot { config, presets })),
            auth_required: false,
            token: None,
        }
    }

    /// A profile upsert body with only the given fields set.
    fn body(name: &str, default: bool) -> ProfileBody {
        ProfileBody {
            name: name.to_string(),
            base_url: None,
            model: None,
            min_confidence: Some(0.8),
            api_key: Some("env:FOO".to_string()),
            timeout: Some(30),
            default,
        }
    }

    #[test]
    fn no_token_configured_gives_open_access() {
        assert!(auth_ok(None, None));
        assert!(auth_ok(None, Some("Bearer anything")));
    }

    #[test]
    fn missing_or_wrong_token_is_rejected() {
        assert!(!auth_ok(Some("secret"), None));
        assert!(!auth_ok(Some("secret"), Some("Bearer wrong")));
        assert!(!auth_ok(Some("secret"), Some("secret")));
    }

    #[test]
    fn correct_token_is_accepted() {
        assert!(auth_ok(Some("secret"), Some("Bearer secret")));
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
}
