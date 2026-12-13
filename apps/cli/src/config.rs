use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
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
        assert_eq!(
            serde_json::from_str::<PermissionMode>("\"manual\"").unwrap(),
            PermissionMode::Default
        );
        assert_eq!(
            serde_json::from_str::<PermissionMode>("\"default\"").unwrap(),
            PermissionMode::Default
        );
    }

    #[test]
    fn desktop_defaults_preserve_comments_and_unknown_keys() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".ronin")).unwrap();
        fs::write(
            home.path().join(".ronin/config.toml"),
            "# keep me\nunknown_future_key = \"value\"\n",
        )
        .unwrap();
        update_global_defaults(home.path(), "openai/gpt-5", PermissionMode::Plan, 12.5).unwrap();
        let raw = fs::read_to_string(home.path().join(".ronin/config.toml")).unwrap();
        assert!(raw.contains("# keep me"));
        assert!(raw.contains("unknown_future_key"));
        let loaded = load_config(home.path(), home.path()).unwrap();
        assert_eq!(loaded.default_model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(loaded.permission_mode, PermissionMode::Plan);
        assert_eq!(loaded.max_credits, Some(12.5));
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

fn load_config_from(
    cwd: &Path,
    home: &Path,
    api_url_override: Option<&str>,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<RoninConfig, ConfigError> {
    let mut value = match toml::Value::try_from(RoninConfig::default()) {
        Ok(value) => value,
        Err(error) => return Err(ConfigError::Invalid(error.to_string())),
    };
    if let Err(error) = merge_file(&mut value, &home.join(".ronin/config.toml")) {
        return Err(error);
    }
    if let Err(error) = merge_file(&mut value, &cwd.join("ronin.toml")) {
        return Err(error);
    }
    let Some(table) = value.as_table_mut() else {
        return Err(ConfigError::Invalid("config root must be a table".into()));
    };
    for (env_key, key) in [
        ("RONIN_API_URL", "api_url"),
        ("RONIN_MODEL", "default_model"),
        ("RONIN_INTERNAL_MODEL", "internal_model"),
        ("RONIN_PERMISSION_MODE", "permission_mode"),
    ] {
        if let Some(v) = read_env(env_key) {
            if !v.is_empty() {
                table.insert(key.into(), toml::Value::String(v));
            }
        }
    }
    if let Some(value) = read_env("RONIN_WEB_SEARCH") {
        if !value.is_empty() {
            let enabled = match value.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    return Err(ConfigError::Invalid(
                        "web_search: expected true or false".into(),
                    ))
                }
            };
            table.insert("web_search".into(), toml::Value::Boolean(enabled));
        }
    }
    for (env_key, key) in [
        ("RONIN_ALLOWED_TOOLS", "allowed_tools"),
        ("RONIN_DENIED_TOOLS", "denied_tools"),
        ("RONIN_ALLOWED_COMMANDS", "allowed_commands"),
        ("RONIN_DENIED_COMMANDS", "denied_commands"),
    ] {
        if let Some(v) = read_env(env_key) {
            if !v.is_empty() {
                table.insert(
                    key.into(),
                    toml::Value::Array(
                        v.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| toml::Value::String(s.into()))
                            .collect(),
                    ),
                );
            }
        }
    }
    if let Some(v) = read_env("RONIN_MAX_CREDITS") {
        if !v.is_empty() {
            match v.trim().parse::<f64>() {
                Ok(credits) => {
                    table.insert("max_credits".into(), toml::Value::Float(credits));
                }
                Err(_) => {
                    return Err(ConfigError::Invalid(
                        "max_credits: expected a number".into(),
                    ))
                }
            }
        }
    }
    if let Some(v) = read_env("RONIN_MAX_ROUNDS") {
        if !v.is_empty() {
            match v.trim().parse::<u32>() {
                Ok(rounds) => {
                    table.insert("max_rounds".into(), toml::Value::Integer(i64::from(rounds)));
                }
                Err(_) => {
                    return Err(ConfigError::Invalid(
                        "max_rounds: expected a whole number".into(),
                    ))
                }
            }
        }
    }
    if let Some(url) = api_url_override {
        if !url.is_empty() {
            table.insert("api_url".into(), toml::Value::String(url.into()));
        }
    }
    let config: RoninConfig = match value.try_into() {
        Ok(config) => config,
        Err(error) => return Err(ConfigError::Invalid(error.to_string())),
    };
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
    let path = home.join(".ronin/config.toml");
    let raw = match fs::read_to_string(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(ConfigError::Toml(path, error.to_string())),
    };
    let mut document = raw
        .parse::<DocumentMut>()
        .map_err(|error| ConfigError::Toml(path.clone(), error.to_string()))?;
    document["default_model"] = value(model);
    document["permission_mode"] = value(match permission_mode {
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdits => "accept-edits",
        PermissionMode::Plan => "plan",
        PermissionMode::Auto => "auto",
        PermissionMode::Yolo => "default",
    });
    document["max_credits"] = value(max_credits);
    fs::create_dir_all(path.parent().expect("config has a parent"))
        .map_err(|error| ConfigError::Toml(path.clone(), error.to_string()))?;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().expect("config has a parent"))
        .map_err(|error| ConfigError::Toml(path.clone(), error.to_string()))?;
    temp.write_all(document.to_string().as_bytes())
        .map_err(|error| ConfigError::Toml(path.clone(), error.to_string()))?;
    temp.persist(&path)
        .map_err(|error| ConfigError::Toml(path, error.error.to_string()))?;
    Ok(())
}
fn merge_file(base: &mut toml::Value, path: &Path) -> Result<(), ConfigError> {
    let raw = match fs::read_to_string(path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(ConfigError::Toml(path.into(), e.to_string())),
    };
    let next: toml::Value =
        toml::from_str(&raw).map_err(|e| ConfigError::Toml(path.into(), e.to_string()))?;
    let b = base.as_table_mut().unwrap();
    for (k, v) in next
        .as_table()
        .ok_or_else(|| ConfigError::Toml(path.into(), "root must be a table".into()))?
    {
        b.insert(k.clone(), v.clone());
    }
    Ok(())
}
