use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use ronin_agent_core::{
    AgentMessage, AgentSessionMetadata, AgentStopReason, FileChange, TokenUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    env, fs,
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credentials {
    #[serde(default)]
    pub dev_user_id: Option<String>,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

/// The current user's home directory, resolved the same way on every platform:
/// the OS profile directory, then `$HOME`, then `%USERPROFILE%`, then `.`.
pub fn user_home_dir() -> PathBuf {
    if let Some(dirs) = directories::UserDirs::new() {
        return dirs.home_dir().to_path_buf();
    }
    for variable in ["HOME", "USERPROFILE"] {
        if let Some(value) = env::var_os(variable) {
            if !value.is_empty() {
                return PathBuf::from(value);
            }
        }
    }
    PathBuf::from(".")
}

pub fn ronin_dir(home: &Path) -> PathBuf {
    home.join(".ronin")
}
pub fn credentials_path(home: &Path) -> PathBuf {
    ronin_dir(home).join("credentials")
}
fn credentials_path_for(home: &Path, api_url: &str) -> PathBuf {
    ronin_dir(home).join(format!("credentials-{}.json", url_key(api_url)))
}

fn url_key(api_url: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(api_url.trim_end_matches('/').as_bytes());
    hex(&digest[..12])
}

pub fn load_credentials(home: &Path) -> Credentials {
    load_credentials_at(&credentials_path(home))
}

/// Unscoped legacy files can only be used with the original hosted API.
fn uses_legacy_credentials(api_url: &str) -> bool {
    api_url.trim_end_matches('/') == crate::config::RoninConfig::default().api_url
}

/// Load credentials for `api_url` under `home`.
///
/// A file-backed development identity (`--dev-user`) always wins, so a stale
/// OAuth entry in the OS vault can never shadow it. Otherwise OAuth tokens come
/// from the OS credential vault, scoped to this `(home, api_url)` pair; the
/// legacy URL-keyed vault entry is migrated on first successful access. Only
/// the default API falls back to the old file when no scoped credentials exist.
pub fn load_credentials_for(home: &Path, api_url: &str) -> Credentials {
    let file_path = credentials_path_for(home, api_url);
    let file = load_credentials_at(&file_path);
    if file.dev_user_id.is_some() {
        return file;
    }
    let account = keychain_account(home, api_url);
    if let Some(value) = keychain_read(&account) {
        return value;
    }
    if is_user_home(home) {
        let legacy_account = legacy_keychain_account(api_url);
        if let Some(value) = keychain_read(&legacy_account) {
            if keychain_write(&account, &value) {
                keychain_delete(&legacy_account);
            }
            return value;
        }
    }
    if uses_legacy_credentials(api_url) && matches!(file_path.try_exists(), Ok(false)) {
        return load_credentials(home);
    }
    file
}
pub fn save_credentials(home: &Path, value: &Credentials) -> Result<(), std::io::Error> {
    save_credentials_at(home, &credentials_path(home), value)
}

fn load_credentials_at(path: &Path) -> Credentials {
    match fs::read_to_string(path) {
        Ok(contents) => match serde_json::from_str(&contents) {
            Ok(credentials) => credentials,
            Err(_) => Credentials::default(),
        },
        Err(_) => Credentials::default(),
    }
}

fn save_credentials_at(
    home: &Path,
    path: &Path,
    value: &Credentials,
) -> Result<(), std::io::Error> {
    match secure_dir(&ronin_dir(home)) {
        Ok(()) => atomic_json(path, value),
        Err(error) => Err(error),
    }
}

/// Save credentials for `api_url` under `home`. OAuth tokens go to the OS
/// vault when available; development identities stay file-backed and remove
/// any vault entry that could otherwise be mistaken for the active login.
pub fn save_credentials_for(
    home: &Path,
    api_url: &str,
    value: &Credentials,
) -> Result<(), std::io::Error> {
    let path = credentials_path_for(home, api_url);
    if value.dev_user_id.is_none() && keychain_write(&keychain_account(home, api_url), value) {
        let _ = fs::remove_file(path);
    } else {
        if let Err(error) = save_credentials_at(home, &path, value) {
            return Err(error);
        }
        if value.dev_user_id.is_some() {
            delete_keychain_entries(home, api_url);
        }
    }
    if uses_legacy_credentials(api_url) {
        clear_credentials(home);
    }
    Ok(())
}
pub fn clear_credentials(home: &Path) {
    let _ = fs::remove_file(credentials_path(home));
}

pub fn clear_credentials_for(home: &Path, api_url: &str) {
    delete_keychain_entries(home, api_url);
    let _ = fs::remove_file(credentials_path_for(home, api_url));
    if uses_legacy_credentials(api_url) {
        clear_credentials(home);
    }
}

const KEYCHAIN_SERVICE: &str = "africa.ronin.cli";
/// Unit tests must never read or write the developer's real OS vault.
const KEYCHAIN_ENABLED: bool = !cfg!(test);

fn delete_keychain_entries(home: &Path, api_url: &str) {
    keychain_delete(&keychain_account(home, api_url));
    if is_user_home(home) {
        keychain_delete(&legacy_keychain_account(api_url));
    }
}

fn normalized_home(home: &Path) -> PathBuf {
    match fs::canonicalize(home) {
        Ok(path) => path,
        Err(_) => home.to_path_buf(),
    }
}

/// Whether `home` is the current user's real home directory. The user's own
/// home is resolved and canonicalized once per process, since credential
/// lookups ask this repeatedly.
fn is_user_home(home: &Path) -> bool {
    static USER_HOME: OnceLock<PathBuf> = OnceLock::new();
    normalized_home(home) == *USER_HOME.get_or_init(|| normalized_home(&user_home_dir()))
}

/// Vault account for one `(home, api_url)` pair, so custom `home` directories
/// (and tests) never share tokens with the real profile.
fn keychain_account(home: &Path, api_url: &str) -> String {
    use sha2::{Digest, Sha256};
    let scope = format!(
        "{}\n{}",
        normalized_home(home).to_string_lossy(),
        api_url.trim_end_matches('/')
    );
    let digest = Sha256::digest(scope.as_bytes());
    format!("api-{}", hex(&digest[..12]))
}

/// Endpoint credentials have a separate namespace from hosted refresh tokens.
pub(crate) fn endpoint_account(home: &Path, name: &str, base_url: &str) -> String {
    format!("endpoint-{name}-{}", keychain_account(home, base_url))
}

pub(crate) const VAULT_ERROR: &str =
    "Endpoint credential store unavailable. Use api_key_env instead.";

pub(crate) fn endpoint_entry(account: &str) -> Result<keyring::Entry, String> {
    if !KEYCHAIN_ENABLED {
        return Err(VAULT_ERROR.into());
    }
    keyring::Entry::new(KEYCHAIN_SERVICE, account).map_err(|_| VAULT_ERROR.into())
}

/// Pre-scoping vault account, keyed by API URL only.
fn legacy_keychain_account(api_url: &str) -> String {
    format!("api-{}", url_key(api_url))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn keychain_read(account: &str) -> Option<Credentials> {
    if !KEYCHAIN_ENABLED {
        return None;
    }
    let entry = match keyring::Entry::new(KEYCHAIN_SERVICE, account) {
        Ok(entry) => entry,
        Err(_) => return None,
    };
    let secret = match entry.get_password() {
        Ok(secret) => secret,
        Err(_) => return None,
    };
    serde_json::from_str(&secret).ok()
}

fn keychain_write(account: &str, value: &Credentials) -> bool {
    if !KEYCHAIN_ENABLED {
        return false;
    }
    let Ok(secret) = serde_json::to_string(value) else {
        return false;
    };
    keyring::Entry::new(KEYCHAIN_SERVICE, account)
        .and_then(|entry| entry.set_password(&secret))
        .is_ok()
}

fn keychain_delete(account: &str) {
    if !KEYCHAIN_ENABLED {
        return;
    }
    if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, account) {
        let _ = entry.delete_credential();
    }
}
pub fn access_token_expiry(token: &str) -> Option<i64> {
    let raw = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(raw).ok()?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()?
        .get("exp")?
        .as_i64()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSession {
    pub version: u8,
    pub id: String,
    pub cwd: String,
    pub model: String,
    pub provider_session_id: String,
    pub messages: Vec<AgentMessage>,
    pub cost_micro: u64,
    pub rounds: u32,
    #[serde(default)]
    pub last_usage: Option<TokenUsage>,
    #[serde(default)]
    pub context_percent: Option<f64>,
    #[serde(default)]
    pub active_generation_id: Option<String>,
    #[serde(default)]
    pub stop_reason: Option<AgentStopReason>,
    pub state: SessionState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub compaction_count: u32,
    #[serde(default)]
    pub model_history: Vec<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub archived_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default = "default_permission_mode")]
    pub permission_mode: String,
    #[serde(default)]
    pub pending_turn_base: Option<usize>,
    #[serde(default)]
    pub activity: Vec<SessionActivity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_turn_changes: Vec<FileChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_turn_affected_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_turn_commands: Vec<String>,
}

fn default_permission_mode() -> String {
    "default".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActivity {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub created_at: String,
}

/// Session metadata without the transcript, for listings that must not pay
/// to deserialize every message. Field names and defaults match
/// [`LocalSession`], so v1/v2 records read the same way.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub version: u8,
    pub id: String,
    pub cwd: String,
    pub model: String,
    pub cost_micro: u64,
    pub rounds: u32,
    pub state: SessionState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub compaction_count: u32,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub archived_at: Option<DateTime<Utc>>,
}

impl SessionSummary {
    /// Opened, but never prompted. Protocol clients create these while probing.
    pub fn is_unused(&self) -> bool {
        self.rounds == 0 && self.title.is_none()
    }
}

/// Reads only a record's `version`; serde skips every other field without
/// building a DOM. Any JSON value is accepted so a non-numeric version is
/// reported as unsupported rather than corrupt.
#[derive(Deserialize)]
struct VersionProbe {
    #[serde(default)]
    version: Option<Value>,
}

/// Schema version of the session record in `raw`, or `Corrupt` when `raw` is
/// not valid JSON. A missing or non-numeric version reads as 0.
fn session_version(id: &str, raw: &str) -> Result<u64, SessionError> {
    match serde_json::from_str::<VersionProbe>(raw) {
        Ok(probe) => match probe.version.as_ref().and_then(Value::as_u64) {
            Some(version) => Ok(version),
            None => Ok(0),
        },
        Err(error) => Err(SessionError::Corrupt(id.into(), error.to_string())),
    }
}

/// Parses a supported (v1-v3) session record, migrating v1/v2 to v3.
fn parse_session_str(id: &str, raw: &str) -> Result<LocalSession, SessionError> {
    let version = match session_version(id, raw) {
        Ok(version) => version,
        Err(error) => return Err(error),
    };
    parse_supported_session(id, raw, version)
}

fn parse_supported_session(
    id: &str,
    raw: &str,
    version: u64,
) -> Result<LocalSession, SessionError> {
    if !matches!(version, 1..=3) {
        return Err(SessionError::Version(id.into(), version));
    }
    let mut session = match serde_json::from_str::<LocalSession>(raw) {
        Ok(session) => session,
        Err(error) => return Err(SessionError::Corrupt(id.into(), error.to_string())),
    };
    if version <= 2 {
        session.version = 3;
        session.compaction_count = 0;
        if session.model_history.is_empty() {
            session.model_history = vec![session.model.clone()]
        }
    }
    Ok(session)
}

/// Like [`parse_session_str`], but reads only the listing metadata.
fn parse_summary_str(id: &str, raw: &str) -> Result<SessionSummary, SessionError> {
    let version = match session_version(id, raw) {
        Ok(version) => version,
        Err(error) => return Err(error),
    };
    if !matches!(version, 1..=3) {
        return Err(SessionError::Version(id.into(), version));
    }
    let mut summary = match serde_json::from_str::<SessionSummary>(raw) {
        Ok(summary) => summary,
        Err(error) => return Err(SessionError::Corrupt(id.into(), error.to_string())),
    };
    if version <= 2 {
        summary.version = 3;
        summary.compaction_count = 0;
    }
    Ok(summary)
}

/// Summaries of every readable session record in `dir`, keyed by file stem,
/// newest first, optionally limited to sessions for `cwd`.
fn summaries_in(dir: &Path, cwd: Option<&Path>) -> Vec<(String, SessionSummary)> {
    let cwd = cwd.map(|path| path.to_string_lossy());
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if !is_json_record(&entry) {
            continue;
        }
        let path = entry.path();
        let Some(id) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(summary) = parse_summary_str(id, &raw) else {
            continue;
        };
        if cwd.as_ref().is_none_or(|cwd| summary.cwd == *cwd) {
            out.push((id.to_string(), summary));
        }
    }
    out.sort_by(|a, b| b.1.updated_at.cmp(&a.1.updated_at));
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLeaseOwner {
    pub version: u8,
    pub session_id: String,
    pub surface: String,
    pub pid: u32,
    pub app_version: String,
    pub acquired_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub enum SessionLeaseStatus {
    Available,
    Live(SessionLeaseOwner),
    Stale(SessionLeaseOwner),
}

pub struct SessionLease {
    file: File,
    sidecar: PathBuf,
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        // Remove the sidecar while still holding the lock so a new owner's
        // sidecar can never be deleted by the previous owner.
        let _ = fs::remove_file(&self.sidecar);
        let _ = FileExt::unlock(&self.file);
    }
}

fn lease_unavailable() -> SessionError {
    SessionError::Io(std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "session writer lease is unavailable",
    ))
}

/// Only regular `*.json` files are session records; this skips in-flight
/// atomic-write temp files and anything else left in the directory.
fn is_json_record(entry: &fs::DirEntry) -> bool {
    let is_file = match entry.file_type() {
        Ok(file_type) => file_type.is_file(),
        Err(_) => false,
    };
    is_file && entry.path().extension().and_then(|value| value.to_str()) == Some("json")
}

#[derive(Debug, Clone)]
pub enum SessionScanEntry {
    Session(Box<LocalSession>),
    Unsupported {
        id: String,
        version: u64,
    },
    Quarantined {
        id: String,
        reason: String,
        path: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Active,
    Completed,
    Interrupted,
}
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("Session {0} was not found.")]
    NotFound(String),
    #[error("Session {0} is corrupt: {1}")]
    Corrupt(String, String),
    #[error("Session {0} uses unsupported schema version {1}.")]
    Version(String, u64),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}
pub struct SessionStore {
    home: PathBuf,
}

impl LocalSession {
    pub fn metadata(&self, cwd: &Path) -> AgentSessionMetadata {
        self.metadata_for(cwd, "cli")
    }

    pub fn metadata_for(&self, cwd: &Path, source: &str) -> AgentSessionMetadata {
        AgentSessionMetadata {
            schema_version: 2,
            session_id: self.id.clone(),
            title: None,
            summary: None,
            workspace_name: cwd
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned),
            models: if self.model_history.is_empty() {
                vec![self.model.clone()]
            } else {
                self.model_history.clone()
            },
            cost_micro: self.cost_micro,
            rounds: self.rounds,
            state: match &self.state {
                SessionState::Active => "active",
                SessionState::Completed => "completed",
                SessionState::Interrupted => "interrupted",
            }
            .into(),
            source: source.into(),
            started_at: self.created_at.to_rfc3339(),
            updated_at: self.updated_at.to_rfc3339(),
            archived_at: self.archived_at.map(|value| value.to_rfc3339()),
            parent_session_id: self.parent_session_id.clone(),
        }
    }
}
impl SessionStore {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }
    fn dir(&self) -> PathBuf {
        ronin_dir(&self.home).join("sessions")
    }
    fn path(&self, id: &str) -> Result<PathBuf, SessionError> {
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(SessionError::Corrupt(id.into(), "invalid id".into()));
        }
        Ok(self.dir().join(format!("{id}.json")))
    }
    pub fn create(
        &self,
        cwd: &Path,
        model: &str,
        messages: Vec<AgentMessage>,
    ) -> Result<LocalSession, SessionError> {
        let now = Utc::now();
        let session = LocalSession {
            version: 3,
            id: Uuid::new_v4().to_string(),
            cwd: cwd.to_string_lossy().into(),
            model: model.into(),
            provider_session_id: Uuid::new_v4().to_string(),
            messages,
            cost_micro: 0,
            rounds: 0,
            last_usage: None,
            context_percent: None,
            active_generation_id: None,
            stop_reason: None,
            state: SessionState::Active,
            created_at: now,
            updated_at: now,
            compaction_count: 0,
            model_history: vec![model.into()],
            title: None,
            archived_at: None,
            parent_session_id: None,
            permission_mode: default_permission_mode(),
            pending_turn_base: None,
            activity: vec![],
            last_turn_changes: vec![],
            last_turn_affected_paths: vec![],
            last_turn_commands: vec![],
        };
        self.save(&session)
    }
    pub fn load(&self, id: &str) -> Result<LocalSession, SessionError> {
        let path = match self.path(id) {
            Ok(path) => path,
            Err(error) => return Err(error),
        };
        match fs::read_to_string(path) {
            Ok(raw) => parse_session_str(id, &raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(SessionError::NotFound(id.into()))
            }
            Err(error) => Err(SessionError::Io(error)),
        }
    }
    pub fn save(&self, value: &LocalSession) -> Result<LocalSession, SessionError> {
        let mut next = value.clone();
        next.version = 3;
        // Keep the newest activity entries; the oldest are dropped first.
        if next.activity.len() > MAX_ACTIVITY_ENTRIES {
            let excess = next.activity.len() - MAX_ACTIVITY_ENTRIES;
            next.activity.drain(..excess);
        }
        next.updated_at = Utc::now();
        let path = match self.path(&next.id) {
            Ok(path) => path,
            Err(error) => return Err(error),
        };
        // `atomic_json` secures the sessions directory itself.
        if let Err(error) = atomic_json(&path, &next) {
            return Err(SessionError::Io(error));
        }
        Ok(next)
    }
    pub fn list_all(&self, cwd: Option<&Path>) -> Vec<LocalSession> {
        let mut out = fs::read_dir(self.dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(is_json_record)
            .filter_map(|e| {
                e.path()
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .and_then(|id| self.load(id).ok())
            })
            .filter(|s| cwd.is_none_or(|c| s.cwd == c.to_string_lossy()))
            .collect::<Vec<_>>();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        out
    }
    pub fn list(&self, cwd: Option<&Path>) -> Vec<LocalSession> {
        self.list_all(cwd)
            .into_iter()
            .filter(|session| session.archived_at.is_none())
            .collect()
    }
    /// Newest non-archived session for `cwd`, preferring one that was actually
    /// used over sessions that were only opened. Only the winning record's
    /// transcript is deserialized; a record whose metadata reads but whose
    /// full body does not is skipped, matching [`Self::list`].
    pub fn latest(&self, cwd: &Path) -> Option<LocalSession> {
        let mut candidates = summaries_in(&self.dir(), Some(cwd));
        // The sort is stable, so each group stays newest first.
        candidates.sort_by_key(|(_, summary)| summary.is_unused());
        candidates
            .into_iter()
            .filter(|(_, summary)| summary.archived_at.is_none())
            .find_map(|(id, _)| self.load(&id).ok())
    }

    /// Metadata for every session (archived included), newest first.
    pub fn list_all_summaries(&self, cwd: Option<&Path>) -> Vec<SessionSummary> {
        summaries_in(&self.dir(), cwd)
            .into_iter()
            .map(|(_, summary)| summary)
            .collect()
    }

    /// Metadata for non-archived sessions, newest first.
    pub fn list_summaries(&self, cwd: Option<&Path>) -> Vec<SessionSummary> {
        self.list_all_summaries(cwd)
            .into_iter()
            .filter(|summary| summary.archived_at.is_none())
            .collect()
    }

    /// Metadata for trashed sessions, newest first.
    pub fn list_trash_summaries(&self, cwd: Option<&Path>) -> Vec<SessionSummary> {
        summaries_in(&self.trash_dir(), cwd)
            .into_iter()
            .map(|(_, summary)| summary)
            .collect()
    }

    /// Metadata for the newest non-archived session for `cwd`.
    pub fn latest_summary(&self, cwd: &Path) -> Option<SessionSummary> {
        self.list_summaries(Some(cwd)).into_iter().next()
    }

    fn trash_dir(&self) -> PathBuf {
        ronin_dir(&self.home).join("session-trash")
    }
    fn quarantine_dir(&self) -> PathBuf {
        ronin_dir(&self.home).join("session-quarantine")
    }
    fn lease_dir(&self) -> PathBuf {
        ronin_dir(&self.home).join("session-leases")
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<LocalSession, SessionError> {
        let mut session = self.load(id)?;
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 200 {
            return Err(SessionError::Corrupt(
                id.into(),
                "title must contain 1-200 characters".into(),
            ));
        }
        session.title = Some(title.into());
        self.save(&session)
    }

    pub fn set_archived(&self, id: &str, archived: bool) -> Result<LocalSession, SessionError> {
        let mut session = self.load(id)?;
        session.archived_at = archived.then(Utc::now);
        self.save(&session)
    }

    pub fn fork(&self, id: &str) -> Result<LocalSession, SessionError> {
        let source = self.load(id)?;
        let now = Utc::now();
        let mut fork = source.clone();
        fork.id = Uuid::new_v4().to_string();
        fork.provider_session_id = Uuid::new_v4().to_string();
        fork.parent_session_id = Some(source.id);
        fork.title = Some(format!(
            "Fork of {}",
            source.title.unwrap_or_else(|| "Untitled session".into())
        ));
        fork.archived_at = None;
        fork.cost_micro = 0;
        fork.rounds = 0;
        fork.last_usage = None;
        fork.context_percent = None;
        fork.active_generation_id = None;
        fork.stop_reason = None;
        fork.state = SessionState::Active;
        fork.created_at = now;
        fork.updated_at = now;
        fork.compaction_count = 0;
        fork.pending_turn_base = None;
        fork.activity.clear();
        fork.last_turn_changes.clear();
        fork.last_turn_affected_paths.clear();
        fork.last_turn_commands.clear();
        fork.permission_mode = default_permission_mode();
        self.save(&fork)
    }

    pub fn trash(&self, id: &str) -> Result<(), SessionError> {
        let source = self.path(id)?;
        if !source.exists() {
            return Err(SessionError::NotFound(id.into()));
        }
        secure_dir(&self.trash_dir())?;
        fs::rename(source, self.trash_dir().join(format!("{id}.json")))?;
        Ok(())
    }

    pub fn list_trash(&self, cwd: Option<&Path>) -> Vec<LocalSession> {
        let mut out = fs::read_dir(self.trash_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let raw = fs::read_to_string(entry.path()).ok()?;
                serde_json::from_str::<LocalSession>(&raw).ok()
            })
            .filter(|session| cwd.is_none_or(|path| session.cwd == path.to_string_lossy()))
            .collect::<Vec<_>>();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        out
    }

    pub fn restore(&self, id: &str) -> Result<LocalSession, SessionError> {
        // Validate the id before it is used to build any path, so ids such as
        // "../x" can never escape the trash directory.
        let destination = match self.path(id) {
            Ok(path) => path,
            Err(error) => return Err(error),
        };
        let source = self.trash_dir().join(format!("{id}.json"));
        if !source.exists() {
            return Err(SessionError::NotFound(id.into()));
        }
        if let Err(error) = secure_dir(&self.dir()) {
            return Err(SessionError::Io(error));
        }
        if let Err(error) = fs::rename(&source, destination) {
            return Err(SessionError::Io(error));
        }
        self.load(id)
    }

    pub fn empty_trash(&self) -> Result<usize, SessionError> {
        let entries = fs::read_dir(self.trash_dir())
            .into_iter()
            .flatten()
            .flatten()
            .collect::<Vec<_>>();
        let mut removed = 0;
        for entry in entries {
            if entry.path().extension().and_then(|value| value.to_str()) == Some("json") {
                fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub fn scan(&self, cwd: Option<&Path>) -> Vec<SessionScanEntry> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.dir()).into_iter().flatten().flatten() {
            if !is_json_record(&entry) {
                continue;
            }
            let id = match entry.path().file_stem().and_then(|value| value.to_str()) {
                Some(stem) => stem.to_string(),
                None => "unknown".to_string(),
            };
            let raw = match fs::read_to_string(entry.path()) {
                Ok(value) => value,
                Err(error) => {
                    entries.push(SessionScanEntry::Quarantined {
                        id,
                        reason: error.to_string(),
                        path: entry.path().to_string_lossy().into(),
                    });
                    continue;
                }
            };
            let version = match session_version(&id, &raw) {
                Ok(version) => version,
                Err(error) => {
                    let _ = secure_dir(&self.quarantine_dir());
                    let target = self.quarantine_dir().join(format!(
                        "{}-{}.json",
                        id,
                        Utc::now().timestamp()
                    ));
                    let _ = fs::rename(entry.path(), &target);
                    entries.push(SessionScanEntry::Quarantined {
                        id,
                        reason: error.to_string(),
                        path: target.to_string_lossy().into(),
                    });
                    continue;
                }
            };
            if version > 3 {
                entries.push(SessionScanEntry::Unsupported { id, version });
                continue;
            }
            // Parse the bytes already read instead of re-reading via `load`.
            match parse_supported_session(&id, &raw, version) {
                Ok(session) if cwd.is_none_or(|path| session.cwd == path.to_string_lossy()) => {
                    entries.push(SessionScanEntry::Session(Box::new(session)))
                }
                Ok(_) => {}
                Err(error) => entries.push(SessionScanEntry::Quarantined {
                    id,
                    reason: error.to_string(),
                    path: entry.path().to_string_lossy().into(),
                }),
            }
        }
        entries
    }

    fn lease_paths(&self, id: &str) -> Result<(PathBuf, PathBuf), SessionError> {
        self.path(id)?;
        Ok((
            self.lease_dir().join(format!("{id}.lock")),
            self.lease_dir().join(format!("{id}.owner.json")),
        ))
    }

    pub fn lease_status(&self, id: &str) -> Result<SessionLeaseStatus, SessionError> {
        let (lock_path, sidecar) = self.lease_paths(id)?;
        secure_dir(&self.lease_dir())?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        let owner = fs::read_to_string(&sidecar)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok());
        match file.try_lock_exclusive() {
            Ok(()) => {
                let _ = FileExt::unlock(&file);
                Ok(owner
                    .map(SessionLeaseStatus::Stale)
                    .unwrap_or(SessionLeaseStatus::Available))
            }
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => {
                Ok(owner.map(SessionLeaseStatus::Live).unwrap_or_else(|| {
                    SessionLeaseStatus::Live(SessionLeaseOwner {
                        version: 1,
                        session_id: id.into(),
                        surface: "another client".into(),
                        pid: 0,
                        app_version: "unknown".into(),
                        acquired_at: Utc::now(),
                    })
                }))
            }
            Err(error) => Err(SessionError::Io(error)),
        }
    }

    /// Takes the exclusive writer lease for session `id`.
    ///
    /// The OS lock is taken first and the owner sidecar is inspected only while
    /// it is held, so two clients can never both pass the check. A sidecar left
    /// by a crashed owner (lock free, sidecar present) is reclaimed only when
    /// `allow_stale` is true; otherwise it is reported as unavailable.
    pub fn acquire_lease(
        &self,
        id: &str,
        surface: &str,
        app_version: &str,
        allow_stale: bool,
    ) -> Result<SessionLease, SessionError> {
        let (lock_path, sidecar) = match self.lease_paths(id) {
            Ok(paths) => paths,
            Err(error) => return Err(error),
        };
        if let Err(error) = secure_dir(&self.lease_dir()) {
            return Err(SessionError::Io(error));
        }
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
        {
            Ok(file) => file,
            Err(error) => return Err(SessionError::Io(error)),
        };
        match file.try_lock_exclusive() {
            Ok(()) => {}
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => {
                return Err(lease_unavailable())
            }
            Err(error) => return Err(SessionError::Io(error)),
        }
        let has_stale_owner = match fs::read_to_string(&sidecar) {
            Ok(raw) => serde_json::from_str::<SessionLeaseOwner>(&raw).is_ok(),
            Err(_) => false,
        };
        if has_stale_owner && !allow_stale {
            let _ = FileExt::unlock(&file);
            return Err(lease_unavailable());
        }
        let owner = SessionLeaseOwner {
            version: 1,
            session_id: id.into(),
            surface: surface.into(),
            pid: std::process::id(),
            app_version: app_version.into(),
            acquired_at: Utc::now(),
        };
        if let Err(error) = atomic_json(&sidecar, &owner) {
            let _ = FileExt::unlock(&file);
            return Err(SessionError::Io(error));
        }
        Ok(SessionLease { file, sidecar })
    }
}

const MAX_ACTIVITY_ENTRIES: usize = 500;

/// Creates `path` (and parents) and restricts it to the owner (`0o700`).
pub(crate) fn secure_dir(path: &Path) -> Result<(), std::io::Error> {
    if let Err(error) = fs::create_dir_all(path) {
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o700)) {
            return Err(error);
        }
    }
    Ok(())
}

/// Atomically replaces `path` with compact JSON for `value` plus a trailing
/// newline. The file is owner-only (`0o600`) before any data is written, and
/// its parent directory is created with [`secure_dir`].
///
/// Errors if `path` has no parent, or on any I/O or serialization failure;
/// the previous file is left untouched in that case.
pub(crate) fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<(), std::io::Error> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::other("atomic write target has no parent"));
    };
    if let Err(error) = secure_dir(parent) {
        return Err(error);
    }
    let mut tmp = match tempfile::NamedTempFile::new_in(parent) {
        Ok(tmp) => tmp,
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
        {
            return Err(error);
        }
    }
    {
        let mut writer = BufWriter::new(tmp.as_file_mut());
        if let Err(error) = serde_json::to_writer(&mut writer, value) {
            return Err(std::io::Error::from(error));
        }
        if let Err(error) = writer.write_all(b"\n") {
            return Err(error);
        }
        if let Err(error) = writer.flush() {
            return Err(error);
        }
    }
    match tmp.persist(path) {
        Ok(_) => Ok(()),
        Err(error) => Err(error.error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_agent_core::AgentMessage;

    #[test]
    fn loads_legacy_string_messages_from_v2_and_v3() {
        for raw in [
            r#"{"version":2,"id":"old","cwd":"/tmp","model":"m","providerSessionId":"p","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}],"costMicro":0,"rounds":1,"state":"completed","createdAt":"2025-01-01T00:00:00Z","updatedAt":"2025-01-01T00:00:00Z"}"#,
            r#"{"version":3,"id":"old","cwd":"/tmp","model":"m","providerSessionId":"p","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}],"costMicro":0,"rounds":1,"state":"completed","createdAt":"2025-01-01T00:00:00Z","updatedAt":"2025-01-01T00:00:00Z","modelHistory":["m"],"compactionCount":0}"#,
        ] {
            let session = match parse_session_str("old", raw) {
                Ok(session) => session,
                Err(error) => panic!("{error}"),
            };
            assert_eq!(session.version, 3);
            assert_eq!(
                session.messages,
                [
                    AgentMessage::user("hi"),
                    AgentMessage::Assistant {
                        content: "hello".into(),
                        tool_calls: None,
                        reasoning: None
                    }
                ]
            );
        }
    }

    #[test]
    fn session_preserves_images_and_reasoning() {
        use ronin_agent_core::{AssistantReasoning, ContentPart, MessageContent};
        let Ok(home) = tempfile::tempdir() else {
            panic!("tempdir")
        };
        let store = SessionStore::new(home.path());
        let messages = vec![
            AgentMessage::user(MessageContent::Parts(vec![
                ContentPart::Text {
                    text: "view".into(),
                },
                ContentPart::Image {
                    mime_type: "image/png".into(),
                    data: "YQ==".into(),
                },
            ])),
            AgentMessage::Assistant {
                content: "reply".into(),
                tool_calls: None,
                reasoning: Some(AssistantReasoning {
                    model: "m".into(),
                    fields: serde_json::Map::from_iter([(
                        "opaque".into(),
                        serde_json::json!(["test"]),
                    )]),
                }),
            },
        ];
        let Ok(session) = store.create(home.path(), "m", messages.clone()) else {
            panic!("create session")
        };
        let Ok(saved) = store.load(&session.id) else {
            panic!("load session")
        };
        assert_eq!(saved.version, 3);
        assert_eq!(saved.messages, messages);
    }

    #[test]
    fn fork_resets_accounting_and_trash_is_recoverable() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let mut session = store
            .create(
                workspace.path(),
                "openai/test",
                vec![AgentMessage::user("hello")],
            )
            .unwrap();
        session.title = Some("Original".into());
        session.cost_micro = 42;
        session.rounds = 3;
        session = store.save(&session).unwrap();
        let fork = store.fork(&session.id).unwrap();
        assert_eq!(fork.parent_session_id.as_deref(), Some(session.id.as_str()));
        assert_eq!(fork.cost_micro, 0);
        assert_eq!(fork.rounds, 0);
        assert_eq!(fork.messages, session.messages);
        store.trash(&fork.id).unwrap();
        assert!(store.load(&fork.id).is_err());
        assert_eq!(store.list_trash(Some(workspace.path())).len(), 1);
        assert_eq!(store.restore(&fork.id).unwrap().id, fork.id);
    }

    #[test]
    fn live_and_stale_leases_are_distinguished() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let session = store
            .create(workspace.path(), "openai/test", vec![])
            .unwrap();
        let lease = store
            .acquire_lease(&session.id, "desktop", "test", false)
            .unwrap();
        assert!(matches!(
            store.lease_status(&session.id).unwrap(),
            SessionLeaseStatus::Live(_)
        ));
        drop(lease);
        assert!(matches!(
            store.lease_status(&session.id).unwrap(),
            SessionLeaseStatus::Available
        ));
        let (_, sidecar) = store.lease_paths(&session.id).unwrap();
        atomic_json(
            &sidecar,
            &SessionLeaseOwner {
                version: 1,
                session_id: session.id.clone(),
                surface: "desktop".into(),
                pid: 999,
                app_version: "test".into(),
                acquired_at: Utc::now(),
            },
        )
        .unwrap();
        assert!(matches!(
            store.lease_status(&session.id).unwrap(),
            SessionLeaseStatus::Stale(_)
        ));
        assert!(store
            .acquire_lease(&session.id, "cli", "test", false)
            .is_err());
        assert!(store
            .acquire_lease(&session.id, "cli", "test", true)
            .is_ok());
    }

    #[test]
    fn malformed_records_are_quarantined_and_newer_records_stay_read_only() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        secure_dir(&store.dir()).unwrap();
        fs::write(store.dir().join("broken.json"), "not json").unwrap();
        fs::write(
            store.dir().join("future.json"),
            r#"{"version":99,"id":"future"}"#,
        )
        .unwrap();
        let scan = store.scan(None);
        assert!(scan.iter().any(
            |entry| matches!(entry, SessionScanEntry::Quarantined { id, .. } if id == "broken")
        ));
        assert!(scan.iter().any(|entry| matches!(entry, SessionScanEntry::Unsupported { id, version: 99 } if id == "future")));
        assert!(store.dir().join("future.json").exists());
    }

    fn temp_dir() -> tempfile::TempDir {
        match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        }
    }

    fn create_session(store: &SessionStore, cwd: &Path) -> LocalSession {
        match store.create(cwd, "openai/test", vec![]) {
            Ok(session) => session,
            Err(error) => panic!("create session: {error}"),
        }
    }

    #[test]
    fn empty_and_traversal_ids_are_rejected() {
        let home = temp_dir();
        let store = SessionStore::new(home.path());
        assert!(matches!(store.path(""), Err(SessionError::Corrupt(..))));
        assert!(matches!(store.load(""), Err(SessionError::Corrupt(..))));
        assert!(matches!(
            store.restore("../escape"),
            Err(SessionError::Corrupt(..))
        ));
        assert!(matches!(store.restore(""), Err(SessionError::Corrupt(..))));
        // A file planted outside the trash must not be reachable via restore.
        assert!(secure_dir(&ronin_dir(home.path())).is_ok());
        assert!(fs::write(ronin_dir(home.path()).join("escape.json"), "{}").is_ok());
        assert!(store.restore("../escape").is_err());
        assert!(ronin_dir(home.path()).join("escape.json").exists());
    }

    #[test]
    fn save_keeps_the_newest_activity_entries() {
        let home = temp_dir();
        let store = SessionStore::new(home.path());
        let mut session = create_session(&store, home.path());
        session.activity = (0..MAX_ACTIVITY_ENTRIES + 25)
            .map(|index| SessionActivity {
                id: index.to_string(),
                kind: "tool".into(),
                ..SessionActivity::default()
            })
            .collect();
        let saved = match store.save(&session) {
            Ok(saved) => saved,
            Err(error) => panic!("save: {error}"),
        };
        assert_eq!(saved.activity.len(), MAX_ACTIVITY_ENTRIES);
        assert_eq!(
            saved.activity.first().map(|entry| entry.id.as_str()),
            Some("25")
        );
        let newest = (MAX_ACTIVITY_ENTRIES + 24).to_string();
        assert_eq!(
            saved.activity.last().map(|entry| entry.id.as_str()),
            Some(newest.as_str())
        );
    }

    #[test]
    fn listing_and_scanning_ignore_temp_and_non_json_files() {
        let home = temp_dir();
        let store = SessionStore::new(home.path());
        let session = create_session(&store, home.path());
        // Simulate an in-flight atomic write and unrelated files.
        assert!(fs::write(store.dir().join(".tmpAbC123"), "{\"partial\":").is_ok());
        assert!(fs::write(store.dir().join("notes.txt"), "hello").is_ok());
        assert!(fs::create_dir_all(store.dir().join("nested.json")).is_ok());
        let listed = store.list_all(None);
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed.first().map(|value| value.id.as_str()),
            Some(session.id.as_str())
        );
        let scan = store.scan(None);
        assert_eq!(scan.len(), 1);
        assert!(matches!(scan.first(), Some(SessionScanEntry::Session(_))));
        // The temp file was not quarantined (moved) by the scan.
        assert!(store.dir().join(".tmpAbC123").exists());
        assert!(!store.quarantine_dir().exists());
    }

    #[test]
    fn live_lease_blocks_and_stale_lease_is_reclaimable() {
        let home = temp_dir();
        let store = SessionStore::new(home.path());
        let session = create_session(&store, home.path());
        let lease = match store.acquire_lease(&session.id, "cli", "test", true) {
            Ok(lease) => lease,
            Err(error) => panic!("acquire: {error}"),
        };
        // A live owner is never displaced, even when stale reclaim is allowed.
        assert!(store
            .acquire_lease(&session.id, "cli", "test", true)
            .is_err());
        drop(lease);
        let (_, sidecar) = match store.lease_paths(&session.id) {
            Ok(paths) => paths,
            Err(error) => panic!("lease paths: {error}"),
        };
        assert!(!sidecar.exists());
        // Leftover sidecar from a crashed process.
        let crashed = SessionLeaseOwner {
            version: 1,
            session_id: session.id.clone(),
            surface: "cli".into(),
            pid: 999_999,
            app_version: "old".into(),
            acquired_at: Utc::now(),
        };
        assert!(atomic_json(&sidecar, &crashed).is_ok());
        assert!(store
            .acquire_lease(&session.id, "cli", "test", false)
            .is_err());
        let reclaimed = match store.acquire_lease(&session.id, "cli", "test", true) {
            Ok(lease) => lease,
            Err(error) => panic!("reclaim: {error}"),
        };
        match fs::read_to_string(&sidecar) {
            Ok(raw) => assert!(raw.contains(&std::process::id().to_string())),
            Err(error) => panic!("sidecar: {error}"),
        }
        drop(reclaimed);
        assert!(matches!(
            store.lease_status(&session.id),
            Ok(SessionLeaseStatus::Available)
        ));
    }

    #[test]
    fn dev_user_file_credentials_are_never_shadowed() {
        let home = temp_dir();
        let dev = Credentials {
            dev_user_id: Some("dev-user".into()),
            ..Credentials::default()
        };
        let other_dev = Credentials {
            dev_user_id: Some("other-dev-user".into()),
            ..Credentials::default()
        };
        assert!(save_credentials_for(home.path(), "https://api.example/", &dev).is_ok());
        assert!(save_credentials_for(home.path(), "https://other.example", &other_dev).is_ok());
        let loaded = load_credentials_for(home.path(), "https://api.example");
        assert_eq!(loaded.dev_user_id.as_deref(), Some("dev-user"));
        assert!(loaded.access_token.is_none());
        assert_eq!(
            load_credentials_for(home.path(), "https://other.example")
                .dev_user_id
                .as_deref(),
            Some("other-dev-user")
        );
        clear_credentials_for(home.path(), "https://api.example");
        assert!(load_credentials_for(home.path(), "https://api.example")
            .dev_user_id
            .is_none());
        assert_eq!(
            load_credentials_for(home.path(), "https://other.example")
                .dev_user_id
                .as_deref(),
            Some("other-dev-user")
        );
    }

    #[test]
    fn file_backed_credentials_are_isolated_by_api_url() {
        let home = temp_dir();
        let first = Credentials {
            access_token: Some("first-token".into()),
            ..Credentials::default()
        };
        let second = Credentials {
            access_token: Some("second-token".into()),
            ..Credentials::default()
        };
        assert!(save_credentials_for(home.path(), "https://first.example", &first).is_ok());
        assert!(save_credentials_for(home.path(), "https://second.example", &second).is_ok());
        assert_eq!(
            load_credentials_for(home.path(), "https://first.example")
                .access_token
                .as_deref(),
            Some("first-token")
        );
        assert_eq!(
            load_credentials_for(home.path(), "https://second.example")
                .access_token
                .as_deref(),
            Some("second-token")
        );
        clear_credentials_for(home.path(), "https://first.example");
        assert!(load_credentials_for(home.path(), "https://first.example")
            .access_token
            .is_none());
        assert_eq!(
            load_credentials_for(home.path(), "https://second.example")
                .access_token
                .as_deref(),
            Some("second-token")
        );
    }

    #[test]
    fn legacy_file_is_not_assigned_to_an_unknown_api_url() {
        let home = temp_dir();
        let legacy = Credentials {
            dev_user_id: Some("legacy-dev-user".into()),
            ..Credentials::default()
        };
        assert!(save_credentials(home.path(), &legacy).is_ok());
        assert!(load_credentials_for(home.path(), "https://new.example")
            .dev_user_id
            .is_none());
        assert_eq!(
            load_credentials(home.path()).dev_user_id.as_deref(),
            Some("legacy-dev-user")
        );
        let api = crate::config::RoninConfig::default().api_url;
        assert_eq!(
            load_credentials_for(home.path(), &api).dev_user_id,
            legacy.dev_user_id
        );
        let scoped = Credentials {
            access_token: Some("new-token".into()),
            ..Credentials::default()
        };
        assert!(save_credentials_for(home.path(), &api, &scoped).is_ok());
        assert_eq!(
            load_credentials_for(home.path(), &api).access_token,
            scoped.access_token
        );
        clear_credentials_for(home.path(), &api);
        assert!(load_credentials_for(home.path(), &api)
            .dev_user_id
            .is_none());
    }

    #[test]
    fn keychain_accounts_are_scoped_by_home_and_normalized_url() {
        let first = temp_dir();
        let second = temp_dir();
        let api = "https://api.example";
        assert_eq!(
            keychain_account(first.path(), api),
            keychain_account(first.path(), "https://api.example/")
        );
        assert_ne!(
            keychain_account(first.path(), api),
            keychain_account(second.path(), api)
        );
        assert_ne!(
            keychain_account(first.path(), api),
            keychain_account(first.path(), "https://other.example")
        );
        assert_ne!(
            keychain_account(first.path(), api),
            legacy_keychain_account(api)
        );
        assert!(!is_user_home(first.path()));
    }

    fn read_record(path: &Path) -> Value {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) => panic!("read {}: {error}", path.display()),
        };
        match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => panic!("parse {}: {error}", path.display()),
        }
    }

    /// Rewrites a stored record through `edit`, bypassing `save`.
    fn edit_record(store: &SessionStore, id: &str, edit: impl FnOnce(&mut Value)) {
        let path = match store.path(id) {
            Ok(path) => path,
            Err(error) => panic!("path: {error}"),
        };
        let mut value = read_record(&path);
        edit(&mut value);
        let raw = match serde_json::to_string(&value) {
            Ok(raw) => raw,
            Err(error) => panic!("serialize: {error}"),
        };
        assert!(fs::write(&path, raw).is_ok());
    }

    fn set_field(value: &mut Value, key: &str, field: Value) {
        match value.as_object_mut() {
            Some(object) => {
                object.insert(key.into(), field);
            }
            None => panic!("record is not an object"),
        }
    }

    fn downgrade_to_v1(value: &mut Value) {
        set_field(value, "version", 1.into());
        match value.as_object_mut() {
            Some(object) => {
                object.remove("compactionCount");
                object.remove("modelHistory");
            }
            None => panic!("record is not an object"),
        }
    }

    #[test]
    fn saved_records_are_compact_and_owner_only() {
        let home = temp_dir();
        let store = SessionStore::new(home.path());
        let session = create_session(&store, home.path());
        let path = match store.path(&session.id) {
            Ok(path) => path,
            Err(error) => panic!("path: {error}"),
        };
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) => panic!("read: {error}"),
        };
        assert!(raw.ends_with('\n'));
        assert_eq!(raw.matches('\n').count(), 1, "record is not compact: {raw}");
        assert!(matches!(store.load(&session.id), Ok(loaded) if loaded.id == session.id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match fs::metadata(&path) {
                Ok(metadata) => assert_eq!(metadata.permissions().mode() & 0o777, 0o600),
                Err(error) => panic!("metadata: {error}"),
            }
            match fs::metadata(store.dir()) {
                Ok(metadata) => assert_eq!(metadata.permissions().mode() & 0o777, 0o700),
                Err(error) => panic!("metadata: {error}"),
            }
        }
    }

    #[test]
    fn load_reports_corrupt_and_unsupported_records() {
        let home = temp_dir();
        let store = SessionStore::new(home.path());
        assert!(secure_dir(&store.dir()).is_ok());
        assert!(fs::write(store.dir().join("broken.json"), "{\"version\":3,").is_ok());
        assert!(fs::write(store.dir().join("future.json"), r#"{"version":4}"#).is_ok());
        assert!(fs::write(store.dir().join("unversioned.json"), "{}").is_ok());
        assert!(fs::write(store.dir().join("textual.json"), r#"{"version":"3"}"#).is_ok());
        assert!(matches!(
            store.load("broken"),
            Err(SessionError::Corrupt(..))
        ));
        assert!(matches!(
            store.load("future"),
            Err(SessionError::Version(_, 4))
        ));
        assert!(matches!(
            store.load("unversioned"),
            Err(SessionError::Version(_, 0))
        ));
        assert!(matches!(
            store.load("textual"),
            Err(SessionError::Version(_, 0))
        ));
        assert!(matches!(
            store.load("missing"),
            Err(SessionError::NotFound(_))
        ));
    }

    #[test]
    fn summaries_migrate_old_records_and_skip_transcripts() {
        let home = temp_dir();
        let workspace = temp_dir();
        let store = SessionStore::new(home.path());
        let legacy = create_session(&store, workspace.path());
        let archived = create_session(&store, workspace.path());
        let elsewhere = create_session(&store, home.path());
        edit_record(&store, &legacy.id, |value| {
            downgrade_to_v1(value);
            set_field(value, "compactionCount", 7.into());
            set_field(value, "updatedAt", "2030-01-01T00:00:00Z".into());
        });
        assert!(store.set_archived(&archived.id, true).is_ok());
        let all = store.list_all_summaries(Some(workspace.path()));
        assert_eq!(all.len(), 2);
        // Newest first; v1 records read as migrated v3 metadata.
        match all.first() {
            Some(first) => {
                assert_eq!(first.id, legacy.id);
                assert_eq!(first.version, 3);
                assert_eq!(first.compaction_count, 0);
            }
            None => panic!("missing summaries"),
        }
        let active = store.list_summaries(Some(workspace.path()));
        assert_eq!(active.len(), 1);
        assert_eq!(store.list_all_summaries(None).len(), 3);
        match store.latest_summary(workspace.path()) {
            Some(summary) => assert_eq!(summary.id, legacy.id),
            None => panic!("missing latest summary"),
        }
        assert!(store.trash(&elsewhere.id).is_ok());
        let trashed = store.list_trash_summaries(None);
        assert_eq!(trashed.len(), 1);
        assert_eq!(
            trashed.first().map(|summary| summary.id.as_str()),
            Some(elsewhere.id.as_str())
        );
        assert!(store
            .list_trash_summaries(Some(workspace.path()))
            .is_empty());
    }

    #[test]
    fn latest_prefers_a_used_session_over_a_newer_empty_one() {
        let home = temp_dir();
        let workspace = temp_dir();
        let store = SessionStore::new(home.path());
        let used = create_session(&store, workspace.path());
        let empty = create_session(&store, workspace.path());
        edit_record(&store, &used.id, |value| {
            set_field(value, "title", "Real work".into());
        });
        edit_record(&store, &empty.id, |value| {
            set_field(value, "updatedAt", "2031-01-01T00:00:00Z".into());
        });
        assert!(matches!(store.latest(workspace.path()), Some(session) if session.id == used.id));
    }

    #[test]
    fn latest_loads_the_newest_readable_session_only() {
        let home = temp_dir();
        let workspace = temp_dir();
        let store = SessionStore::new(home.path());
        let older = create_session(&store, workspace.path());
        let newer = create_session(&store, workspace.path());
        edit_record(&store, &older.id, |value| {
            set_field(value, "updatedAt", "2030-01-01T00:00:00Z".into());
        });
        edit_record(&store, &newer.id, |value| {
            set_field(value, "updatedAt", "2031-01-01T00:00:00Z".into());
        });
        // The older transcript is unreadable, but only metadata is needed to
        // rank it, and only the winner's transcript is loaded.
        edit_record(&store, &older.id, |value| {
            set_field(value, "messages", 5.into());
        });
        assert_eq!(store.list_all_summaries(None).len(), 2);
        assert_eq!(store.list_all(None).len(), 1);
        match store.latest(workspace.path()) {
            Some(session) => assert_eq!(session.id, newer.id),
            None => panic!("missing latest session"),
        }
        // A newest record with a broken transcript falls back to the next one.
        edit_record(&store, &newer.id, |value| {
            set_field(value, "messages", 5.into());
        });
        edit_record(&store, &older.id, |value| {
            set_field(value, "messages", Value::Array(vec![]));
        });
        match store.latest(workspace.path()) {
            Some(session) => assert_eq!(session.id, older.id),
            None => panic!("missing fallback session"),
        }
        assert!(store.latest(home.path()).is_none());
    }

    #[test]
    fn scan_migrates_old_records_and_keeps_unversioned_ones_in_place() {
        let home = temp_dir();
        let workspace = temp_dir();
        let store = SessionStore::new(home.path());
        let legacy = create_session(&store, workspace.path());
        let other = create_session(&store, home.path());
        edit_record(&store, &legacy.id, downgrade_to_v1);
        assert!(fs::write(store.dir().join("unversioned.json"), "{}").is_ok());
        let scan = store.scan(Some(workspace.path()));
        assert_eq!(scan.len(), 2);
        let migrated = scan.iter().find_map(|entry| match entry {
            SessionScanEntry::Session(session) => Some(session),
            _ => None,
        });
        match migrated {
            Some(session) => {
                assert_eq!(session.id, legacy.id);
                assert_eq!(session.version, 3);
                assert_eq!(session.model_history, vec!["openai/test".to_string()]);
            }
            None => panic!("missing migrated session"),
        }
        assert!(scan.iter().any(|entry| matches!(
            entry,
            SessionScanEntry::Quarantined { id, .. } if id == "unversioned"
        )));
        // Valid JSON with an unsupported shape is reported, not moved.
        assert!(store.dir().join("unversioned.json").exists());
        assert!(!scan.iter().any(|entry| matches!(
            entry,
            SessionScanEntry::Session(session) if session.id == other.id
        )));
    }

    #[test]
    fn user_home_dir_is_not_empty() {
        assert!(!user_home_dir().as_os_str().is_empty());
    }
}
