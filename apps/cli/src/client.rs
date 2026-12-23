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
    endpoints::EndpointRegistry,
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

    /// The identity headers as a reusable map for the client's default
    /// headers. Values that are not valid header text are skipped.
    fn header_map(&self) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in self.headers() {
            let name = match reqwest::header::HeaderName::from_bytes(name.as_bytes()) {
                Ok(name) => name,
                Err(_) => continue,
            };
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&value) {
                map.insert(name, value);
            }
        }
        map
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
    /// One client (and connection pool) for JSON calls and SSE streams, so a
    /// stream reuses the connection its completion request opened.
    http: Client,
    headers: Arc<dyn HeaderProvider>,
    harnesses: Option<Arc<HarnessRegistry>>,
    harness_context: Option<HarnessContext>,
    endpoints: Option<Arc<EndpointRegistry>>,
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
            // No client-wide total timeout: streams may run indefinitely.
            // JSON calls set `REQUEST_TIMEOUT` per request instead.
            http: build_client(
                Client::builder()
                    .connect_timeout(CONNECT_TIMEOUT)
                    .read_timeout(STREAM_IDLE_TIMEOUT)
                    .default_headers(identity.header_map()),
            ),
            headers,
            harnesses: None,
            harness_context: None,
            endpoints: None,
            hosted_enabled: true,
            models_cache: ModelCache::default(),
        }
    }
    // A slow native probe must not prevent ACP from offering other sources.
    // Keep the partial catalog out of the full catalog cache.
    pub(crate) fn without_harnesses(&self) -> Self {
        Self {
            harnesses: None,
            models_cache: ModelCache::default(),
            ..self.clone()
        }
    }

    pub fn with_harnesses(mut self, harnesses: Arc<HarnessRegistry>) -> Self {
        self.harnesses = Some(harnesses);
        self.models_cache = ModelCache::default();
        self
    }
    /// Routes custom model IDs to a user-scoped registry with independent authentication.
    pub fn with_endpoints(mut self, endpoints: Arc<EndpointRegistry>) -> Self {
        self.endpoints = Some(endpoints);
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
    /// Adds the provider's (auth) headers; identity headers are client defaults.
    async fn apply(&self, b: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder, ApiError> {
        let mut b = b;
        let headers = match self.headers.headers().await {
            Ok(headers) => headers,
            Err(error) => return Err(error),
        };
        for (k, v) in headers {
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
            .timeout(REQUEST_TIMEOUT)
            .header("content-type", "application/json");
        if let Some(v) = body {
            b = b.json(v)
        }
        let builder = match self.apply(b).await {
            Ok(builder) => builder,
            Err(error) => return Err(error),
        };
        match builder.send().await {
            Ok(response) => decode(response).await,
            Err(error) => Err(network(error)),
        }
    }
    pub async fn health(&self) -> bool {
        match self
            .apply(
                self.http
                    .get(format!("{}/health", self.base))
                    .timeout(REQUEST_TIMEOUT),
            )
            .await
        {
            Ok(v) => v.send().await.is_ok_and(|r| r.status().is_success()),
            Err(_) => false,
        }
    }
    /// Lists hosted, endpoint and local-harness models, served from a short-lived cache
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

    /// Looks up one model without building the full catalog when possible.
    ///
    /// A fresh cached catalog answers directly. Otherwise a native-harness
    /// model (`codex/…`, `claude/…`, `opencode/…`) probes only its own
    /// harness, and a hosted model fetches only the hosted `/models` list
    /// without starting any local harness. Partial results never populate the
    /// shared cache, so [`Self::models`] always returns a full catalog.
    ///
    /// Returns `Ok(None)` when the model is not offered. Errors when the
    /// hosted catalog cannot be fetched, or a hosted model is requested while
    /// hosted access is disabled.
    pub async fn resolve_model(&self, model_id: &str) -> Result<Option<ModelSummary>, ApiError> {
        if model_id.starts_with("custom/") {
            return match &self.endpoints {
                Some(registry) => Ok(registry.resolve(model_id).await),
                None => Ok(None),
            };
        }
        if let Some((fetched_at, models)) = self.models_cache.read().await.as_ref() {
            if fetched_at.elapsed() < MODEL_CACHE_TTL {
                return Ok(models
                    .iter()
                    .find(|model| model.model_id == model_id)
                    .cloned());
            }
        }
        if HarnessRegistry::handles_model(model_id) {
            let models = match &self.harnesses {
                Some(harnesses) => harnesses.models_for_model(model_id).await,
                None => vec![],
            };
            return Ok(models.into_iter().find(|model| model.model_id == model_id));
        }
        if !self.hosted_enabled {
            return Err(credentials_missing());
        }
        match self
            .json::<Vec<ModelSummary>>("/models", reqwest::Method::GET, None::<&()>)
            .await
        {
            Ok(models) => Ok(models.into_iter().find(|model| model.model_id == model_id)),
            Err(error) => Err(error),
        }
    }

    async fn fetch_models(&self) -> Result<Vec<ModelSummary>, ApiError> {
        let external = async {
            let mut models = match &self.harnesses {
                Some(harnesses) => harnesses.models().await,
                None => vec![],
            };
            if let Some(endpoints) = &self.endpoints {
                models.extend(endpoints.models().await);
            }
            models
        };
        if !self.hosted_enabled {
            let external = external.await;
            if external.is_empty()
                && self
                    .endpoints
                    .as_ref()
                    .is_none_or(|registry| registry.is_empty())
            {
                return Err(credentials_missing());
            }
            return Ok(external);
        }
        let hosted = self.json::<Vec<ModelSummary>>("/models", reqwest::Method::GET, None::<&()>);
        let (hosted, external) = tokio::join!(hosted, external);
        match hosted {
            Ok(mut models) => {
                models.retain(|model| !model.model_id.starts_with("custom/"));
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
                        client.http.get(url).header("accept", "text/event-stream"),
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

/// Validates hosted limits and removes provider-only reasoning before transmission.
fn hosted_request(
    mut request: AgentCompletionRequest,
) -> Result<AgentCompletionRequest, AgentLoopError> {
    if request.messages.iter().any(AgentMessage::has_images) {
        return Err(AgentLoopError::new(
            "images_unsupported",
            format!(
                "The Ronin API does not accept images for model {}.",
                request.model
            ),
            false,
        ));
    }
    if request.tools.len() > 64 {
        return Err(AgentLoopError::new(
            "too_many_tools",
            format!(
                "The Ronin API accepts at most 64 tools, but {} were supplied.",
                request.tools.len()
            ),
            false,
        ));
    }
    request.reasoning_effort = None;
    for message in &mut request.messages {
        if let AgentMessage::Assistant { reasoning, .. } = message {
            *reasoning = None;
        }
    }
    Ok(request)
}

#[async_trait]
impl CompletionClient for RoninApiClient {
    async fn create_completion(
        &self,
        request: AgentCompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        if request.model.starts_with("custom/") {
            return match &self.endpoints {
                Some(registry) => registry.create(request, cancel).await,
                None => Err(AgentLoopError::new(
                    "endpoint_missing",
                    "No endpoints configured",
                    false,
                )),
            };
        }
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
        let request = match hosted_request(request) {
            Ok(request) => request,
            Err(error) => return Err(error),
        };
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
        if id.starts_with("custom/") {
            return Err(AgentLoopError::new(
                "resume_unsupported",
                "Custom endpoint generations cannot be resumed.",
                false,
            ));
        }
        self.stream(id.into(), cancel).await
    }
    async fn stop_generation(&self, id: &str) -> Result<(), AgentLoopError> {
        if id.starts_with("custom/") {
            if let Some(registry) = &self.endpoints {
                registry.stop(id).await;
            }
            return Ok(());
        }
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
fn credentials_missing() -> ApiError {
    ApiError {
        status: 401,
        code: "credentials_missing".into(),
        message: "Log in to Ronin or authenticate a local provider.".into(),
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
pub(crate) struct SseFrame {
    id: Option<String>,
    pub(crate) data: Option<String>,
}

/// Incremental SSE decoder over raw bytes. Frames are split on the first blank
/// line (`\n\n` or `\r\n\r\n`) and only complete frames are decoded as UTF-8,
/// so multi-byte characters split across network chunks stay intact.
#[derive(Debug, Default)]
pub(crate) struct SseDecoder {
    buffer: Vec<u8>,
    /// Offset in `buffer` where the separator search resumes; earlier bytes
    /// are known not to start a separator.
    scanned: usize,
}

/// Longest separator (`\r\n\r\n`) minus one: how far a separator that
/// straddles two chunks can reach back into bytes already scanned.
const SEPARATOR_OVERLAP: usize = 3;

impl SseDecoder {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        let mut start = 0;
        let mut search_from = self.scanned;
        // Decode every complete frame in place, then drop them all at once.
        while let Some((end, separator_len)) = frame_boundary(&self.buffer, search_from) {
            if let Some(frame) = self.buffer.get(start..end) {
                frames.push(parse_sse_frame(&String::from_utf8_lossy(frame)));
            }
            start = end + separator_len;
            search_from = start;
        }
        if start >= self.buffer.len() {
            self.buffer.clear();
        } else if start > 0 {
            self.buffer.drain(..start);
        }
        self.scanned = self.buffer.len().saturating_sub(SEPARATOR_OVERLAP);
        frames
    }
}

/// Position and length of the earliest frame separator in `buffer` that
/// starts at or after `from`, found in a single pass.
fn frame_boundary(buffer: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while let Some(byte) = buffer.get(index) {
        match byte {
            b'\n' if buffer.get(index + 1) == Some(&b'\n') => return Some((index, 2)),
            b'\r' if buffer.get(index + 1..index + 4) == Some(&b"\n\r\n"[..]) => {
                return Some((index, 4))
            }
            _ => {}
        }
        index += 1;
    }
    None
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

    fn text_request() -> AgentCompletionRequest {
        AgentCompletionRequest {
            model: "test".into(),
            messages: vec![
                AgentMessage::user("hi"),
                AgentMessage::Assistant {
                    content: "hello".into(),
                    tool_calls: None,
                    reasoning: None,
                },
            ],
            tools: vec![],
            web_search: None,
            session_id: None,
            cache_control: None,
            max_output_tokens: None,
            max_cost_micro: None,
            temperature: None,
            reasoning_effort: None,
        }
    }

    #[test]
    fn hosted_text_json_is_unchanged_and_reasoning_is_local() {
        let raw = r#"{"model":"test","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}]}"#;
        let mut request = text_request();
        assert!(matches!(serde_json::to_string(&request),Ok(json) if json==raw));
        request.reasoning_effort = Some("high".into());
        if let AgentMessage::Assistant { reasoning, .. } = &mut request.messages[1] {
            *reasoning = Some(AssistantReasoning {
                model: "custom/test/m".into(),
                fields: serde_json::Map::new(),
            });
        }
        let Ok(hosted) = hosted_request(request) else {
            panic!("rejected text")
        };
        assert!(matches!(serde_json::to_string(&hosted),Ok(json) if json==raw));
    }

    #[tokio::test]
    async fn hosted_and_native_clients_reject_images_in_earlier_tool_output() {
        let mut request = text_request();
        request.messages.insert(
            0,
            AgentMessage::Tool {
                tool_call_id: "a".into(),
                content: MessageContent::Parts(vec![ContentPart::Image {
                    mime_type: "image/png".into(),
                    data: "YQ==".into(),
                }]),
            },
        );
        assert!(
            matches!(hosted_request(request.clone()),Err(error) if error.code=="images_unsupported" && error.message.contains("test") && error.message.contains("Ronin API"))
        );
        let Ok(home) = tempfile::tempdir() else {
            panic!("tempdir")
        };
        let registry = HarnessRegistry::new(
            home.path(),
            home.path(),
            crate::config::PermissionMode::Default,
        );
        request.model = "codex/test".into();
        let response = registry
            .create_completion(request, &CancellationToken::new())
            .await;
        assert!(
            matches!(response,Err(error) if error.code=="images_unsupported" && error.message.contains("codex/test"))
        );
    }

    #[test]
    fn hosted_tool_limit_is_inclusive() {
        let mut request = text_request();
        request.tools = vec![create_update_plan_tool().definition(); 64];
        assert!(hosted_request(request.clone()).is_ok());
        request.tools.push(create_update_plan_tool().definition());
        assert!(matches!(hosted_request(request),Err(error) if error.code=="too_many_tools"));
    }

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

    #[test]
    fn one_chunk_with_many_frames_and_a_split_separator() {
        let mut decoder = SseDecoder::default();
        let frames = decoder.push(b"data: a\n\ndata: b\r\n\r\nid: 3\ndata: c\r");
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.data.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("a"), Some("b")]
        );
        // The CRLF separator arrives one byte at a time.
        assert!(decoder.push(b"\n").is_empty());
        assert!(decoder.push(b"\r").is_empty());
        assert_eq!(
            decoder.push(b"\n"),
            vec![SseFrame {
                id: Some("3".into()),
                data: Some("c".into())
            }]
        );
        assert!(decoder.buffer.is_empty());
        // An LF separator split across chunks, after a long scanned prefix.
        let long = format!("data: {}\n", "x".repeat(64));
        assert!(decoder.push(long.as_bytes()).is_empty());
        let frames = decoder.push(b"\ndata: tail");
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames.first().and_then(|frame| frame.data.as_deref()),
            Some("x".repeat(64).as_str())
        );
        assert_eq!(decoder.buffer, b"data: tail");
    }

    /// Serves `body` to every request, counting requests and keeping the
    /// last request's text.
    fn serve_json(body: String) -> (String, Arc<AtomicUsize>, Arc<std::sync::Mutex<String>>) {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) => panic!("bind: {error}"),
        };
        let address = match listener.local_addr() {
            Ok(address) => address,
            Err(error) => panic!("address: {error}"),
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let last_request = Arc::new(std::sync::Mutex::new(String::new()));
        let (server_requests, server_last) = (requests.clone(), last_request.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 4096];
                let read = match stream.read(&mut request) {
                    Ok(read) => read,
                    Err(_) => 0,
                };
                if let (Ok(mut last), Some(bytes)) = (server_last.lock(), request.get(..read)) {
                    *last = String::from_utf8_lossy(bytes).into_owned();
                }
                server_requests.fetch_add(1, Ordering::SeqCst);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        (format!("http://{address}"), requests, last_request)
    }

    fn hosted_catalog() -> String {
        serde_json::json!([{
            "modelId": "openai/test",
            "displayName": "Test",
            "category": "General",
            "supportsTools": true,
            "contextWindow": 1000
        }])
        .to_string()
    }

    #[tokio::test]
    async fn image_preflight_leaves_new_and_existing_sessions_untouched() {
        use crate::{
            config::RoninConfig,
            run::{run_prompt, RunRequest},
            storage::SessionStore,
        };
        let Ok(home) = tempfile::tempdir() else {
            panic!("tempdir")
        };
        let store = Arc::new(SessionStore::new(home.path()));
        let (base, requests, _) = serve_json(hosted_catalog());
        let client = test_client(base);
        let image = MessageContent::Parts(vec![ContentPart::Image {
            mime_type: "image/png".into(),
            data: "YQ==".into(),
        }]);
        for existing in [false, true] {
            let session = if existing {
                let Ok(session) = store.create(
                    home.path(),
                    "previous",
                    vec![AgentMessage::user(image.clone())],
                ) else {
                    panic!("session")
                };
                Some(session)
            } else {
                None
            };
            let result = run_prompt(
                client.clone(),
                &RoninConfig::default(),
                store.clone(),
                RunRequest {
                    limits: Default::default(),
                    extensions: None,
                    content: if existing {
                        "continue".into()
                    } else {
                        image.clone()
                    },
                    reasoning_effort: None,
                    model: "openai/test",
                    max_credits: None,
                    dangerous: false,
                    cwd: home.path(),
                    session: session.clone(),
                    cancel: None,
                    event_tx: None,
                    authorizer: None,
                    web_search: false,
                    questioner: None,
                    source: "cli",
                },
            )
            .await;
            assert!(
                matches!(result,Err(message) if message.contains("openai/test") && message.contains("images"))
            );
            if let Some(session) = session {
                let Ok(saved) = store.load(&session.id) else {
                    panic!("load")
                };
                assert_eq!(saved.updated_at, session.updated_at);
                assert_eq!(saved.messages, session.messages);
            } else {
                assert!(store.list(None).is_empty());
            }
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn resolve_model_queries_only_the_owning_source() {
        let (base, requests, last_request) = serve_json(hosted_catalog());
        let client = test_client(base);
        match client.resolve_model("openai/test").await {
            Ok(Some(model)) => assert_eq!(model.display_name, "Test"),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // Identity headers are sent as client defaults.
        match last_request.lock() {
            Ok(request) => assert!(
                request
                    .to_ascii_lowercase()
                    .contains("x-ronin-client-surface: cli"),
                "{request}"
            ),
            Err(_) => panic!("request lock poisoned"),
        }
        assert!(matches!(
            client.resolve_model("openai/missing").await,
            Ok(None)
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        // Native-harness ids never reach the hosted API.
        assert!(matches!(
            client.resolve_model("claude/sonnet").await,
            Ok(None)
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        // Partial lookups never populate the shared full-catalog cache.
        assert!(client.models_cache.read().await.is_none());
        let offline = test_client("http://127.0.0.1:9".into()).with_hosted_enabled(false);
        assert!(matches!(
            offline.resolve_model("openai/test").await,
            Err(error) if error.code == "credentials_missing"
        ));
    }

    #[tokio::test]
    async fn resolve_model_uses_a_fresh_catalog_without_requests() {
        let (base, requests, _) = serve_json(hosted_catalog());
        let client = test_client(base);
        assert!(client.models().await.is_ok());
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(matches!(
            client.resolve_model("openai/test").await,
            Ok(Some(_))
        ));
        assert!(matches!(client.resolve_model("codex/gpt").await, Ok(None)));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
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
