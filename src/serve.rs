//! Embedded web server backing the `serve` subcommand (see specs/web-server.md).
//!
//! Serves one self-contained console page and a small JSON API:
//! - `GET /` — dashboard (vanilla HTML/JS, embedded in this file)
//! - `GET /api/state` — rone version, configured profiles, available presets
//! - `GET /api/profiles` — configured profiles (startup snapshot)
//! - `GET /api/presets` — preset names (startup snapshot)
//! - `GET /api/presets/{name}` — live preset with its raw TOML source
//!
//! Guards: binding a non-loopback address requires a token (`--token` or the
//! `RONE_SERVE_TOKEN` environment variable); every `/api/*` route then checks
//! the `Authorization: Bearer <token>` header. Preset editing and the test lab
//! come in later phases.

use std::net::SocketAddr;

use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, request::Parts},
    response::{Html, IntoResponse, Json},
    routing::get,
};
use serde_json::{Value, json};

use anyhow::{Context, Result, bail};

use rone::config::{Config, Profile, load_config};
use rone::{list_presets, load_preset_with_source};

/// Shared state of the embedded server.
#[derive(Clone)]
struct AppState {
    /// Payload served by `/api/state`.
    pub state: Value,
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
        state: build_state(config.as_ref(), &presets, auth_required),
        token,
    };

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .with_context(|| format!("invalid address '{host}:{port}'"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind {addr} — port déjà occupé ?"))?;

    let n_profiles = app.state["profiles"]
        .as_array()
        .map(|v| v.len())
        .unwrap_or(0);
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
        .route("/api/presets", get(api_presets))
        .route("/api/presets/{name}", get(api_preset));

    axum::serve(listener, router.with_state(app)).await?;
    Ok(())
}

/// `GET /`: the embedded console page.
async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

/// `GET /api/state`: version, profiles, presets (token-checked when required).
async fn api_state(State(app): State<AppState>, _auth: BearerAuth) -> Json<Value> {
    Json(app.state.clone())
}

/// `GET /api/profiles`: the profiles from the startup snapshot.
async fn api_profiles(State(app): State<AppState>, _auth: BearerAuth) -> Json<Value> {
    let s = &app.state;
    Json(json!({
        "profiles": s["profiles"].clone(),
        "default_profile": s["default_profile"].clone(),
    }))
}

/// `GET /api/presets`: the preset names from the startup snapshot.
async fn api_presets(State(app): State<AppState>, _auth: BearerAuth) -> Json<Value> {
    Json(json!({"presets": app.state["presets"].clone()}))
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
            (status, Json(json!({"error": message})))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{api_presets, api_profiles, auth_ok, build_state, preset_payload};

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
        let app = super::AppState {
            state: build_state(None, &presets, false),
            token: None,
        };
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
}
