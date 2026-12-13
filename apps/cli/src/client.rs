use async_trait::async_trait;
use futures::{stream, StreamExt};
use reqwest::{Client, Response};
use ronin_agent_core::*;
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    config::PermissionMode,
    harness::{HarnessContext, HarnessRegistry},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct ClientIdentity {
    pub surface: String,
    pub version: String,
    pub platform: String,
    pub arch: String,
}

impl ClientIdentity {
    pub fn cli() -> Self {
        Self {
            surface: "cli".into(),
            version: VERSION.into(),
            platform: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        }
    }

    pub fn desktop(version: impl Into<String>) -> Self {
        Self {
            surface: "desktop".into(),
            version: version.into(),
            platform: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        }
    }
}

impl ClientIdentity {
    pub(crate) fn headers(&self) -> HashMap<String, String> {
        let mut headers = HashMap::from([
            ("x-ronin-client-surface".into(), self.surface.clone()),
            ("x-ronin-client-version".into(), self.version.clone()),
            ("x-ronin-client-platform".into(), self.platform.clone()),
            ("x-ronin-client-arch".into(), self.arch.clone()),
        ]);
        if self.surface == "cli" {
            headers.extend([
                ("x-ronin-cli-version".into(), self.version.clone()),
                ("x-ronin-cli-platform".into(), self.platform.clone()),
                ("x-ronin-cli-arch".into(), self.arch.clone()),
            ]);
        }
        headers
    }
}

#[derive(Debug, Error, Clone)]
#[error("API error ({code}): {message}")]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}
#[derive(Debug, Deserialize)]
struct ErrorBody {
    code: Option<String>,
    message: Option<serde_json::Value>,
}

/// Metadata/JSON calls: fail fast on dead networks, bound slow responses.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// SSE streams have no total timeout (generations can run for a long time);
/// a socket that stays silent this long is treated as stalled and reconnected.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MODEL_CACHE_TTL: Duration = Duration::from_secs(60);

type ModelCache = Arc<tokio::sync::RwLock<Option<(Instant, Vec<ModelSummary>)>>>;

#[derive(Clone)]
pub struct RoninApiClient {
    base: String,
    http: Client,
    stream_http: Client,
    headers: Arc<dyn HeaderProvider>,
    identity: ClientIdentity,
    harnesses: Option<Arc<HarnessRegistry>>,
    harness_context: Option<HarnessContext>,
    hosted_enabled: bool,
    models_cache: ModelCache,
}
#[async_trait]
pub trait HeaderProvider: Send + Sync {
    async fn headers(&self) -> Result<HashMap<String, String>, ApiError>;
}

fn build_client(builder: reqwest::ClientBuilder) -> Client {
    match builder.build() {
        Ok(client) => client,
        Err(_) => Client::new(),
    }
}

impl RoninApiClient {
    pub fn new(base: impl Into<String>, headers: Arc<dyn HeaderProvider>) -> Self {
        Self::new_with_identity(base, headers, ClientIdentity::cli())
    }
    pub fn new_with_identity(
        base: impl Into<String>,
        headers: Arc<dyn HeaderProvider>,
        identity: ClientIdentity,
    ) -> Self {
        Self {
            base: base.into().trim_end_matches('/').into(),
            http: build_client(
                Client::builder()
                    .connect_timeout(CONNECT_TIMEOUT)
                    .timeout(REQUEST_TIMEOUT),
            ),
            stream_http: build_client(
                Client::builder()
                    .connect_timeout(CONNECT_TIMEOUT)
                    .read_timeout(STREAM_IDLE_TIMEOUT),
            ),
            headers,
            identity,
            harnesses: None,
            harness_context: None,
            hosted_enabled: true,
            models_cache: ModelCache::default(),
        }
    }
    pub fn with_harnesses(mut self, harnesses: Arc<HarnessRegistry>) -> Self {
        self.harnesses = Some(harnesses);
        self.models_cache = ModelCache::default();
        self
    }
    pub fn with_hosted_enabled(mut self, enabled: bool) -> Self {
        self.hosted_enabled = enabled;
        self.models_cache = ModelCache::default();
        self
    }
    /// Sets the registry-wide harness context. Prefer [`Self::with_harness_context`],
    /// which cannot race with other requests.
    pub fn configure_harness(&self, cwd: &Path, permission_mode: PermissionMode) {
        if let Some(harnesses) = &self.harnesses {
            harnesses.configure(cwd, permission_mode);
        }
    }
    /// Returns a client whose native harness runs use `cwd` and
    /// `permission_mode`, without touching state shared with other clients.
    pub fn with_harness_context(&self, cwd: &Path, permission_mode: PermissionMode) -> Self {
        let mut client = self.clone();
        client.harness_context = Some(HarnessContext::new(cwd, permission_mode));
        client
    }
    /// Forgets the native harness sessions linked to a Ronin session.
    pub fn clear_native_sessions(&self, ronin_session_id: &str) {
        if let Some(harnesses) = &self.harnesses {
            harnesses.clear_native_sessions(ronin_session_id);
        }
    }
    async fn apply(&self, b: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder, ApiError> {
        let mut b = b;
        for (k, v) in self.identity.headers() {
            b = b.header(k, v)
        }
        for (k, v) in self.headers.headers().await? {
            b = b.header(k, v)
        }
        Ok(b)
    }
    async fn json<T: DeserializeOwned>(
        &self,
        path: &str,
        method: reqwest::Method,
        body: Option<&impl serde::Serialize>,
    ) -> Result<T, ApiError> {
        let mut b = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("content-type", "application/json");
        if let Some(v) = body {
            b = b.json(v)
        }
        let response = self.apply(b).await?.send().await.map_err(network)?;
        decode(response).await
    }
    pub async fn health(&self) -> bool {
        match self
            .apply(self.http.get(format!("{}/health", self.base)))
            .await
        {
            Ok(v) => v.send().await.is_ok_and(|r| r.status().is_success()),
            Err(_) => false,
        }
    }
    /// Lists hosted and local-harness models, served from a short-lived cache
    /// so every turn does not re-probe local binaries and the API.
    pub async fn models(&self) -> Result<Vec<ModelSummary>, ApiError> {
        if let Some((fetched_at, models)) = self.models_cache.read().await.as_ref() {
            if fetched_at.elapsed() < MODEL_CACHE_TTL {
                return Ok(models.clone());
            }
        }
        self.refresh_models().await
    }

    /// Fetches the model catalog now, bypassing and then updating the cache.
    pub async fn refresh_models(&self) -> Result<Vec<ModelSummary>, ApiError> {
        let result = self.fetch_models().await;
        if let Ok(models) = &result {
            *self.models_cache.write().await = Some((Instant::now(), models.clone()));
        }
        result
    }

    async fn fetch_models(&self) -> Result<Vec<ModelSummary>, ApiError> {
        let external = async {
            match &self.harnesses {
                Some(harnesses) => harnesses.models().await,
                None => vec![],
            }
        };
        if !self.hosted_enabled {
            let external = external.await;
            if external.is_empty() {
                return Err(ApiError {
                    status: 401,
                    code: "credentials_missing".into(),
                    message: "Log in to Ronin or authenticate a local provider.".into(),
                });
            }
            return Ok(external);
        }
        let hosted = self.json::<Vec<ModelSummary>>("/models", reqwest::Method::GET, None::<&()>);
        let (hosted, external) = tokio::join!(hosted, external);
        match hosted {
            Ok(mut models) => {
                models.extend(external);
                Ok(models)
            }
            Err(_) if !external.is_empty() => Ok(external),
            Err(error) => Err(error),
        }
    }
    pub async fn balance(&self) -> Result<BalanceSummary, ApiError> {
        self.json("/credits/balance", reqwest::Method::GET, None::<&()>)
            .await
    }

    pub async fn compatibility(&self) -> Result<(), ApiError> {
        let _: serde_json::Value = self
            .json("/agent/compatibility", reqwest::Method::GET, None::<&()>)
            .await?;
        Ok(())
    }
    pub async fn upsert_agent_session(
        &self,
        metadata: &AgentSessionMetadata,
    ) -> Result<AgentSessionRecord, ApiError> {
        self.json("/agent/sessions", reqwest::Method::POST, Some(metadata))
            .await
    }
    pub async fn agent_sessions(
        &self,
        limit: u8,
        before: Option<&str>,
    ) -> Result<AgentSessionList, ApiError> {
        let mut path = format!("/agent/sessions?limit={}", limit.clamp(1, 100));
        if let Some(before) = before {
            path.push_str("&before=");
            path.push_str(&urlencoding::encode(before));
        }
        self.json(&path, reqwest::Method::GET, None::<&()>).await
    }
    pub async fn delete_agent_session(&self, session_id: &str) -> Result<(), ApiError> {
        let _: serde_json::Value = self
            .json(
                &format!("/agent/sessions/{}", urlencoding::encode(session_id)),
                reqwest::Method::DELETE,
                None::<&()>,
            )
            .await?;
        Ok(())
    }
    async fn stream(
        &self,
        id: String,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        let (client_id, client, cancel) = (id.clone(), self.clone(), cancel.clone());
        let (rx_tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            let mut last = "0".to_string();
            // Every await below races the cancellation token so a stop request
            // ends the stream immediately, even mid-connect or mid-backoff.
            for attempt in 0..5 {
                let backoff = Duration::from_millis(500 * 2u64.pow(attempt));
                let url = format!(
                    "{}/generations/{}/stream?lastEventId={}",
                    client.base,
                    client_id,
                    urlencoding::encode(&last)
                );
                let builder = tokio::select! {
                    _ = cancel.cancelled() => return,
                    builder = client.apply(
                        client.stream_http.get(url).header("accept", "text/event-stream"),
                    ) => builder,
                };
                let builder = match builder {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = rx_tx.send(Err(loop_error(e))).await;
                        return;
                    }
                };
                let response = tokio::select! {
                    _ = cancel.cancelled() => return,
                    response = builder.send() => response,
                };
                let response = match response {
                    Ok(v) => v,
                    Err(_) => {
                        tokio::select! {
                            _ = cancel.cancelled() => return,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        continue;
                    }
                };
                if !response.status().is_success() {
                    let error = response_error(response).await;
                    let _ = rx_tx.send(Err(loop_error(error))).await;
                    return;
                }
                let mut chunks = response.bytes_stream();
                let mut decoder = SseDecoder::default();
                loop {
                    let chunk = tokio::select! {
                        _ = cancel.cancelled() => return,
                        chunk = chunks.next() => chunk,
                    };
                    let bytes = match chunk {
                        Some(Ok(v)) => v,
                        // Stream ended or stalled past the idle timeout: reconnect.
                        Some(Err(_)) | None => break,
                    };
                    for frame in decoder.push(&bytes) {
                        if let Some(id) = frame.id {
                            last = id;
                        }
                        let Some(data) = frame.data else {
                            continue;
                        };
                        let Ok(event) = serde_json::from_str::<GenerationStreamEvent>(&data) else {
                            continue;
                        };
                        let terminal = matches!(
                            event,
                            GenerationStreamEvent::Done { .. }
                                | GenerationStreamEvent::Error { .. }
                        );
                        if rx_tx.send(Ok(event)).await.is_err() || terminal {
                            return;
                        }
                    }
                }
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
            }
            let _ = rx_tx
                .send(Err(AgentLoopError::new(
                    "stream_disconnected",
                    "Lost the generation stream and could not reconnect",
                    true,
                )))
                .await;
        });
        Ok(CompletionStream {
            generation_id: id,
            events: Box::pin(stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|v| (v, rx))
            })),
        })
    }
}

#[async_trait]
impl CompletionClient for RoninApiClient {
    async fn create_completion(
        &self,
        request: AgentCompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        if HarnessRegistry::handles_model(&request.model) {
            return match &self.harnesses {
                Some(harnesses) => {
                    harnesses
                        .create_completion_with_context(
                            request,
                            cancel,
                            self.harness_context.as_ref(),
                        )
                        .await
                }
                None => Err(AgentLoopError::new(
                    "harnesses_unavailable",
                    "Native harness support is not configured",
                    false,
                )),
            };
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Created {
            generation_id: String,
        }
        let value: Created = match self
            .json("/agent/completions", reqwest::Method::POST, Some(&request))
            .await
        {
            Ok(value) => value,
            Err(error) => return Err(loop_error(error)),
        };
        self.stream(value.generation_id, cancel).await
    }
    async fn resume_completion(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        self.stream(id.into(), cancel).await
    }
    async fn stop_generation(&self, id: &str) -> Result<(), AgentLoopError> {
        if let Some(harnesses) = &self.harnesses {
            if harnesses.cancel_generation(id) {
                return Ok(());
            }
        }
        let _: serde_json::Value = self
            .json(
                &format!("/generations/{id}/stop"),
                reqwest::Method::POST,
                None::<&()>,
            )
            .await
            .map_err(loop_error)?;
        Ok(())
    }
}

async fn decode<T: DeserializeOwned>(r: Response) -> Result<T, ApiError> {
    if !r.status().is_success() {
        return Err(response_error(r).await);
    }
    let body = r.bytes().await.map_err(network)?;
    serde_json::from_slice(&body).map_err(|e| ApiError {
        status: 0,
        code: "invalid_response".into(),
        message: e.to_string(),
    })
}
async fn response_error(r: Response) -> ApiError {
    let status = r.status();
    let fallback = status
        .canonical_reason()
        .unwrap_or("HTTP error")
        .to_string();
    let body = r.json::<ErrorBody>().await.ok();
    let message = body
        .as_ref()
        .and_then(|b| b.message.as_ref())
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string())
        })
        .unwrap_or(fallback);
    ApiError {
        status: status.as_u16(),
        code: body
            .and_then(|b| b.code)
            .unwrap_or_else(|| format!("http_{}", status.as_u16())),
        message,
    }
}
fn network(e: reqwest::Error) -> ApiError {
    ApiError {
        status: 0,
        code: "network_error".into(),
        message: e.to_string(),
    }
}
fn loop_error(e: ApiError) -> AgentLoopError {
    AgentLoopError::new(e.code, e.message, e.status == 0 || e.status >= 500)
}

pub struct StaticHeaders(pub HashMap<String, String>);
#[async_trait]
impl HeaderProvider for StaticHeaders {
    async fn headers(&self) -> Result<HashMap<String, String>, ApiError> {
        Ok(self.0.clone())
    }
}

/// One server-sent event: its `id:` (if any) and joined `data:` lines (if any).
#[derive(Debug, Default, PartialEq, Eq)]
struct SseFrame {
    id: Option<String>,
    data: Option<String>,
}

/// Incremental SSE decoder over raw bytes. Frames are split on the first blank
/// line (`\n\n` or `\r\n\r\n`) and only complete frames are decoded as UTF-8,
/// so multi-byte characters split across network chunks stay intact.
#[derive(Debug, Default)]
struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    fn push(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        while let Some((end, separator_len)) = frame_boundary(&self.buffer) {
            let frame = self.buffer[..end].to_vec();
            self.buffer.drain(..end + separator_len);
            frames.push(parse_sse_frame(&String::from_utf8_lossy(&frame)));
        }
        frames
    }
}

/// Position and length of the earliest frame separator in `buffer`.
fn frame_boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    let find = |needle: &[u8]| {
        buffer
            .windows(needle.len())
            .position(|window| window == needle)
    };
    match (find(b"\n\n"), find(b"\r\n\r\n")) {
        (Some(lf), Some(crlf)) if crlf < lf => Some((crlf, 4)),
        (Some(lf), _) => Some((lf, 2)),
        (None, Some(crlf)) => Some((crlf, 4)),
        (None, None) => None,
    }
}

/// Per the SSE spec, a single leading space after the field colon is dropped.
fn sse_field_value(value: &str) -> &str {
    match value.strip_prefix(' ') {
        Some(rest) => rest,
        None => value,
    }
}

fn parse_sse_frame(frame: &str) -> SseFrame {
    let mut parsed = SseFrame::default();
    for line in frame.split('\n') {
        let line = match line.strip_suffix('\r') {
            Some(line) => line,
            None => line,
        };
        if let Some(value) = line.strip_prefix("id:") {
            parsed.id = Some(sse_field_value(value).to_string());
        } else if let Some(value) = line.strip_prefix("data:") {
            let value = sse_field_value(value);
            match parsed.data.as_mut() {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => parsed.data = Some(value.to_string()),
            }
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn decode_all(decoder: &mut SseDecoder, chunks: &[&[u8]]) -> Vec<SseFrame> {
        chunks
            .iter()
            .flat_map(|chunk| decoder.push(chunk))
            .collect()
    }

    #[test]
    fn utf8_split_across_chunks_is_decoded_intact() {
        let event = "data: {\"text\":\"héllo 🚀\"}\n\n".as_bytes();
        // Split inside both the two-byte 'é' and the four-byte rocket.
        let e_split = match event.iter().position(|byte| *byte == 0xC3) {
            Some(index) => index + 1,
            None => panic!("missing é"),
        };
        let rocket_split = match event.iter().position(|byte| *byte == 0xF0) {
            Some(index) => index + 2,
            None => panic!("missing rocket"),
        };
        let mut decoder = SseDecoder::default();
        let frames = decode_all(
            &mut decoder,
            &[
                &event[..e_split],
                &event[e_split..rocket_split],
                &event[rocket_split..],
            ],
        );
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames.first().and_then(|frame| frame.data.as_deref()),
            Some("{\"text\":\"héllo 🚀\"}")
        );
    }

    #[test]
    fn frames_split_on_the_earliest_separator_of_either_kind() {
        let mut decoder = SseDecoder::default();
        let frames = decoder.push(b"id: 1\r\ndata: a\r\n\r\nid: 2\ndata: b\n\ndata: partial");
        assert_eq!(
            frames,
            vec![
                SseFrame {
                    id: Some("1".into()),
                    data: Some("a".into())
                },
                SseFrame {
                    id: Some("2".into()),
                    data: Some("b".into())
                },
            ]
        );
        assert_eq!(decoder.push(b"\n\n").len(), 1);
    }

    #[test]
    fn only_one_leading_space_is_stripped_and_data_lines_join() {
        let frame = parse_sse_frame("data:  indented\ndata:no-space\ndata: \n: comment");
        assert_eq!(frame.data.as_deref(), Some(" indented\nno-space\n"));
        assert_eq!(frame.id, None);
        assert_eq!(parse_sse_frame(": keepalive"), SseFrame::default());
    }

    fn test_client(base: String) -> RoninApiClient {
        RoninApiClient::new(base, Arc::new(StaticHeaders(HashMap::new())))
    }

    #[tokio::test]
    async fn cancelling_a_stalled_stream_ends_it_immediately() {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) => panic!("bind: {error}"),
        };
        let address = match listener.local_addr() {
            Ok(address) => address,
            Err(error) => panic!("address: {error}"),
        };
        // Accept the connection but never answer, like a stalled server.
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(5));
                drop(stream);
            }
        });
        let client = test_client(format!("http://{address}"));
        let cancel = CancellationToken::new();
        let stream = match client.resume_completion("generation", &cancel).await {
            Ok(stream) => stream,
            Err(error) => panic!("stream: {error}"),
        };
        let mut events = stream.events;
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
        match tokio::time::timeout(Duration::from_secs(1), events.next()).await {
            Ok(None) => {}
            Ok(Some(event)) => panic!("unexpected event: {event:?}"),
            Err(_) => panic!("stream did not end promptly after cancellation"),
        }
    }

    #[tokio::test]
    async fn model_catalog_is_cached_until_refreshed() {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) => panic!("bind: {error}"),
        };
        let address = match listener.local_addr() {
            Ok(address) => address,
            Err(error) => panic!("address: {error}"),
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = requests.clone();
        std::thread::spawn(move || {
            let body = serde_json::json!([{
                "modelId": "openai/test",
                "displayName": "Test",
                "category": "General",
                "supportsTools": true,
                "contextWindow": 1000
            }])
            .to_string();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                server_requests.fetch_add(1, Ordering::SeqCst);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        let client = test_client(format!("http://{address}/"));
        for _ in 0..3 {
            match client.models().await {
                Ok(models) => assert_eq!(models.len(), 1),
                Err(error) => panic!("models: {error}"),
            }
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // Clones share the cache; an explicit refresh bypasses it.
        let clone = client.clone();
        assert!(clone.models().await.is_ok());
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(clone.refresh_models().await.is_ok());
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn scoped_harness_context_does_not_touch_the_original_client() {
        let workspace = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        };
        let client = test_client("http://127.0.0.1:9".into());
        let scoped = client.with_harness_context(workspace.path(), PermissionMode::Plan);
        assert!(client.harness_context.is_none());
        assert_eq!(
            scoped.harness_context,
            Some(HarnessContext::new(workspace.path(), PermissionMode::Plan))
        );
    }
}
