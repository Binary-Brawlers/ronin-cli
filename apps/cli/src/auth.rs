use crate::{
    client::{ApiError, ClientIdentity, HeaderProvider},
    storage::*,
};
use async_trait::async_trait;
use chrono::Utc;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::Duration,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct CredentialManager {
    api: String,
    home: PathBuf,
    http: Client,
    refresh: Arc<Mutex<()>>,
    /// Usable credentials last loaded or saved by this manager, so steady-state
    /// requests skip the credential file and OS keychain. A std lock (never
    /// held across an await) lets the synchronous `clear_local_credentials`
    /// invalidate it reliably.
    cache: Arc<RwLock<Option<Credentials>>>,
}
/// Auth requests are small JSON calls; bound them so a dead network fails fast.
const AUTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Device-flow poll interval when the server does not specify one.
const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;

impl CredentialManager {
    pub fn new(api: impl Into<String>, home: impl Into<PathBuf>) -> Self {
        let api: String = api.into();
        let http = match Client::builder()
            .connect_timeout(AUTH_CONNECT_TIMEOUT)
            .timeout(AUTH_REQUEST_TIMEOUT)
            .build()
        {
            Ok(client) => client,
            Err(_) => Client::new(),
        };
        Self {
            api: api.trim_end_matches('/').to_string(),
            home: home.into(),
            http,
            refresh: Arc::new(Mutex::new(())),
            cache: Arc::new(RwLock::new(None)),
        }
    }

    /// Signs out. Local and OS-vault credentials are always cleared, even when
    /// the network is down; revoking the server session is best effort and a
    /// failure is reported only after the local sign-out has happened.
    pub async fn logout(&self) -> Result<(), ApiError> {
        let creds = self.load_stored().await;
        let mut remote_result = Ok(());
        if creds.access_token.is_some() {
            // Only an expiring token needs the refresh path; otherwise the
            // credentials just loaded already carry the bearer token.
            let headers = if needs_refresh(&creds, Utc::now().timestamp()) {
                self.headers().await
            } else {
                Ok(auth_headers(&creds))
            };
            remote_result = match headers {
                Ok(headers) => {
                    match self
                        .post::<Value>("/auth/logout", None::<&()>, Some(&headers))
                        .await
                    {
                        Ok(_) => Ok(()),
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };
        }
        self.clear_stored().await;
        match remote_result {
            Ok(()) => Ok(()),
            Err(error) => Err(ApiError {
                status: error.status,
                code: "remote_logout_failed".into(),
                message: format!(
                    "Signed out locally, but the server session could not be revoked: {}",
                    error.message
                ),
            }),
        }
    }
    pub fn clear_local_credentials(&self) {
        clear_credentials_for(&self.home, &self.api);
        *write_cache(&self.cache) = None;
    }

    /// Loads stored credentials on the blocking pool, since storage may hit the
    /// filesystem and OS keychain. A panicked load reads as signed out.
    async fn load_stored(&self) -> Credentials {
        let home = self.home.clone();
        let api = self.api.clone();
        match tokio::task::spawn_blocking(move || load_credentials_for(&home, &api)).await {
            Ok(creds) => creds,
            Err(_) => Credentials::default(),
        }
    }

    /// Saves credentials on the blocking pool and caches them once persisted.
    async fn store(&self, creds: Credentials) -> Result<(), ApiError> {
        let home = self.home.clone();
        let api = self.api.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let result = save_credentials_for(&home, &api, &creds);
            (result, creds)
        })
        .await;
        match saved {
            Ok((Ok(()), creds)) => {
                self.remember(creds);
                Ok(())
            }
            Ok((Err(error), _)) => Err(io_error(error)),
            Err(error) => Err(io_error(std::io::Error::other(error.to_string()))),
        }
    }

    /// Clears stored credentials (file and OS vault) and the in-memory cache.
    async fn clear_stored(&self) {
        let home = self.home.clone();
        let api = self.api.clone();
        if tokio::task::spawn_blocking(move || clear_credentials_for(&home, &api))
            .await
            .is_err()
        {
            // The blocking task panicked; retry inline so sign-out still happens.
            clear_credentials_for(&self.home, &self.api);
        }
        *write_cache(&self.cache) = None;
    }

    /// Caches `creds` if they identify a user; otherwise drops any cached value.
    fn remember(&self, creds: Credentials) {
        let has_identity = creds.access_token.is_some() || creds.dev_user_id.is_some();
        *write_cache(&self.cache) = if has_identity { Some(creds) } else { None };
    }

    /// Headers from cached credentials that need no refresh as of `now`.
    fn cached_headers(&self, now: i64) -> Option<HashMap<String, String>> {
        match read_cache(&self.cache).as_ref() {
            Some(creds) if !needs_refresh(creds, now) => Some(auth_headers(creds)),
            _ => None,
        }
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: Option<&impl Serialize>,
        headers: Option<&HashMap<String, String>>,
    ) -> Result<T, ApiError> {
        let mut request = self
            .http
            .post(format!("{}{path}", self.api))
            .header("content-type", "application/json");
        if let Some(headers) = headers {
            for (name, value) in headers {
                request = request.header(name, value);
            }
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                return Err(ApiError {
                    status: 0,
                    code: "network_error".into(),
                    message: error.to_string(),
                })
            }
        };
        let status = response.status();
        if !status.is_success() {
            let error_body = match response.json::<Value>().await {
                Ok(value) => value,
                Err(_) => Value::Null,
            };
            let field =
                |key: &str, fallback: &str| match error_body.get(key).and_then(Value::as_str) {
                    Some(text) => text.to_string(),
                    None => fallback.to_string(),
                };
            return Err(ApiError {
                status: status.as_u16(),
                code: field("code", "auth_error"),
                message: field("message", "Authentication failed"),
            });
        }
        match response.json().await {
            Ok(value) => Ok(value),
            Err(error) => Err(ApiError {
                status: 0,
                code: "invalid_response".into(),
                message: error.to_string(),
            }),
        }
    }
}

/// Locks the credential cache for reading; a poisoned lock still holds a
/// whole `Option`, so its value is safe to use.
fn read_cache(cache: &RwLock<Option<Credentials>>) -> RwLockReadGuard<'_, Option<Credentials>> {
    match cache.read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn write_cache(cache: &RwLock<Option<Credentials>>) -> RwLockWriteGuard<'_, Option<Credentials>> {
    match cache.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[async_trait]
impl HeaderProvider for CredentialManager {
    async fn headers(&self) -> Result<HashMap<String, String>, ApiError> {
        if let Some(headers) = self.cached_headers(Utc::now().timestamp()) {
            return Ok(headers);
        }
        let creds = self.load_stored().await;
        if !needs_refresh(&creds, Utc::now().timestamp()) {
            let headers = auth_headers(&creds);
            self.remember(creds);
            return Ok(headers);
        }
        let _guard = self.refresh.lock().await;
        // Another task or process may have refreshed (and rotated the refresh
        // token) while we waited, so everything below uses reloaded credentials.
        let creds = self.load_stored().await;
        if !needs_refresh(&creds, Utc::now().timestamp()) {
            let headers = auth_headers(&creds);
            self.remember(creds);
            return Ok(headers);
        }
        let refresh_token = match creds.refresh_token.as_deref() {
            Some(token) => token,
            None => return Ok(auth_headers(&creds)),
        };
        #[derive(Serialize)]
        struct Body<'a> {
            #[serde(rename = "refreshToken")]
            refresh_token: &'a str,
        }
        let tokens: TokenResponse = match self
            .post("/auth/refresh", Some(&Body { refresh_token }), None)
            .await
        {
            Ok(tokens) => tokens,
            Err(error) => return Err(error),
        };
        let refreshed = credentials(&tokens);
        let headers = auth_headers(&refreshed);
        match self.store(refreshed).await {
            Ok(()) => Ok(headers),
            Err(error) => Err(error),
        }
    }
}

/// Whether OAuth credentials expire within the next minute and can be refreshed.
fn needs_refresh(creds: &Credentials, now: i64) -> bool {
    let (Some(access), Some(_)) = (&creds.access_token, &creds.refresh_token) else {
        return false;
    };
    let expiry = match creds.expires_at {
        Some(expiry) => Some(expiry),
        None => access_token_expiry(access),
    };
    expiry.is_some_and(|expiry| expiry <= now + 60)
}

#[derive(Debug, Clone, Deserialize)]
struct Device {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    interval: Option<u64>,
}

impl Device {
    fn poll_interval_secs(&self) -> u64 {
        match self.interval {
            Some(seconds) => seconds,
            None => DEFAULT_POLL_INTERVAL_SECS,
        }
    }
}

#[derive(Debug, Deserialize)]
struct User {
    email: String,
    first_name: Option<String>,
    last_name: Option<String>,
    profile_picture_url: Option<String>,
}

impl User {
    /// "First Last", whichever parts exist, or `None` when blank.
    fn display_name(&self) -> Option<String> {
        let name = match (self.first_name.as_deref(), self.last_name.as_deref()) {
            (Some(first), Some(last)) => format!("{first} {last}"),
            (Some(only), None) | (None, Some(only)) => only.to_string(),
            (None, None) => return None,
        };
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    /// Lifetime in seconds; used when the access token is opaque (not a JWT).
    #[serde(default)]
    expires_in: Option<i64>,
    user: User,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuthorizationInfo {
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub user_code: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub struct DeviceAuthorization {
    manager: CredentialManager,
    device: Device,
    identity: ClientIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAuthorizationState {
    Polling,
    SlowDown,
}

impl DeviceAuthorization {
    pub fn info(&self) -> DeviceAuthorizationInfo {
        DeviceAuthorizationInfo {
            verification_uri: self.device.verification_uri.clone(),
            verification_uri_complete: self.device.verification_uri_complete.clone(),
            user_code: self.device.user_code.clone(),
            expires_in: self.device.expires_in,
            interval: self.device.poll_interval_secs(),
        }
    }

    pub async fn complete(self, cancel: CancellationToken) -> Result<(), ApiError> {
        self.complete_with(cancel, |_| {}).await
    }

    pub async fn complete_with(
        self,
        cancel: CancellationToken,
        mut on_state: impl FnMut(DeviceAuthorizationState) + Send,
    ) -> Result<(), ApiError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(self.device.expires_in);
        let mut interval = Duration::from_secs(self.device.poll_interval_secs());
        let tokens = loop {
            tokio::select! {
                _ = cancel.cancelled() => return Err(ApiError { status: 0, code: "aborted".into(), message: "Login cancelled".into() }),
                _ = tokio::time::sleep(interval) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ApiError {
                    status: 400,
                    code: "expired_token".into(),
                    message: "The device authorization expired".into(),
                });
            }
            #[derive(Serialize)]
            struct Body<'a> {
                #[serde(rename = "deviceCode")]
                device_code: &'a str,
            }
            on_state(DeviceAuthorizationState::Polling);
            match self
                .manager
                .post::<TokenResponse>(
                    "/auth/device/token",
                    Some(&Body {
                        device_code: &self.device.device_code,
                    }),
                    None,
                )
                .await
            {
                Ok(value) => break value,
                Err(error) if error.code == "authorization_pending" => continue,
                Err(error) if error.code == "slow_down" => {
                    on_state(DeviceAuthorizationState::SlowDown);
                    interval += Duration::from_secs(5);
                    continue;
                }
                Err(error) => return Err(error),
            }
        };
        let creds = credentials(&tokens);
        let mut headers = auth_headers(&creds);
        headers.extend(self.identity.headers());
        let body = serde_json::json!({
            "email": tokens.user.email,
            "name": tokens.user.display_name(),
            "avatarUrl": tokens.user.profile_picture_url
        });
        if let Err(error) = self
            .manager
            .post::<Value>("/auth/session", Some(&body), Some(&headers))
            .await
        {
            return Err(error);
        }
        self.manager.store(creds).await
    }
}

pub async fn begin_device_login(
    api: &str,
    home: &std::path::Path,
    identity: ClientIdentity,
) -> Result<DeviceAuthorization, ApiError> {
    let manager = CredentialManager::new(api, home);
    let device = match manager.post("/auth/device", None::<&()>, None).await {
        Ok(device) => device,
        Err(error) => return Err(error),
    };
    Ok(DeviceAuthorization {
        manager,
        device,
        identity,
    })
}
fn credentials(t: &TokenResponse) -> Credentials {
    let expires_at = match access_token_expiry(&t.access_token) {
        Some(expiry) => Some(expiry),
        None => t
            .expires_in
            .map(|seconds| Utc::now().timestamp().saturating_add(seconds)),
    };
    Credentials {
        access_token: Some(t.access_token.clone()),
        refresh_token: Some(t.refresh_token.clone()),
        expires_at,
        dev_user_id: None,
    }
}
fn auth_headers(c: &Credentials) -> HashMap<String, String> {
    let mut h = HashMap::new();
    if let Some(v) = &c.access_token {
        h.insert("authorization".into(), format!("Bearer {v}"));
    } else if let Some(v) = &c.dev_user_id {
        h.insert("x-user-id".into(), v.clone());
    }
    h
}
fn io_error(e: std::io::Error) -> ApiError {
    ApiError {
        status: 0,
        code: "credentials_io".into(),
        message: e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[tokio::test]
    async fn device_login_begin_returns_structured_progress() {
        let body = serde_json::json!({
            "device_code": "private-device-code",
            "user_code": "RONIN-42",
            "verification_uri": "https://api.workos.com/device",
            "verification_uri_complete": "https://api.workos.com/device?code=RONIN-42",
            "expires_in": 600,
            "interval": 3
        })
        .to_string();
        let (api, server) = serve_once(body);
        let home = temp_dir();
        let login =
            match begin_device_login(&api, home.path(), ClientIdentity::desktop("test")).await {
                Ok(login) => login,
                Err(error) => panic!("begin: {error}"),
            };
        let info = login.info();
        assert_eq!(info.user_code, "RONIN-42");
        assert_eq!(info.interval, 3);
        match serde_json::to_string(&info) {
            Ok(json) => assert!(!json.contains("private-device-code")),
            Err(error) => panic!("serialize: {error}"),
        }
        match server.join() {
            Ok(request) => assert!(request.starts_with("POST /auth/device "), "{request}"),
            Err(_) => panic!("server thread panicked"),
        }
    }

    #[test]
    fn display_name_joins_present_parts() {
        let user = |first: Option<&str>, last: Option<&str>| User {
            email: "dev@example.com".into(),
            first_name: first.map(String::from),
            last_name: last.map(String::from),
            profile_picture_url: None,
        };
        assert_eq!(
            user(Some("Ada"), Some("Lovelace"))
                .display_name()
                .as_deref(),
            Some("Ada Lovelace")
        );
        assert_eq!(
            user(None, Some("Lovelace")).display_name().as_deref(),
            Some("Lovelace")
        );
        assert_eq!(user(Some(""), None).display_name(), None);
        assert_eq!(user(None, None).display_name(), None);
    }

    fn temp_dir() -> tempfile::TempDir {
        match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        }
    }

    /// Reads one full HTTP request (headers plus `content-length` body).
    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            data.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&data).into_owned();
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end].lines().find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                });
                let length = match length {
                    Some(length) => length,
                    None => 0,
                };
                if data.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&data).into_owned()
    }

    /// Serves one JSON response and returns the base URL plus the raw request.
    fn serve_once(body: String) -> (String, std::thread::JoinHandle<String>) {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) => panic!("bind: {error}"),
        };
        let address = match listener.local_addr() {
            Ok(address) => address,
            Err(error) => panic!("address: {error}"),
        };
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) => panic!("accept: {error}"),
            };
            let request = read_request(&mut stream);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            request
        });
        (format!("http://{address}"), handle)
    }

    fn expiring(refresh_token: &str) -> Credentials {
        Credentials {
            access_token: Some("expired-access".into()),
            refresh_token: Some(refresh_token.into()),
            expires_at: Some(1),
            dev_user_id: None,
        }
    }

    fn dev_user(id: &str) -> Credentials {
        Credentials {
            dev_user_id: Some(id.into()),
            ..Credentials::default()
        }
    }

    async fn headers_of(manager: &CredentialManager) -> HashMap<String, String> {
        match manager.headers().await {
            Ok(headers) => headers,
            Err(error) => panic!("headers: {error}"),
        }
    }

    #[test]
    fn manager_strips_trailing_slashes_from_api_url() {
        let home = temp_dir();
        let manager = CredentialManager::new("https://api.example//", home.path());
        assert_eq!(manager.api, "https://api.example");
    }

    #[test]
    fn needs_refresh_only_for_expiring_refreshable_tokens() {
        let now = 1_000_000;
        assert!(needs_refresh(&expiring("r"), now));
        let fresh = Credentials {
            expires_at: Some(now + 3600),
            ..expiring("r")
        };
        assert!(!needs_refresh(&fresh, now));
        let no_refresh = Credentials {
            refresh_token: None,
            ..expiring("r")
        };
        assert!(!needs_refresh(&no_refresh, now));
        // Opaque token with no known expiry is never refreshed speculatively.
        let opaque = Credentials {
            expires_at: None,
            ..expiring("r")
        };
        assert!(!needs_refresh(&opaque, now));
    }

    #[tokio::test]
    async fn headers_are_served_from_cache_until_logout() {
        let home = temp_dir();
        let manager = CredentialManager::new("http://127.0.0.1:9", home.path());
        assert!(save_credentials_for(home.path(), &manager.api, &dev_user("first")).is_ok());
        let first = headers_of(&manager).await;
        assert_eq!(first.get("x-user-id").map(String::as_str), Some("first"));

        // Storage changes behind the manager's back are not re-read: the
        // second call is answered from memory.
        assert!(save_credentials_for(home.path(), &manager.api, &dev_user("second")).is_ok());
        assert_eq!(headers_of(&manager).await, first);

        // Dev identities have no server session, so logout stays local.
        assert!(manager.logout().await.is_ok());
        assert!(read_cache(&manager.cache).is_none());
        assert!(headers_of(&manager).await.is_empty());
        assert!(save_credentials_for(home.path(), &manager.api, &dev_user("third")).is_ok());
        assert_eq!(
            headers_of(&manager)
                .await
                .get("x-user-id")
                .map(String::as_str),
            Some("third")
        );
        manager.clear_local_credentials();
        assert!(read_cache(&manager.cache).is_none());
    }

    #[tokio::test]
    async fn refresh_uses_the_token_reloaded_under_the_lock_and_records_expires_in() {
        let home = temp_dir();
        let body = serde_json::json!({
            "access_token": "opaque-new-access",
            "refresh_token": "rotated-refresh",
            "expires_in": 3600,
            "user": {"email": "dev@example.com"}
        })
        .to_string();
        let (api, server) = serve_once(body);
        let manager = CredentialManager::new(format!("{api}/"), home.path());
        assert!(save_credentials_for(home.path(), &manager.api, &expiring("stale")).is_ok());

        let guard = manager.refresh.lock().await;
        let task_manager = manager.clone();
        let task = tokio::spawn(async move { task_manager.headers().await });
        // Let the task read the stale credentials and block on the lock.
        tokio::time::sleep(Duration::from_millis(100)).await;
        // A concurrent refresher rotates the refresh token while holding the lock.
        assert!(save_credentials_for(home.path(), &manager.api, &expiring("fresh")).is_ok());
        drop(guard);

        let headers = match task.await {
            Ok(Ok(headers)) => headers,
            Ok(Err(error)) => panic!("headers: {error}"),
            Err(error) => panic!("join: {error}"),
        };
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer opaque-new-access")
        );
        let request = match server.join() {
            Ok(request) => request,
            Err(_) => panic!("server thread panicked"),
        };
        assert!(request.starts_with("POST /auth/refresh "), "{request}");
        assert!(request.contains("\"refreshToken\":\"fresh\""), "{request}");
        let saved = load_credentials_for(home.path(), &manager.api);
        assert_eq!(saved.refresh_token.as_deref(), Some("rotated-refresh"));
        let now = Utc::now().timestamp();
        assert!(saved
            .expires_at
            .is_some_and(|expiry| expiry > now + 3500 && expiry <= now + 3600));
        // The refreshed token is cached, so the next call needs no reload.
        assert_eq!(headers_of(&manager).await, headers);
    }

    #[tokio::test]
    async fn logout_clears_local_credentials_when_offline() {
        let home = temp_dir();
        // Reserve a port, then close it so every request is refused.
        let address = match TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()) {
            Ok(address) => address,
            Err(error) => panic!("bind: {error}"),
        };
        let manager = CredentialManager::new(format!("http://{address}"), home.path());
        assert!(save_credentials_for(home.path(), &manager.api, &expiring("refresh")).is_ok());
        match manager.logout().await {
            Ok(()) => panic!("offline logout should report the failed remote revoke"),
            Err(error) => assert_eq!(error.code, "remote_logout_failed"),
        }
        let after = load_credentials_for(home.path(), &manager.api);
        assert!(after.access_token.is_none());
        assert!(after.refresh_token.is_none());
        assert!(read_cache(&manager.cache).is_none());
    }
}
