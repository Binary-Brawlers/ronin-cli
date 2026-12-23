use crate::endpoints::EndpointRegistry;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use thiserror::Error;
use toml_edit::{value, DocumentMut};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    #[serde(alias = "manual")]
    Default,
    AcceptEdits,
    Plan,
    Auto,
    // Kept for compatibility with existing config files. Interactive sessions
    // only enter this mode through --dangerously-skip-permissions.
    Yolo,
}
impl Default for PermissionMode {
    fn default() -> Self {
        Self::Default
    }
}

impl PermissionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Manual",
            Self::AcceptEdits => "Accept edits",
            Self::Plan => "Plan",
            Self::Auto => "Auto",
            Self::Yolo => "Bypass permissions",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Default => "ask before edits and commands",
            Self::AcceptEdits => "apply workspace edits; ask before commands",
            Self::Plan => "read and explore without changing files",
            Self::Auto => "run tools automatically within safety rules",
            Self::Yolo => "skip permission checks",
        }
    }

    pub fn next_interactive(self) -> Self {
        match self {
            Self::Yolo => Self::Default,
            Self::Default => Self::AcceptEdits,
            Self::AcceptEdits => Self::Plan,
            Self::Plan => Self::Auto,
            Self::Auto => Self::Default,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        load_config, load_config_from, update_global_defaults, ConfigError, PermissionMode,
        RoninConfig, ThemeMode,
    };
    use std::fs;

    #[test]
    fn interactive_modes_cycle_in_display_order() {
        let mut mode = PermissionMode::Default;
        let labels = (0..4)
            .map(|_| {
                let label = mode.label();
                mode = mode.next_interactive();
                label
            })
            .collect::<Vec<_>>();
        assert_eq!(labels, ["Manual", "Accept edits", "Plan", "Auto"]);
        assert_eq!(mode, PermissionMode::Default);
        assert_eq!(
            PermissionMode::Yolo.next_interactive(),
            PermissionMode::Default
        );
    }

    #[test]
    fn manual_alias_preserves_default_config_compatibility() {
        for raw in ["\"manual\"", "\"default\""] {
            match serde_json::from_str::<PermissionMode>(raw) {
                Ok(mode) => assert_eq!(mode, PermissionMode::Default),
                Err(error) => panic!("{raw}: {error}"),
            }
        }
    }

    #[test]
    fn desktop_defaults_preserve_comments_and_unknown_keys() {
        let home = temp_dir();
        assert!(fs::create_dir_all(home.path().join(".ronin")).is_ok());
        assert!(fs::write(
            home.path().join(".ronin/config.toml"),
            "# keep me\nunknown_future_key = \"value\"\n",
        )
        .is_ok());
        if let Err(error) =
            update_global_defaults(home.path(), "openai/gpt-5", PermissionMode::Plan, 12.5)
        {
            panic!("update: {error}");
        }
        let raw = match fs::read_to_string(home.path().join(".ronin/config.toml")) {
            Ok(raw) => raw,
            Err(error) => panic!("read: {error}"),
        };
        assert!(raw.contains("# keep me"));
        assert!(raw.contains("unknown_future_key"));
        let loaded = match load_config(home.path(), home.path()) {
            Ok(config) => config,
            Err(error) => panic!("load: {error}"),
        };
        assert_eq!(loaded.default_model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(loaded.permission_mode, PermissionMode::Plan);
        assert_eq!(loaded.max_credits, Some(12.5));
    }

    #[test]
    fn file_layers_ignore_unknown_keys_and_project_overrides_global() {
        let home = temp_dir();
        let cwd = temp_dir();
        assert!(fs::create_dir_all(home.path().join(".ronin")).is_ok());
        assert!(fs::write(
            home.path().join(".ronin/config.toml"),
            "unknown_future_key = 1\ndefault_model = \"global\"\nmax_rounds = 7\nmax_credits = 3\n\n[future_table]\nnested = true\n",
        )
        .is_ok());
        assert!(fs::write(
            cwd.path().join("ronin.toml"),
            "default_model = \"project\"\nallowed_commands = [\"cargo test\"]\n",
        )
        .is_ok());
        let config = match load_config(cwd.path(), home.path()) {
            Ok(config) => config,
            Err(error) => panic!("load: {error}"),
        };
        assert_eq!(config.default_model.as_deref(), Some("project"));
        assert_eq!(config.max_rounds, 7);
        // Integer budgets are accepted as floats, as before.
        assert_eq!(config.max_credits, Some(3.0));
        assert_eq!(config.allowed_commands, ["cargo test"]);
        // Untouched keys keep their defaults.
        assert!(config.web_search);
        assert_eq!(config.api_url, RoninConfig::default().api_url);

        // A wrongly-typed known key is reported against its file.
        assert!(fs::write(cwd.path().join("ronin.toml"), "max_rounds = \"many\"\n").is_ok());
        match load_config(cwd.path(), home.path()) {
            Err(ConfigError::Toml(path, _)) => assert!(path.ends_with("ronin.toml")),
            other => panic!("expected a TOML error, got {other:?}"),
        }
    }

    #[test]
    fn environment_overrides_files_and_validates_values() {
        let config = match load_with_env(
            &[
                ("RONIN_PERMISSION_MODE", "manual"),
                ("RONIN_WEB_SEARCH", "off"),
                ("RONIN_DENIED_COMMANDS", " rm , ,git push "),
                ("RONIN_MODEL", ""),
            ],
            None,
        ) {
            Ok(config) => config,
            Err(error) => panic!("load: {error}"),
        };
        assert_eq!(config.permission_mode, PermissionMode::Default);
        assert!(!config.web_search);
        assert_eq!(config.denied_commands, ["rm", "git push"]);
        assert_eq!(config.default_model, None);
        assert!(load_with_env(&[("RONIN_PERMISSION_MODE", "bogus")], None).is_err());
        assert!(load_with_env(&[("RONIN_WEB_SEARCH", "maybe")], None).is_err());
    }

    fn temp_dir() -> tempfile::TempDir {
        match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        }
    }

    /// Loads config from an empty home/cwd with a fake environment, so tests
    /// never touch (or race on) the real process environment.
    fn load_with_env(
        vars: &[(&str, &str)],
        api_url_override: Option<&str>,
    ) -> Result<RoninConfig, ConfigError> {
        let dir = temp_dir();
        let vars = vars
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<Vec<_>>();
        load_config_from(dir.path(), dir.path(), api_url_override, move |key| {
            vars.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        })
    }

    #[test]
    fn api_url_override_beats_environment_and_files() {
        let config = match load_with_env(
            &[("RONIN_API_URL", "https://env.example")],
            Some("http://localhost:8787"),
        ) {
            Ok(config) => config,
            Err(error) => panic!("load: {error}"),
        };
        assert_eq!(config.api_url, "http://localhost:8787");
        let config = match load_with_env(&[("RONIN_API_URL", "https://env.example")], None) {
            Ok(config) => config,
            Err(error) => panic!("load: {error}"),
        };
        assert_eq!(config.api_url, "https://env.example");
        assert!(load_with_env(&[], Some("ftp://nope")).is_err());
    }

    #[test]
    fn max_credits_rejects_nan_and_infinity() {
        for value in ["NaN", "inf", "-inf", "infinity", "0", "-1", "abc"] {
            assert!(
                load_with_env(&[("RONIN_MAX_CREDITS", value)], None).is_err(),
                "{value} was accepted"
            );
        }
        match load_with_env(&[("RONIN_MAX_CREDITS", "2.5")], None) {
            Ok(config) => assert_eq!(config.max_credits, Some(2.5)),
            Err(error) => panic!("load: {error}"),
        }
        let home = temp_dir();
        let ronin = home.path().join(".ronin");
        assert!(fs::create_dir_all(&ronin).is_ok());
        assert!(fs::write(ronin.join("config.toml"), "max_credits = nan\n").is_ok());
        assert!(load_config(home.path(), home.path()).is_err());
    }

    #[test]
    fn max_rounds_env_must_be_a_whole_number() {
        match load_with_env(&[("RONIN_MAX_ROUNDS", "20")], None) {
            Ok(config) => assert_eq!(config.max_rounds, 20),
            Err(error) => panic!("load: {error}"),
        }
        for value in ["1.9", "-1", "1e2", "NaN", "4294967296", "0", "201"] {
            assert!(
                load_with_env(&[("RONIN_MAX_ROUNDS", value)], None).is_err(),
                "{value} was accepted"
            );
        }
    }

    #[test]
    fn theme_defaults_to_auto_and_parses_kebab_case() {
        match load_with_env(&[], None) {
            Ok(config) => assert_eq!(config.theme, ThemeMode::Auto),
            Err(error) => panic!("load: {error}"),
        }
        let cwd = temp_dir();
        assert!(fs::write(cwd.path().join("ronin.toml"), "theme = \"light\"\n").is_ok());
        match load_config(cwd.path(), cwd.path()) {
            Ok(config) => assert_eq!(config.theme, ThemeMode::Light),
            Err(error) => panic!("load: {error}"),
        }
        assert!(fs::write(cwd.path().join("ronin.toml"), "theme = \"neon\"\n").is_ok());
        assert!(load_config(cwd.path(), cwd.path()).is_err());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RoninConfig {
    /// User-only endpoint clients, excluded from serialized settings.
    #[serde(skip)]
    pub endpoints: Arc<EndpointRegistry>,
    /// Non-fatal issues encountered while loading configuration layers.
    #[serde(skip)]
    pub warnings: Vec<String>,
    pub api_url: String,
    pub default_model: Option<String>,
    pub internal_model: Option<String>,
    pub permission_mode: PermissionMode,
    pub allowed_tools: Vec<String>,
    pub denied_tools: Vec<String>,
    pub allowed_commands: Vec<String>,
    pub denied_commands: Vec<String>,
    pub web_search: bool,
    pub max_credits: Option<f64>,
    pub max_rounds: u32,
    pub theme: ThemeMode,
}

/// Terminal color theme preference. `Auto` follows the terminal background.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeMode {
    #[default]
    Auto,
    Dark,
    Light,
}

impl Default for RoninConfig {
    fn default() -> Self {
        Self {
            endpoints: Arc::default(),
            warnings: vec![],
            api_url: "https://chat-api.ronin.africa".into(),
            default_model: None,
            internal_model: None,
            permission_mode: PermissionMode::Default,
            allowed_tools: vec![],
            denied_tools: vec![],
            allowed_commands: vec![],
            denied_commands: vec![],
            web_search: true,
            max_credits: None,
            max_rounds: 50,
            theme: ThemeMode::Auto,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Invalid TOML in {0}: {1}")]
    Toml(PathBuf, String),
    #[error("Invalid Ronin config: {0}")]
    Invalid(String),
}

pub fn load_config(cwd: &Path, home: &Path) -> Result<RoninConfig, ConfigError> {
    load_config_with_overrides(cwd, home, None)
}

/// Whether automatic approval was explicitly enabled outside the project.
pub(crate) fn user_enabled_auto(home: &Path) -> bool {
    env::var("RONIN_PERMISSION_MODE").is_ok_and(|v| v == "auto")
        || matches!(read_layer(&home.join(".ronin/config.toml")), Ok(Some(layer)) if layer.permission_mode == Some(PermissionMode::Auto))
}

/// Loads config layered as: defaults, `~/.ronin/config.toml`, `./ronin.toml`,
/// `RONIN_*` environment variables, then `api_url_override` (e.g. `--api-url`),
/// which wins over everything without mutating the process environment.
pub fn load_config_with_overrides(
    cwd: &Path,
    home: &Path,
    api_url_override: Option<&str>,
) -> Result<RoninConfig, ConfigError> {
    load_config_from(cwd, home, api_url_override, |key| env::var(key).ok())
}

/// One config file layer holding only the keys that file sets. Unknown keys
/// are ignored so older Ronin versions keep reading newer config files.
#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    endpoints: Option<toml::Value>,
    api_url: Option<String>,
    default_model: Option<String>,
    internal_model: Option<String>,
    permission_mode: Option<PermissionMode>,
    allowed_tools: Option<Vec<String>>,
    denied_tools: Option<Vec<String>>,
    allowed_commands: Option<Vec<String>>,
    denied_commands: Option<Vec<String>>,
    web_search: Option<bool>,
    max_credits: Option<f64>,
    max_rounds: Option<u32>,
    theme: Option<ThemeMode>,
}

impl PartialConfig {
    /// Overwrites every field of `config` that this layer sets.
    fn apply_to(self, config: &mut RoninConfig) {
        if let Some(api_url) = self.api_url {
            config.api_url = api_url;
        }
        if self.default_model.is_some() {
            config.default_model = self.default_model;
        }
        if self.internal_model.is_some() {
            config.internal_model = self.internal_model;
        }
        if let Some(mode) = self.permission_mode {
            config.permission_mode = mode;
        }
        if let Some(tools) = self.allowed_tools {
            config.allowed_tools = tools;
        }
        if let Some(tools) = self.denied_tools {
            config.denied_tools = tools;
        }
        if let Some(commands) = self.allowed_commands {
            config.allowed_commands = commands;
        }
        if let Some(commands) = self.denied_commands {
            config.denied_commands = commands;
        }
        if let Some(enabled) = self.web_search {
            config.web_search = enabled;
        }
        if self.max_credits.is_some() {
            config.max_credits = self.max_credits;
        }
        if let Some(rounds) = self.max_rounds {
            config.max_rounds = rounds;
        }
        if let Some(theme) = self.theme {
            config.theme = theme;
        }
    }
}

pub(crate) fn load_config_from(
    cwd: &Path,
    home: &Path,
    api_url_override: Option<&str>,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<RoninConfig, ConfigError> {
    let mut config = RoninConfig::default();
    let mut definitions = None;
    let user_path = home.join(".ronin/config.toml");
    for path in [user_path.clone(), cwd.join("ronin.toml")] {
        match read_layer(&path) {
            Ok(Some(mut layer)) => {
                if let Some(value) = layer.endpoints.take() {
                    if path == user_path {
                        definitions = Some(value);
                    } else {
                        config.warnings.push(format!("Ignoring [endpoints] in {}. Only user configuration can define endpoints.", path.display()));
                    }
                }
                layer.apply_to(&mut config);
            }
            Ok(None) => {}
            Err(error) => return Err(error),
        }
    }
    // Empty environment variables are treated as unset.
    let read_env = |key: &str| read_env(key).filter(|value| !value.is_empty());
    match EndpointRegistry::load(home, definitions, read_env) {
        Ok((registry, default_model)) => {
            config.endpoints = Arc::new(registry);
            if default_model.is_some() {
                config.default_model = default_model;
            }
        }
        Err(error) => {
            return Err(ConfigError::Invalid(format!(
                "{} or endpoint environment: {error}",
                user_path.display()
            )))
        }
    }
    if let Some(url) = read_env("RONIN_API_URL") {
        config.api_url = url;
    }
    if let Some(model) = read_env("RONIN_MODEL") {
        config.default_model = Some(model);
    }
    if let Some(model) = read_env("RONIN_INTERNAL_MODEL") {
        config.internal_model = Some(model);
    }
    if let Some(mode) = read_env("RONIN_PERMISSION_MODE") {
        // Deserializing through TOML accepts the same spellings (and gives the
        // same errors) as a mode written in a config file.
        match toml::Value::String(mode).try_into::<PermissionMode>() {
            Ok(mode) => config.permission_mode = mode,
            Err(error) => return Err(ConfigError::Invalid(error.to_string())),
        }
    }
    if let Some(value) = read_env("RONIN_WEB_SEARCH") {
        config.web_search = match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => {
                return Err(ConfigError::Invalid(
                    "web_search: expected true or false".into(),
                ))
            }
        };
    }
    if let Some(value) = read_env("RONIN_ALLOWED_TOOLS") {
        config.allowed_tools = split_list(&value);
    }
    if let Some(value) = read_env("RONIN_DENIED_TOOLS") {
        config.denied_tools = split_list(&value);
    }
    if let Some(value) = read_env("RONIN_ALLOWED_COMMANDS") {
        config.allowed_commands = split_list(&value);
    }
    if let Some(value) = read_env("RONIN_DENIED_COMMANDS") {
        config.denied_commands = split_list(&value);
    }
    if let Some(value) = read_env("RONIN_MAX_CREDITS") {
        match value.trim().parse::<f64>() {
            Ok(credits) => config.max_credits = Some(credits),
            Err(_) => {
                return Err(ConfigError::Invalid(
                    "max_credits: expected a number".into(),
                ))
            }
        }
    }
    if let Some(value) = read_env("RONIN_MAX_ROUNDS") {
        match value.trim().parse::<u32>() {
            Ok(rounds) => config.max_rounds = rounds,
            Err(_) => {
                return Err(ConfigError::Invalid(
                    "max_rounds: expected a whole number".into(),
                ))
            }
        }
    }
    if let Some(url) = api_url_override {
        if !url.is_empty() {
            config.api_url = url.into();
        }
    }
    if !(config.api_url.starts_with("http://") || config.api_url.starts_with("https://")) {
        return Err(ConfigError::Invalid(
            "api_url: expected an HTTP(S) URL".into(),
        ));
    }
    if config.max_rounds == 0 || config.max_rounds > 200 {
        return Err(ConfigError::Invalid(
            "max_rounds: must be from 1 to 200".into(),
        ));
    }
    // Rejects NaN and infinity as well as zero and negative budgets.
    if config
        .max_credits
        .is_some_and(|v| !v.is_finite() || v <= 0.0)
    {
        return Err(ConfigError::Invalid(
            "max_credits: must be a finite positive number".into(),
        ));
    }
    Ok(config)
}

/// Splits a comma-separated environment list, dropping blank entries.
fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(String::from)
        .collect()
}

/// Reads one config file layer; a missing file is not an error.
fn read_layer(path: &Path) -> Result<Option<PartialConfig>, ConfigError> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ConfigError::Toml(path.into(), error.to_string())),
    };
    match parse_layer(path, &raw) {
        Ok(layer) => Ok(Some(layer)),
        Err(error) => Err(error),
    }
}

fn parse_layer(path: &Path, raw: &str) -> Result<PartialConfig, ConfigError> {
    // Never include a parser diagnostic containing the raw line of a secret.
    let document = match toml::from_str::<toml::Value>(raw) {
        Ok(value) => value,
        Err(error) => return Err(ConfigError::Toml(path.into(), error.message().into())),
    };
    if crate::endpoints::contains_secret(&document) {
        return Err(ConfigError::Toml(path.into(), "Literal API keys and credential headers are forbidden. Use api_key_env or ronin endpoints login.".into()));
    }
    match document.try_into::<PartialConfig>() {
        Ok(layer) => Ok(layer),
        Err(error) => Err(ConfigError::Toml(path.into(), error.message().into())),
    }
}

pub fn update_global_defaults(
    home: &Path,
    model: &str,
    permission_mode: PermissionMode,
    max_credits: f64,
) -> Result<(), ConfigError> {
    if model.trim().is_empty()
        || model.len() > 128
        || !max_credits.is_finite()
        || max_credits <= 0.0
    {
        return Err(ConfigError::Invalid("desktop defaults are invalid".into()));
    }
    let dir = home.join(".ronin");
    let path = dir.join("config.toml");
    let file_error =
        |error: &dyn std::fmt::Display| ConfigError::Toml(path.clone(), error.to_string());
    let raw = match fs::read_to_string(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(file_error(&error)),
    };
    if let Err(error) = parse_layer(&path, &raw) {
        return Err(error);
    }
    // DocumentMut keeps the user's comments, formatting, and unknown keys.
    let mut document = match raw.parse::<DocumentMut>() {
        Ok(document) => document,
        Err(error) => return Err(file_error(&error)),
    };
    document["default_model"] = value(model);
    document["permission_mode"] = value(match permission_mode {
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdits => "accept-edits",
        PermissionMode::Plan => "plan",
        PermissionMode::Auto => "auto",
        PermissionMode::Yolo => "default",
    });
    document["max_credits"] = value(max_credits);
    if let Err(error) = fs::create_dir_all(&dir) {
        return Err(file_error(&error));
    }
    let mut temp = match tempfile::NamedTempFile::new_in(&dir) {
        Ok(temp) => temp,
        Err(error) => return Err(file_error(&error)),
    };
    if let Err(error) = temp.write_all(document.to_string().as_bytes()) {
        return Err(file_error(&error));
    }
    if let Err(error) = temp.persist(&path) {
        return Err(file_error(&error.error));
    }
    Ok(())
}
