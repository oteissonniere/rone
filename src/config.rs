//! Rone configuration: named server/model profiles.
//!
//! A config file is a TOML file mapping profile names to a `base_url`, a
//! `model` and an optional `min_confidence`. The CLI picks one profile (by
//! `--profile`, or the config's `default_profile`) and lets explicit
//! command-line flags override any of its fields.
//!
//! No HTTP, no CLI: just data structures and file discovery.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::color::ColorMode;
use crate::mask_url_credentials;

/// Built-in default base URL, used when neither a profile nor a flag sets it.
pub const DEFAULT_BASE_URL: &str = "http://localhost:1234/v1";
/// Built-in default model name.
pub const DEFAULT_MODEL: &str = "laya";

fn default_base_url() -> String {
    DEFAULT_BASE_URL.to_string()
}

fn default_model() -> String {
    DEFAULT_MODEL.to_string()
}

/// A server/model profile: where to send requests and with what model.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Profile {
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_model")]
    pub model: String,
    /// Optional default confidence threshold (0..=1) for this profile.
    #[serde(default)]
    pub min_confidence: Option<f64>,
    /// API key for the inference endpoint, sent as a Bearer token. May be a
    /// literal value or `env:VAR` to read it from the environment.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Request timeout in seconds.
    #[serde(default)]
    pub timeout: Option<u64>,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            base_url: default_base_url(),
            model: default_model(),
            min_confidence: None,
            api_key: None,
            timeout: None,
        }
    }
}

/// The rone config file: named profiles plus an optional default profile.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
pub struct Config {
    /// Name of the profile to use when `--profile` is not given.
    #[serde(default)]
    pub default_profile: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

impl Config {
    /// Parse a config from TOML content, validating confidence ranges and the
    /// existence of `default_profile`.
    pub fn parse(content: &str) -> Result<Config> {
        let config: Config = toml::from_str(content).context("failed to parse config TOML")?;
        for (name, profile) in &config.profiles {
            if let Some(min) = profile.min_confidence
                && !(0.0..=1.0).contains(&min)
            {
                bail!("profile '{name}': min_confidence {min} must be between 0 and 1");
            }
        }
        if let Some(default) = &config.default_profile
            && !config.profiles.contains_key(default)
        {
            bail!("default_profile '{default}' is not defined under [profiles.*]");
        }
        Ok(config)
    }

    /// Resolve the profile to use: `name` if given, else `default_profile`,
    /// else a built-in default profile.
    pub fn resolve_profile(&self, name: Option<&str>) -> Result<Profile> {
        let name = match name {
            Some(n) => n,
            None => match &self.default_profile {
                Some(d) => d.as_str(),
                None => return Ok(Profile::default()),
            },
        };
        let profile = self
            .profiles
            .get(name)
            .with_context(|| format!("unknown profile '{name}'"))?
            .clone();
        Ok(profile)
    }
}

/// Check that an `api_key` value is well-formed before it is stored or used:
/// a plain string is accepted, while a value of the form `env:VAR` must name a
/// real variable. A value after `env:` that is not a valid variable name is
/// rejected without being echoed, so a secret pasted right after `env:` (say
/// `env:sk-…`) is never surfaced in a stored config or an error message.
pub fn validate_api_key(raw: &str) -> Result<()> {
    if let Some(var) = raw.strip_prefix("env:") {
        // Only a real variable name may be quoted back: a secret pasted right
        // after `env:` is not a name, and echoing it would leak it. Anything
        // that is not a name gets a generic message.
        if !is_env_var_name(var) {
            bail!(
                "api_key uses 'env:' followed by an invalid variable name; \
                 expected 'env:VAR' where VAR is letters, digits or underscores"
            );
        }
    }
    Ok(())
}

/// Resolve an `api_key` value: a plain string is used as-is, while a value of
/// the form `env:VAR` is replaced by the contents of the environment variable
/// `VAR` (an error is returned if it is missing or empty).
pub fn resolve_api_key(raw: &str) -> Result<String> {
    validate_api_key(raw)?;
    match raw.strip_prefix("env:") {
        Some(var) => {
            let value = std::env::var(var)
                .with_context(|| format!("api_key references env var '{var}', which is not set"))?;
            if value.is_empty() {
                bail!("api_key references env var '{var}', which is empty");
            }
            Ok(value)
        }
        None => Ok(raw.to_string()),
    }
}

/// Whether a string is a usable environment variable name: non-empty, made of
/// ASCII letters, digits and underscores, and not starting with a digit. Used to
/// tell a real `env:VAR` reference from a secret pasted right after `env:`.
fn is_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The effective request target after merging explicit overrides, the
/// selected profile and the built-in defaults.
#[derive(Clone, Debug)]
pub struct Target {
    pub base_url: String,
    pub model: String,
    pub min_confidence: Option<f64>,
    pub api_key: Option<String>,
    pub timeout: Option<u64>,
}

/// Resolve the effective target: explicit overrides win over the selected
/// profile, which in turn falls back to the built-in defaults. When no config
/// file was found, a named profile is a clear error — not a silent fallback.
pub fn resolve_target(
    config: Option<&Config>,
    profile: Option<&str>,
    base_url: Option<&str>,
    model: Option<&str>,
    min_confidence: Option<f64>,
    api_key: Option<&str>,
    timeout: Option<u64>,
) -> Result<Target> {
    let profile = match (config, profile) {
        (Some(cfg), _) => cfg.resolve_profile(profile)?,
        (None, Some(name)) => bail!(
            "unknown profile '{name}': no rone.toml found (looked for \
             $RONE_CONFIG, ./rone.toml and ~/.config/rone/rone.toml)"
        ),
        (None, None) => Profile::default(),
    };
    // An explicit key follows the same rule as a profile's: literal, or
    // `env:VAR` read from the environment.
    let api_key = match api_key {
        Some(k) => Some(resolve_api_key(k)?),
        None => profile
            .api_key
            .as_deref()
            .map(resolve_api_key)
            .transpose()?,
    }
    // An empty key means "no key": never send an empty `Bearer` header.
    .filter(|key| !key.is_empty());
    Ok(Target {
        base_url: base_url.map(str::to_string).unwrap_or(profile.base_url),
        model: model.map(str::to_string).unwrap_or(profile.model),
        min_confidence: min_confidence.or(profile.min_confidence),
        api_key,
        timeout: timeout.or(profile.timeout),
    })
}

/// The profile named by the `RONE_PROFILE` environment variable, if set
/// and non-empty. Used as a fallback when `--profile` is not given.
pub fn profile_from_env() -> Option<String> {
    std::env::var("RONE_PROFILE").ok().filter(|s| !s.is_empty())
}

/// Parse a comma-separated profile list (as in `--profile a,b`): names are
/// trimmed and empty entries dropped. An empty or all-empty list yields no
/// profile.
pub fn parse_profiles(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Displayable form of an api_key: a valid `env:VAR` reference is shown
/// as-is, a literal value is hidden (shown as `set`), and a malformed
/// `env:` reference is shown as `invalid env reference` — never echoed — so
/// listing profiles never leaks a secret, including one pasted right after
/// `env:`.
fn api_key_display(api_key: &Option<String>) -> Option<&str> {
    match api_key {
        Some(k) => match k.strip_prefix("env:") {
            Some(var) if is_env_var_name(var) => Some(k.as_str()),
            Some(_) => Some("invalid env reference"),
            None => Some("set"),
        },
        None => None,
    }
}

/// Render the profiles of a config as a human-friendly listing. The
/// default profile is marked with `*`; optional fields are only shown when
/// set. Credentials in a `base_url` are masked, and api_keys are hidden by
/// [`api_key_display`], so listing never leaks a secret.
pub fn render_profiles(config: &Config, colors: ColorMode) -> String {
    let mut out = String::new();
    for (name, profile) in &config.profiles {
        let is_default = config.default_profile.as_deref() == Some(name.as_str());
        let name = if is_default {
            colors.green(name)
        } else {
            colors.bold(name)
        };
        let marker = if is_default { "*" } else { " " };
        out.push_str(&format!("{marker} {name}\n"));
        out.push_str(&format!(
            "    base_url        {}\n",
            mask_url_credentials(&profile.base_url)
        ));
        out.push_str(&format!("    model           {}\n", profile.model));
        if let Some(min) = profile.min_confidence {
            out.push_str(&format!("    min_confidence  {min}\n"));
        }
        if let Some(key) = api_key_display(&profile.api_key) {
            out.push_str(&format!("    api_key         {key}\n"));
        }
        if let Some(t) = profile.timeout {
            out.push_str(&format!("    timeout         {t}s\n"));
        }
    }
    out
}

/// The user config home: `$XDG_CONFIG_HOME` when set and non-empty,
/// otherwise `~/.config`.
pub fn config_home() -> Option<PathBuf> {
    config_home_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// The rule of [`config_home`], split out for testing.
fn config_home_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    if let Some(x) = xdg.filter(|x| !x.is_empty()) {
        return Some(PathBuf::from(x));
    }
    home.map(|h| PathBuf::from(h).join(".config"))
}

/// Candidate config file locations, in order of precedence.
pub fn config_candidates(explicit: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(p) = explicit {
        candidates.push(p.to_path_buf());
    }
    if let Ok(env) = std::env::var("RONE_CONFIG")
        && !env.is_empty()
    {
        candidates.push(PathBuf::from(env));
    }
    candidates.push(PathBuf::from("rone.toml"));
    if let Some(home_config) = config_home() {
        candidates.push(home_config.join("rone/rone.toml"));
    }
    candidates
}

/// The config file in effect: the explicit `--config` path when given,
/// then `$RONE_CONFIG`, otherwise the first existing default location
/// (`./rone.toml`, then the user config file); `None` when no config file
/// exists. A path the user named (`--config`, `$RONE_CONFIG`) is returned
/// even when the file is missing, so loading it fails loudly.
pub fn resolve_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    let env = std::env::var("RONE_CONFIG").ok();
    let mut defaults = vec![PathBuf::from("rone.toml")];
    if let Some(home_config) = config_home() {
        defaults.push(home_config.join("rone/rone.toml"));
    }
    config_path_from(explicit, env.as_deref(), &defaults).map(|(path, _)| path)
}

/// The rule of [`resolve_config_path`], split out for testing. Returns the
/// path and where it came from when the user named it (`None` for a default
/// location, which was checked to exist).
fn config_path_from(
    explicit: Option<&Path>,
    env: Option<&str>,
    defaults: &[PathBuf],
) -> Option<(PathBuf, Option<&'static str>)> {
    if let Some(path) = explicit {
        return Some((path.to_path_buf(), Some("--config")));
    }
    if let Some(path) = env.filter(|path| !path.is_empty()) {
        return Some((PathBuf::from(path), Some("$RONE_CONFIG")));
    }
    defaults
        .iter()
        .find(|path| path.is_file())
        .map(|path| (path.clone(), None))
}

/// Load the config file to use. A path the user named — `--config` or
/// `$RONE_CONFIG` — must exist: a typo there is an error, not a silent
/// fallback to another file. Otherwise the first existing default location is
/// used; `Ok(None)` when none is found (built-in defaults apply).
pub fn load_config(explicit: Option<&Path>) -> Result<Option<Config>> {
    let env = std::env::var("RONE_CONFIG").ok();
    let mut defaults = vec![PathBuf::from("rone.toml")];
    if let Some(home_config) = config_home() {
        defaults.push(home_config.join("rone/rone.toml"));
    }
    let Some((path, named_by)) = config_path_from(explicit, env.as_deref(), &defaults) else {
        return Ok(None);
    };
    let content = std::fs::read_to_string(&path).with_context(|| match named_by {
        Some(source) => format!(
            "failed to read config file {} (given by {source})",
            path.display()
        ),
        None => format!("failed to read config file {}", path.display()),
    })?;
    let config =
        Config::parse(&content).with_context(|| format!("in config file {}", path.display()))?;
    Ok(Some(config))
}

/// Reduce a profile selection to the single profile a command works with.
/// A comma-separated list (`a,b`) compares profiles, which only `rone ask`
/// does: elsewhere it is reported as such instead of an "unknown profile
/// 'a,b'" error.
pub fn single_profile(profile: Option<String>) -> Result<Option<String>> {
    let Some(raw) = profile else {
        return Ok(None);
    };
    let mut names = parse_profiles(&raw);
    if names.len() > 1 {
        bail!(
            "several profiles given ('{raw}'): comparing profiles is only supported by \
             `rone ask` and `rone eval`; pick one profile here"
        );
    }
    Ok(names.pop())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The environment is process-wide: tests that read or write it must be
    /// serialized, not run on parallel threads.
    static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn parse_reads_profiles_and_default() {
        let cfg = Config::parse(
            r#"
default_profile = "local"

[profiles.local]
base_url = "http://localhost:1234/v1"
model = "laya"
min_confidence = 0.8

[profiles.prod]
base_url = "https://api.example.com/v1"
model = "laya-2"
"#,
        )
        .unwrap();
        assert_eq!(cfg.default_profile.as_deref(), Some("local"));
        assert_eq!(cfg.profiles.len(), 2);
        let local = &cfg.profiles["local"];
        assert_eq!(local.base_url, "http://localhost:1234/v1");
        assert_eq!(local.model, "laya");
        assert_eq!(local.min_confidence, Some(0.8));
        let prod = &cfg.profiles["prod"];
        assert_eq!(prod.base_url, "https://api.example.com/v1");
        assert_eq!(prod.model, "laya-2");
        // A field left unset falls back to the built-in default (None here).
        assert_eq!(prod.min_confidence, None);
    }

    #[test]
    fn parse_applies_builtin_defaults_for_missing_fields() {
        let cfg = Config::parse("[profiles.a]").unwrap();
        let a = &cfg.profiles["a"];
        assert_eq!(a.base_url, DEFAULT_BASE_URL);
        assert_eq!(a.model, DEFAULT_MODEL);
        assert_eq!(a.min_confidence, None);
    }

    #[test]
    fn parse_rejects_out_of_range_confidence() {
        let err = Config::parse("[profiles.a]\nmin_confidence = 1.5").unwrap_err();
        assert!(err.to_string().contains("min_confidence"));
    }

    #[test]
    fn parse_rejects_negative_confidence() {
        let err = Config::parse("[profiles.a]\nmin_confidence = -0.1").unwrap_err();
        assert!(err.to_string().contains("min_confidence"));
    }

    #[test]
    fn parse_rejects_unknown_default_profile() {
        let err = Config::parse("default_profile = \"nope\"\n[profiles.a]").unwrap_err();
        assert!(err.to_string().contains("default_profile"));
    }

    #[test]
    fn parse_allows_empty_config() {
        let cfg = Config::parse("# nothing here").unwrap();
        assert!(cfg.profiles.is_empty());
        assert_eq!(cfg.default_profile, None);
    }

    #[test]
    fn resolve_profile_by_name() {
        let cfg = Config::parse("[profiles.a]\nmodel = \"m-a\"").unwrap();
        let p = cfg.resolve_profile(Some("a")).unwrap();
        assert_eq!(p.model, "m-a");
    }

    #[test]
    fn resolve_profile_falls_back_to_default_profile() {
        let cfg = Config::parse(
            "default_profile = \"a\"\n[profiles.a]\nmodel = \"m-a\"\n[profiles.b]\nmodel = \"m-b\"",
        )
        .unwrap();
        let p = cfg.resolve_profile(None).unwrap();
        assert_eq!(p.model, "m-a");
    }

    #[test]
    fn resolve_profile_none_gives_builtin_defaults() {
        let cfg = Config::parse("[profiles.a]\nmodel = \"m-a\"").unwrap();
        let p = cfg.resolve_profile(None).unwrap();
        assert_eq!(p.model, DEFAULT_MODEL);
        assert_eq!(p.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn resolve_profile_unknown_is_an_error() {
        let cfg = Config::parse("[profiles.a]").unwrap();
        assert!(cfg.resolve_profile(Some("zzz")).is_err());
    }

    #[test]
    fn candidates_put_explicit_first() {
        let explicit = Path::new("/tmp/some.rone.toml");
        let c = config_candidates(Some(explicit));
        assert_eq!(c[0], PathBuf::from("/tmp/some.rone.toml"));
    }

    #[test]
    fn candidates_without_explicit_start_with_cwd() {
        let c = config_candidates(None);
        assert_eq!(c[0], PathBuf::from("rone.toml"));
    }

    #[test]
    fn load_config_reads_explicit_file() {
        let path = std::env::temp_dir().join(format!("rone-cfg-{}.toml", std::process::id()));
        std::fs::write(&path, "[profiles.a]\nmodel = \"m-a\"").unwrap();
        let cfg = load_config(Some(&path))
            .unwrap()
            .expect("config should load");
        assert_eq!(cfg.profiles["a"].model, "m-a");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_config_explicit_missing_is_an_error() {
        let path =
            std::env::temp_dir().join(format!("rone-cfg-missing-{}.toml", std::process::id()));
        assert!(load_config(Some(&path)).is_err());
    }

    #[test]
    fn parse_reads_api_key_and_timeout() {
        let cfg = Config::parse(
            r#"[profiles.a]
api_key = "env:RONE_API_KEY"
timeout = 30
"#,
        )
        .unwrap();
        let a = &cfg.profiles["a"];
        // The raw value is kept as-is; env resolution happens at use time.
        assert_eq!(a.api_key.as_deref(), Some("env:RONE_API_KEY"));
        assert_eq!(a.timeout, Some(30));
    }

    #[test]
    fn parse_defaults_api_key_and_timeout_to_none() {
        let cfg = Config::parse("[profiles.a]").unwrap();
        let a = &cfg.profiles["a"];
        assert_eq!(a.api_key, None);
        assert_eq!(a.timeout, None);
    }

    #[test]
    fn resolve_api_key_returns_literal_as_is() {
        assert_eq!(resolve_api_key("sk-abc").unwrap(), "sk-abc");
    }

    #[test]
    fn resolve_api_key_reads_env_var() {
        unsafe { std::env::set_var("RONE_TEST_API_KEY", "from-env") };
        assert_eq!(
            resolve_api_key("env:RONE_TEST_API_KEY").unwrap(),
            "from-env"
        );
        unsafe { std::env::remove_var("RONE_TEST_API_KEY") };
    }

    #[test]
    fn resolve_api_key_env_missing_is_an_error() {
        let err = resolve_api_key("env:RONE_TEST_NOT_SET").unwrap_err();
        assert!(err.to_string().contains("RONE_TEST_NOT_SET"));
    }

    #[test]
    fn resolve_api_key_rejects_a_secret_pasted_after_env_without_echoing_it() {
        // `env:sk-…` is a key, not a variable name; the error must not quote it.
        let err = resolve_api_key("env:sk-abcdef123456").unwrap_err();
        let message = err.to_string();
        assert!(
            !message.contains("sk-abcdef123456"),
            "the pasted secret must not be echoed, got {message}"
        );
        assert!(
            message.contains("invalid variable name"),
            "the message points at the malformed reference, got {message}"
        );
    }

    #[test]
    fn is_env_var_name_accepts_names_and_rejects_secrets() {
        assert!(is_env_var_name("RONE_API_KEY"));
        assert!(is_env_var_name("_KEY2"));
        assert!(!is_env_var_name(""));
        assert!(!is_env_var_name("9KEY"));
        assert!(!is_env_var_name("sk-abcdef")); // a dash makes it a secret, not a name
        assert!(!is_env_var_name("sk abc")); // a space is never valid
    }

    #[test]
    fn validate_api_key_accepts_names_and_rejects_pasted_secrets() {
        validate_api_key("sk-literal").unwrap();
        validate_api_key("env:RONE_API_KEY").unwrap();
        validate_api_key("env:_KEY2").unwrap();
        let err = validate_api_key("env:sk-abcdef123456").unwrap_err();
        assert!(
            !err.to_string().contains("sk-abcdef123456"),
            "the pasted secret must not be echoed, got {err}"
        );
    }

    #[test]
    fn api_key_display_never_echoes_a_malformed_env_reference() {
        assert_eq!(api_key_display(&None), None);
        assert_eq!(
            api_key_display(&Some("sk-literal".to_string())),
            Some("set")
        );
        assert_eq!(
            api_key_display(&Some("env:RONE_API_KEY".to_string())),
            Some("env:RONE_API_KEY")
        );
        // A secret pasted right after `env:` is flagged, never echoed.
        assert_eq!(
            api_key_display(&Some("env:sk-abcdef123456".to_string())),
            Some("invalid env reference")
        );
    }

    #[test]
    fn resolve_api_key_env_empty_is_an_error() {
        unsafe { std::env::set_var("RONE_TEST_EMPTY_KEY", "") };
        let err = resolve_api_key("env:RONE_TEST_EMPTY_KEY").unwrap_err();
        assert!(err.to_string().contains("empty"));
        unsafe { std::env::remove_var("RONE_TEST_EMPTY_KEY") };
    }

    #[test]
    fn render_profiles_lists_fields_and_default_marker() {
        let cfg = Config::parse(
            r#"default_profile = "a"

[profiles.a]
model = "m-a"
min_confidence = 0.8
api_key = "env:RONE_API_KEY"
timeout = 30

[profiles.b]
base_url = "https://api.example.com/v1"
api_key = "sk-literal"
"#,
        )
        .unwrap();
        let out = render_profiles(&cfg, ColorMode::off());
        let expected = [
            "* a",
            "    base_url        http://localhost:1234/v1",
            "    model           m-a",
            "    min_confidence  0.8",
            "    api_key         env:RONE_API_KEY",
            "    timeout         30s",
            "  b",
            "    base_url        https://api.example.com/v1",
            "    model           laya",
            "    api_key         set",
        ]
        .join("\n")
            + "\n";
        assert_eq!(out, expected);
    }

    #[test]
    fn render_profiles_masks_base_url_credentials() {
        let cfg = Config::parse(
            r#"default_profile = "a"

[profiles.a]
base_url = "http://user:secret@a.example/v1"
model = "m-a"
"#,
        )
        .unwrap();
        let out = render_profiles(&cfg, ColorMode::off());
        assert!(out.contains("base_url        http://***@a.example/v1"));
        assert!(!out.contains("secret"));
        assert!(!out.contains("user:"));
    }

    #[test]
    fn resolve_target_uses_builtin_defaults_without_config() {
        let target = resolve_target(None, None, None, None, None, None, None).unwrap();
        assert_eq!(target.base_url, DEFAULT_BASE_URL);
        assert_eq!(target.model, DEFAULT_MODEL);
        assert_eq!(target.min_confidence, None);
        assert_eq!(target.api_key, None);
        assert_eq!(target.timeout, None);
    }

    #[test]
    fn resolve_target_unknown_profile_without_config_is_error() {
        let err = resolve_target(None, Some("zzz"), None, None, None, None, None).unwrap_err();
        assert!(err.to_string().contains("unknown profile 'zzz'"));
    }

    #[test]
    fn resolve_target_profile_fields_are_used() {
        let config = Config::parse(
            r#"
default_profile = "a"
[profiles.a]
base_url = "http://127.0.0.1:9/v1"
model = "mini-ai"
min_confidence = 0.5
api_key = "k1"
timeout = 12
"#,
        )
        .unwrap();
        let target = resolve_target(Some(&config), None, None, None, None, None, None).unwrap();
        assert_eq!(target.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(target.model, "mini-ai");
        assert_eq!(target.min_confidence, Some(0.5));
        assert_eq!(target.api_key, Some("k1".to_string()));
        assert_eq!(target.timeout, Some(12));
    }

    #[test]
    fn resolve_target_explicit_values_override_the_profile() {
        let config = Config::parse(
            r#"
[profiles.a]
base_url = "http://127.0.0.1:9/v1"
model = "mini-ai"
timeout = 12
"#,
        )
        .unwrap();
        let target = resolve_target(
            Some(&config),
            Some("a"),
            Some("http://x.example.com/v1"),
            None,
            Some(0.9),
            Some("k2"),
            Some(5),
        )
        .unwrap();
        assert_eq!(target.base_url, "http://x.example.com/v1");
        assert_eq!(target.model, "mini-ai");
        assert_eq!(target.min_confidence, Some(0.9));
        assert_eq!(target.api_key, Some("k2".to_string()));
        assert_eq!(target.timeout, Some(5));
    }

    #[test]
    fn resolve_target_resolves_env_api_key_from_profile() {
        let _env = ENV_MUTEX.lock().unwrap();
        unsafe { std::env::set_var("RONE_TEST_KEY", "secret") };
        let config = Config::parse(
            r#"
[profiles.a]
api_key = "env:RONE_TEST_KEY"
"#,
        )
        .unwrap();
        let target =
            resolve_target(Some(&config), Some("a"), None, None, None, None, None).unwrap();
        assert_eq!(target.api_key, Some("secret".to_string()));
        unsafe { std::env::remove_var("RONE_TEST_KEY") };
    }

    #[test]
    fn resolve_target_resolves_env_in_an_explicit_api_key() {
        let _env = ENV_MUTEX.lock().unwrap();
        unsafe { std::env::set_var("RONE_TEST_FLAG_KEY", "from-flag-env") };
        let target = resolve_target(
            None,
            None,
            None,
            None,
            None,
            Some("env:RONE_TEST_FLAG_KEY"),
            None,
        )
        .unwrap();
        assert_eq!(target.api_key, Some("from-flag-env".to_string()));
        unsafe { std::env::remove_var("RONE_TEST_FLAG_KEY") };
        // A missing variable is an error, not a literal "env:..." token.
        assert!(
            resolve_target(
                None,
                None,
                None,
                None,
                None,
                Some("env:RONE_TEST_FLAG_KEY"),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn resolve_config_path_prefers_the_explicit_path() {
        let explicit = Path::new("/tmp/explicit.rone.toml");
        assert_eq!(
            resolve_config_path(Some(explicit)),
            Some(explicit.to_path_buf())
        );
    }

    #[test]
    fn config_path_follows_the_documented_precedence() {
        let dir = std::env::temp_dir().join(format!("rone-cfg-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (missing, present) = (dir.join("missing.toml"), dir.join("present.toml"));
        std::fs::write(&present, "").unwrap();
        let defaults = [missing.clone(), present.clone()];
        let explicit = Path::new("/x/explicit.toml");

        // --config, then $RONE_CONFIG, then the first default that exists.
        assert_eq!(
            config_path_from(Some(explicit), Some("/x/env.toml"), &defaults),
            Some((explicit.to_path_buf(), Some("--config")))
        );
        // A named path is kept even when missing, so loading it fails loudly
        // instead of silently falling through to another file.
        assert_eq!(
            config_path_from(None, Some("/x/env.toml"), &defaults),
            Some((PathBuf::from("/x/env.toml"), Some("$RONE_CONFIG")))
        );
        assert_eq!(
            config_path_from(None, Some(""), &defaults),
            Some((present.clone(), None))
        );
        assert_eq!(config_path_from(None, None, &[missing]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_profile_refuses_a_comparison_list() {
        assert_eq!(single_profile(None).unwrap(), None);
        assert_eq!(
            single_profile(Some(" a ".into())).unwrap(),
            Some("a".to_string())
        );
        assert_eq!(single_profile(Some(",".into())).unwrap(), None);
        let err = single_profile(Some("a,b".into())).unwrap_err().to_string();
        assert!(
            err.contains("'a,b'") && err.contains("rone ask") && err.contains("rone eval"),
            "{err}"
        );
    }

    #[test]
    fn resolve_target_treats_an_empty_api_key_as_no_key() {
        let config = Config::parse("[profiles.a]\napi_key = \"\"").unwrap();
        let target =
            resolve_target(Some(&config), Some("a"), None, None, None, None, None).unwrap();
        assert_eq!(target.api_key, None);
        let target = resolve_target(None, None, None, None, None, Some(""), None).unwrap();
        assert_eq!(target.api_key, None);
    }

    #[test]
    fn profile_from_env_reads_rone_profile() {
        let _env = ENV_MUTEX.lock().unwrap();
        unsafe { std::env::set_var("RONE_PROFILE", "alpha") };
        assert_eq!(profile_from_env().as_deref(), Some("alpha"));
        unsafe { std::env::remove_var("RONE_PROFILE") };
    }

    #[test]
    fn profile_from_env_unset_or_empty_is_none() {
        let _env = ENV_MUTEX.lock().unwrap();
        unsafe { std::env::remove_var("RONE_PROFILE") };
        assert_eq!(profile_from_env(), None);
        unsafe { std::env::set_var("RONE_PROFILE", "") };
        assert_eq!(profile_from_env(), None);
        unsafe { std::env::remove_var("RONE_PROFILE") };
    }

    #[test]
    fn parse_profiles_splits_comma_separated_names() {
        assert_eq!(
            parse_profiles("a,b,c"),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn parse_profiles_trims_names_and_drops_empty_entries() {
        assert_eq!(
            parse_profiles(" a , b ,, c "),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn parse_profiles_single_name() {
        assert_eq!(parse_profiles("alpha"), vec!["alpha".to_string()]);
    }

    #[test]
    fn parse_profiles_empty_is_no_profile() {
        assert!(parse_profiles("").is_empty());
        assert!(parse_profiles(",,").is_empty());
    }

    #[test]
    fn render_profiles_off_mode_has_no_ansi() {
        let cfg = Config::parse("[profiles.a]").unwrap();
        assert!(!render_profiles(&cfg, ColorMode::off()).contains('\u{1b}'));
    }

    #[test]
    fn render_profiles_colored_mode_paints_ansi() {
        let cfg = Config::parse("default_profile = \"a\"\n[profiles.a]").unwrap();
        assert!(render_profiles(&cfg, ColorMode::on()).contains('\u{1b}'));
    }

    #[test]
    fn config_home_prefers_the_xdg_location() {
        assert_eq!(
            config_home_from(Some(OsString::from("/cfg")), Some(OsString::from("/home"))),
            Some(PathBuf::from("/cfg"))
        );
    }

    #[test]
    fn config_home_ignores_an_empty_xdg_location() {
        assert_eq!(
            config_home_from(Some(OsString::from("")), Some(OsString::from("/home"))),
            Some(PathBuf::from("/home/.config"))
        );
    }

    #[test]
    fn config_home_falls_back_to_the_home_dot_config() {
        assert_eq!(
            config_home_from(None, Some(OsString::from("/home"))),
            Some(PathBuf::from("/home/.config"))
        );
    }

    #[test]
    fn config_home_is_none_without_any_location() {
        assert_eq!(config_home_from(None, None), None);
    }
}
