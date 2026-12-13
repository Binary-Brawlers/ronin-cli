use crate::{
    client::{ApiError, ClientIdentity, HeaderProvider},
    storage::*,
};
use async_trait::async_trait;
use chrono::Utc;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct CredentialManager {
    api: String,
    home: PathBuf,
    http: Client,
    refresh: Arc<Mutex<()>>,
}
/// Auth requests are small JSON calls; bound them so a dead network fails fast.
const AUTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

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
        }
    }

    /// Signs out. Local and OS-vault credentials are always cleared, even when
    /// the network is down; revoking the server session is best effort and a
    /// failure is reported only after the local sign-out has happened.
    pub async fn logout(&self) -> Result<(), ApiError> {
        let creds = load_credentials_for(&self.home, &self.api);
        let mut remote_result = Ok(());
        if creds.access_token.is_some() {
            remote_result = match self.headers().await {
                Ok(headers) => {
                    match self
                        .post::<serde_json::Value>("/auth/logout", None::<&()>, headers)
                        .await
                    {
                        Ok(_) => Ok(()),
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };
        }
        clear_credentials_for(&self.home, &self.api);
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
    }
    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: Option<&impl Serialize>,
        headers: HashMap<String, String>,
    ) -> Result<T, ApiError> {
        let mut b = self
            .http
            .post(format!("{}{path}", self.api))
            .header("content-type", "application/json");
        for (k, v) in headers {
            b = b.header(k, v)
        }
        if let Some(v) = body {
            b = b.json(v)
        }
        let r = b.send().await.map_err(|e| ApiError {
            status: 0,
            code: "network_error".into(),
            message: e.to_string(),
        })?;
        let status = r.status();
        if !status.is_success() {
            let v = r.json::<serde_json::Value>().await.unwrap_or_default();
            return Err(ApiError {
                status: status.as_u16(),
                code: v
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("auth_error")
                    .into(),
                message: v
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Authentication failed")
                    .into(),
            });
        }
        r.json().await.map_err(|e| ApiError {
            status: 0,
            code: "invalid_response".into(),
            message: e.to_string(),
        })
    }
}
#[async_trait]
impl HeaderProvider for CredentialManager {
    async fn headers(&self) -> Result<HashMap<String, String>, ApiError> {
        let creds = load_credentials_for(&self.home, &self.api);
        if !needs_refresh(&creds, Utc::now().timestamp()) {
            return Ok(auth_headers(&creds));
        }
        let _guard = self.refresh.lock().await;
        // Another task may have refreshed (and rotated the refresh token) while
        // we waited, so everything below uses the reloaded credentials.
        let creds = load_credentials_for(&self.home, &self.api);
        if !needs_refresh(&creds, Utc::now().timestamp()) {
            return Ok(auth_headers(&creds));
        }
        let refresh_token = match creds.refresh_token.as_deref() {
            Some(token) => token.to_string(),
            None => return Ok(auth_headers(&creds)),
        };
        #[derive(Serialize)]
        struct Body<'a> {
            #[serde(rename = "refreshToken")]
            refresh_token: &'a str,
        }
        let tokens: TokenResponse = match self
            .post(
                "/auth/refresh",
                Some(&Body {
                    refresh_token: &refresh_token,
                }),
                HashMap::new(),
            )
            .await
        {
            Ok(tokens) => tokens,
            Err(error) => return Err(error),
        };
        let refreshed = credentials(&tokens);
        if let Err(error) = save_credentials_for(&self.home, &self.api, &refreshed) {
            return Err(io_error(error));
        }
        Ok(auth_headers(&refreshed))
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
#[derive(Debug, Deserialize)]
struct User {
    email: String,
    first_name: Option<String>,
    last_name: Option<String>,
    profile_picture_url: Option<String>,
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
    home: PathBuf,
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
            interval: self.device.interval.unwrap_or(5),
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
        let mut interval = Duration::from_secs(self.device.interval.unwrap_or(5));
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
                    HashMap::new(),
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
        let mut headers = HashMap::new();
        headers.insert(
            "authorization".into(),
            format!("Bearer {}", tokens.access_token),
        );
        headers.extend(self.identity.headers());
        let name = [
            tokens.user.first_name.as_deref(),
            tokens.user.last_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        let body = serde_json::json!({
            "email": tokens.user.email,
            "name": if name.is_empty() { None } else { Some(name) },
            "avatarUrl": tokens.user.profile_picture_url
        });
        let _: serde_json::Value = self
            .manager
            .post("/auth/session", Some(&body), headers)
            .await?;
        save_credentials_for(&self.home, &self.manager.api, &creds).map_err(io_error)?;
        Ok(())
    }
}

pub async fn begin_device_login(
    api: &str,
    home: &std::path::Path,
    identity: ClientIdentity,
) -> Result<DeviceAuthorization, ApiError> {
    let manager = CredentialManager::new(api, home);
    let device = manager
        .post("/auth/device", None::<&()>, HashMap::new())
        .await?;
    Ok(DeviceAuthorization {
        manager,
        home: home.to_path_buf(),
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
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            let body = serde_json::json!({
                "device_code": "private-device-code",
                "user_code": "RONIN-42",
                "verification_uri": "https://api.workos.com/device",
                "verification_uri_complete": "https://api.workos.com/device?code=RONIN-42",
                "expires_in": 600,
                "interval": 3
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            ).unwrap();
        });
        let home = tempfile::tempdir().unwrap();
        let login = begin_device_login(
            &format!("http://{address}"),
            home.path(),
            ClientIdentity::desktop("test"),
        )
        .await
        .unwrap();
        let info = login.info();
        assert_eq!(info.user_code, "RONIN-42");
        assert_eq!(info.interval, 3);
        assert!(!serde_json::to_string(&info)
            .unwrap()
            .contains("private-device-code"));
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
    }
}
