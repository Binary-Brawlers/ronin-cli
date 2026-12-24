//! OpenAI-compatible Chat Completions endpoints.

use crate::{client::SseDecoder, storage};
use futures::{stream, StreamExt};
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue},
    Client, Method, Response, Url,
};
use ronin_agent_core::{
    AgentCompletionRequest, AgentLoopError, AgentMessage, CompletionStream, ContentPart,
    FinishReason, GenerationStreamEvent as Event, MessageContent, ModelSummary, TokenUsage,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, fmt, net::IpAddr, path::Path, sync::Arc, time::Duration};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct ApiKey(String);
impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

fn environment_header(text: &str) -> bool {
    let mut rest = text;
    let mut literal = String::new();
    while let Some((prefix, reference)) = rest.split_once("${") {
        literal.push_str(prefix);
        let Some((name, suffix)) = reference.split_once('}') else {
            return false;
        };
        if name.is_empty()
            || name.starts_with(|c: char| c.is_ascii_digit())
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return false;
        }
        rest = suffix;
    }
    literal.push_str(rest);
    rest.len() < text.len()
        && matches!(
            literal.trim().to_ascii_lowercase().as_str(),
            "" | "bearer" | "basic" | "token"
        )
}

/// Detect credentials before deserializing or ignoring a project endpoint.
pub(crate) fn contains_secret(value: &toml::Value) -> bool {
    fn has_credentials(entry: &toml::Value, expands_env: bool) -> bool {
        if entry.get("api_key").is_some() {
            return true;
        }
        let Some(headers) = entry.get("headers").and_then(toml::Value::as_table) else {
            return false;
        };
        headers.iter().any(|(name, value)| {
            // MCP supports header values supplied through environment references.
            if expands_env && value.as_str().is_some_and(environment_header) {
                return false;
            }
            let key = name.to_ascii_lowercase().replace('_', "-");
            key.contains("authorization")
                || key.contains("cookie")
                || key.ends_with("api-key")
                || key.ends_with("apikey")
                || key.ends_with("auth-token")
        })
    }
    has_credentials(value, false)
        || ["endpoints", "mcp_servers"].into_iter().any(|section| {
            value
                .get(section)
                .and_then(toml::Value::as_table)
                .is_some_and(|entries| {
                    entries
                        .values()
                        .any(|entry| has_credentials(entry, section == "mcp_servers"))
                })
        })
}

#[derive(Deserialize, Default)]
struct Definition {
    base_url: String,
    api_key_env: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    models: Vec<Model>,
}

#[derive(Clone, Default, Deserialize)]
struct Model {
    id: String,
    name: Option<String>,
    context_window: Option<u64>,
    max_output_tokens: Option<u32>,
    supports_images: Option<bool>,
    supports_tools: Option<bool>,
    reasoning_efforts: Option<Vec<String>>,
    input_price_per_million: Option<f64>,
    output_price_per_million: Option<f64>,
}

struct EndpointClient {
    base: Url,
    http: Client,
    account: String,
    key: Option<ApiKey>,
    configured: Vec<Model>,
    discovered: RwLock<Option<BTreeMap<String, Model>>>,
    env_context: Option<u64>,
    env_images: Option<bool>,
}

/// User-defined endpoints and cancellable local generation handles.
#[derive(Default)]
pub struct EndpointRegistry {
    key_names: Vec<String>,
    clients: BTreeMap<String, EndpointClient>,
    active: Mutex<BTreeMap<String, CancellationToken>>,
}

impl fmt::Debug for EndpointRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clients.keys()).finish()
    }
}

impl EndpointRegistry {
    pub(crate) fn load(
        home: &Path,
        definitions: Option<toml::Value>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(Self, Option<String>), String> {
        let mut definitions = match definitions {
            Some(value) => match value.try_into::<BTreeMap<String, Definition>>() {
                Ok(map) => map,
                Err(_) => {
                    return Err(
                        "Invalid endpoint definition. Check base_url, headers and models.".into(),
                    )
                }
            },
            None => BTreeMap::new(),
        };
        let key_names = definitions
            .values()
            .filter_map(|d| d.api_key_env.clone())
            .collect();
        let mut default_model = None;
        let mut context = None;
        let mut images = None;
        if let Some(base_url) = env("RONIN_ENDPOINT_URL") {
            if let Some(value) = env("RONIN_ENDPOINT_CONTEXT_WINDOW") {
                context = match value.parse::<u64>() {
                    Ok(size) if size > 0 => Some(size),
                    _ => {
                        return Err(
                            "RONIN_ENDPOINT_CONTEXT_WINDOW must be a positive integer".into()
                        )
                    }
                };
            }
            if let Some(value) = env("RONIN_ENDPOINT_IMAGES") {
                images = match value.to_ascii_lowercase().as_str() {
                    "true" | "yes" | "on" | "1" => Some(true),
                    "false" | "no" | "off" | "0" => Some(false),
                    _ => return Err("RONIN_ENDPOINT_IMAGES must be true or false".into()),
                };
            }
            let mut definition = Definition {
                base_url,
                ..Definition::default()
            };
            if let Some(id) = env("RONIN_ENDPOINT_MODEL") {
                default_model = Some(format!("custom/env/{id}"));
                definition.models.push(Model {
                    id,
                    ..Model::default()
                });
            }
            definitions.insert("env".into(), definition);
        }
        let mut registry = Self {
            key_names,
            ..Self::default()
        };
        for (name, definition) in definitions {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
            {
                return Err("Endpoint names must match [a-z0-9_-]+".into());
            }
            let is_env = name == "env";
            let key = definition
                .api_key_env
                .as_deref()
                .and_then(&env)
                .or_else(|| {
                    if is_env {
                        env("RONIN_ENDPOINT_API_KEY")
                    } else {
                        None
                    }
                })
                .map(ApiKey);
            let mut client = match EndpointClient::new(home, &name, definition, key) {
                Ok(client) => client,
                Err(error) => return Err(format!("Endpoint {name}: {error}")),
            };
            if is_env {
                client.env_context = context;
                client.env_images = images;
            }
            registry.clients.insert(name, client);
        }
        Ok((registry, default_model))
    }

    /// Environment variables to remove before executing hooks.
    pub fn api_key_env_names(&self) -> &[String] {
        &self.key_names
    }

    pub(crate) async fn unlisted(&self, full_id: &str) -> bool {
        let Some((client, _, id)) = self.lookup(full_id) else {
            return false;
        };
        !client
            .discovered
            .read()
            .await
            .as_ref()
            .is_some_and(|models| models.contains_key(&id))
    }

    /// Lists configured endpoint names and normalized URLs without accessing the vault.
    pub fn list(&self) -> impl Iterator<Item = (&str, &str)> {
        self.clients
            .iter()
            .map(|(name, client)| (name.as_str(), client.base.as_str()))
    }

    /// Whether no custom endpoints are configured.
    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// Saves a credential only in the OS vault. Fails for unknown endpoints or inaccessible stores.
    pub fn login(&self, name: &str, key: &str) -> Result<(), String> {
        let Some(client) = self.clients.get(name) else {
            return Err("Unknown endpoint".into());
        };
        if key.trim().is_empty() || HeaderValue::from_str(key).is_err() {
            return Err("Invalid endpoint key".into());
        }
        storage::endpoint_entry(&client.account).and_then(|entry| {
            entry
                .set_password(key)
                .map_err(|_| storage::VAULT_ERROR.into())
        })
    }

    /// Removes the scoped vault credential, leaving environment variables unchanged.
    pub fn logout(&self, name: &str) -> Result<(), String> {
        let Some(client) = self.clients.get(name) else {
            return Err("Unknown endpoint".into());
        };
        storage::endpoint_entry(&client.account).and_then(|entry| match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(storage::VAULT_ERROR.into()),
        })
    }

    fn lookup(&self, full_id: &str) -> Option<(&EndpointClient, &str, String)> {
        let Some((name, id)) = full_id
            .strip_prefix("custom/")
            .and_then(|rest| rest.split_once('/'))
        else {
            return None;
        };
        if id.is_empty() {
            return None;
        }
        self.clients
            .get_key_value(name)
            .map(|(name, client)| (client, name.as_str(), id.to_owned()))
    }

    pub(crate) async fn models(&self) -> Vec<ModelSummary> {
        let catalogs =
            futures::future::join_all(self.clients.iter().map(|(name, client)| async move {
                client.discover(true).await;
                let catalog = client.discovered.read().await;
                catalog
                    .iter()
                    .flat_map(|map| map.values())
                    .map(|model| client.summary(name, model))
                    .collect::<Vec<_>>()
            }))
            .await;
        catalogs.into_iter().flatten().collect()
    }

    pub(crate) async fn resolve(&self, full_id: &str) -> Option<ModelSummary> {
        let Some((client, name, id)) = self.lookup(full_id) else {
            return None;
        };
        client.discover(false).await;
        let catalog = client.discovered.read().await;
        if let Some(model) = catalog.as_ref().and_then(|map| map.get(&id)) {
            return Some(client.summary(name, model));
        }
        Some(client.summary(
            name,
            &Model {
                id,
                ..Model::default()
            },
        ))
    }
}

fn failure(code: &str, message: impl Into<String>) -> AgentLoopError {
    AgentLoopError::new(code, message, false)
}

impl EndpointClient {
    fn new(
        home: &Path,
        name: &str,
        definition: Definition,
        key: Option<ApiKey>,
    ) -> Result<Self, String> {
        let raw = definition.base_url.trim_end_matches('/');
        let base = match Url::parse(raw) {
            Ok(url)
                if matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && raw
                        .split_once("://")
                        .and_then(|(_, rest)| rest.split('/').next())
                        .is_some_and(|authority| {
                            !authority.is_empty() && !authority.contains('@')
                        }) =>
            {
                url
            }
            _ => {
                return Err(
                    "base_url must be HTTP(S) without credentials, query or fragment".into(),
                )
            }
        };
        for model in &definition.models {
            if model.id.trim().is_empty()
                || model.context_window == Some(0)
                || model.max_output_tokens == Some(0)
                || [
                    model.input_price_per_million,
                    model.output_price_per_million,
                ]
                .into_iter()
                .flatten()
                .any(|price| !price.is_finite() || price < 0.0)
            {
                return Err("Invalid model id, token limit or price".into());
            }
        }
        let mut headers = HeaderMap::new();
        for (name, value) in definition.headers {
            match (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                (Ok(name), Ok(value))
                    if !matches!(
                        name.as_str(),
                        "host" | "content-length" | "transfer-encoding"
                    ) =>
                {
                    headers.insert(name, value);
                }
                _ => return Err("Invalid endpoint header".into()),
            }
        }
        let http = match Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(120))
            .build()
        {
            Ok(http) => http,
            Err(_) => return Err("Cannot initialize endpoint HTTP client".into()),
        };
        Ok(Self {
            account: storage::endpoint_account(home, name, base.as_str()),
            base,
            http,
            key,
            configured: definition.models,
            discovered: RwLock::default(),
            env_context: None,
            env_images: None,
        })
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder, AgentLoopError> {
        let url = format!("{}/{path}", self.base.as_str().trim_end_matches('/'));
        let mut request = self.http.request(method, url);
        let stored = if self.key.is_none() {
            let account = self.account.clone();
            match tokio::task::spawn_blocking(move || {
                storage::endpoint_entry(&account).and_then(|entry| match entry.get_password() {
                    Ok(key) => Ok(Some(ApiKey(key))),
                    Err(keyring::Error::NoEntry) => Ok(None),
                    Err(_) => Err(storage::VAULT_ERROR.into()),
                })
            })
            .await
            {
                Ok(Ok(value)) => value,
                // Local servers rarely need a key, and hosts without a credential store must
                // still reach them. A server that does need one answers with an auth error.
                _ if self.base.scheme() == "http" => None,
                _ => return Err(failure("endpoint_auth", storage::VAULT_ERROR)),
            }
        } else {
            None
        };
        if let Some(key) = self.key.as_ref().or(stored.as_ref()) {
            if sends_in_clear(&self.base) {
                return Err(failure(
                    "endpoint_auth",
                    "Refusing to send an endpoint key over non-loopback HTTP. Use HTTPS.",
                ));
            }
            request = request.bearer_auth(&key.0);
        }
        Ok(request)
    }

    async fn fetch_models(&self) -> Vec<Value> {
        let Ok(request) = self.request(Method::GET, "models").await else {
            return vec![];
        };
        let Ok(response) = request.send().await else {
            return vec![];
        };
        if !response.status().is_success() {
            return vec![];
        }
        let Ok(mut body) = response.json::<Value>().await else {
            return vec![];
        };
        if body.is_object() {
            body = body["data"].take();
        }
        match body {
            Value::Array(models) => models,
            _ => vec![],
        }
    }

    /// Keep discovered prices alongside the summary for subsequent completion rounds.
    async fn discover(&self, refresh: bool) {
        if !refresh && self.discovered.read().await.is_some() {
            return;
        }
        let mut models = BTreeMap::new();
        if let Ok(items) = tokio::time::timeout(Duration::from_secs(10), self.fetch_models()).await
        {
            for item in items {
                let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                let price = |key: &str| {
                    number(&item["pricing"][key])
                        .map(|value| value * 1_000_000.0)
                        .filter(|price| price.is_finite())
                };
                models.insert(
                    id.to_owned(),
                    Model {
                        id: id.into(),
                        name: item["name"].as_str().map(String::from),
                        context_window: ["context_length", "context_window", "max_model_len"]
                            .iter()
                            .find_map(|field| item[*field].as_u64().filter(|v| *v > 0)),
                        max_output_tokens: item["top_provider"]["max_completion_tokens"]
                            .as_u64()
                            .and_then(|v| u32::try_from(v).ok())
                            .filter(|v| *v > 0),
                        supports_images: item["architecture"]["input_modalities"]
                            .as_array()
                            .map(|inputs| inputs.iter().any(|v| v == "image")),
                        supports_tools: item["supported_parameters"]
                            .as_array()
                            .map(|parameters| parameters.iter().any(|v| v == "tools")),
                        reasoning_efforts: serde_json::from_value(
                            item["reasoning_efforts"].clone(),
                        )
                        .ok(),
                        input_price_per_million: price("prompt"),
                        output_price_per_million: price("completion"),
                    },
                );
            }
        }
        for configured in &self.configured {
            let model = models
                .entry(configured.id.clone())
                .or_insert_with(|| configured.clone());
            model.name = configured.name.clone().or(model.name.take());
            model.context_window = configured.context_window.or(model.context_window);
            model.max_output_tokens = configured.max_output_tokens.or(model.max_output_tokens);
            model.supports_images = configured.supports_images.or(model.supports_images);
            model.supports_tools = configured.supports_tools.or(model.supports_tools);
            model.reasoning_efforts = configured
                .reasoning_efforts
                .clone()
                .or(model.reasoning_efforts.take());
            model.input_price_per_million = configured
                .input_price_per_million
                .or(model.input_price_per_million);
            model.output_price_per_million = configured
                .output_price_per_million
                .or(model.output_price_per_million);
        }
        *self.discovered.write().await = Some(models);
    }

    fn summary(&self, name: &str, model: &Model) -> ModelSummary {
        ModelSummary {
            model_id: format!("custom/{name}/{}", model.id),
            display_name: model.name.as_ref().map_or(&model.id, |name| name).clone(),
            category: name.into(),
            supports_tools: model.supports_tools != Some(false),
            supports_images: self.env_images.or(model.supports_images) == Some(true),
            context_window: self
                .env_context
                .or(model.context_window)
                .map_or(32768, |size| size),
            max_output_tokens: model.max_output_tokens,
            reasoning_efforts: model
                .reasoning_efforts
                .clone()
                .map_or_else(Vec::new, |values| values),
            credit_price_micro: None,
        }
    }
}

/// Whether requests to this URL cross a network unencrypted.
pub(crate) fn sends_in_clear(url: &Url) -> bool {
    let host = url.host_str().map_or("", |host| host);
    url.scheme() == "http"
        && host != "localhost"
        && !host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn image_parts(content: &MessageContent, include_text: bool) -> Vec<Value> {
    let MessageContent::Parts(parts) = content else {
        return vec![];
    };
    parts.iter().filter_map(|part| match part {
        ContentPart::Text { text } if include_text => Some(json!({"type":"text","text":text})),
        ContentPart::Text { .. } => None,
        ContentPart::Image { mime_type, data } => Some(json!({"type":"image_url","image_url":{"url":format!("data:{mime_type};base64,{data}")}})),
    }).collect()
}

const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_details"];

fn messages(request: &AgentCompletionRequest) -> Vec<Value> {
    let mut messages = vec![];
    let mut images = Vec::new();
    for message in &request.messages {
        // A tool response must immediately follow its call or another response.
        if !matches!(message, AgentMessage::Tool { .. }) && !images.is_empty() {
            messages.push(json!({"role":"user","content":images}));
            images.clear();
        }
        messages.push(match message {
            AgentMessage::System { content } => json!({"role":"system","content":content}),
            AgentMessage::User { content } if content.has_images() => json!({"role":"user","content":image_parts(content, true)}),
            AgentMessage::User { content } => json!({"role":"user","content":content.text()}),
            AgentMessage::Tool { tool_call_id, content } => {
                if content.has_images() {
                    images.push(json!({"type":"text","text":format!("Images from tool call {tool_call_id}:")}));
                    images.extend(image_parts(content, false));
                }
                json!({"role":"tool","tool_call_id":tool_call_id,"content":content.text()})
            }
            AgentMessage::Assistant { content, tool_calls, reasoning } => {
                let mut message = json!({"role":"assistant","content":content});
                if let Some(calls) = tool_calls {
                    message["tool_calls"] = Value::Array(calls.iter().map(|call| json!({"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments}})).collect());
                }
                if let Some(reasoning) = reasoning.as_ref().filter(|reasoning| reasoning.model == request.model) {
                    for field in REASONING_FIELDS {
                        if let Some(value) = reasoning.fields.get(field) { message[field] = value.clone(); }
                    }
                }
                message
            }
        });
    }
    if !images.is_empty() {
        messages.push(json!({"role":"user","content":images}));
    }
    messages
}

fn request_body(
    request: &AgentCompletionRequest,
    id: &str,
    model: &Model,
) -> Result<Value, AgentLoopError> {
    let mut body = json!({"model":id,"messages":messages(request),"stream":true,"stream_options":{"include_usage":true}});
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| json!({"type":"function","function":tool}))
                .collect(),
        );
    }
    if let Some(effort) = &request.reasoning_effort {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    let mut limit = request
        .max_output_tokens
        .into_iter()
        .chain(model.max_output_tokens)
        .min();
    if let (Some(budget), Some(price)) = (
        request.max_cost_micro,
        model.output_price_per_million.filter(|price| *price > 0.0),
    ) {
        // USD per million tokens is also micro-USD per token.
        let prompt_tokens = crate::compaction::estimate(&request.messages, 1)
            + body
                .get("tools")
                .map_or(0.0, |tools| tools.to_string().len() as f64 / 4.0);
        let prompt_cost = model
            .input_price_per_million
            .map_or(0.0, |input| input * prompt_tokens);
        let affordable = ((budget as f64 - prompt_cost).max(0.0) / price).floor() as u32;
        if affordable == 0 {
            return Err(failure(
                "budget_exhausted",
                "Remaining budget cannot pay for the prompt and one output token.",
            ));
        }
        limit = Some(limit.map_or(affordable, |limit| limit.min(affordable)));
    }
    if let Some(limit) = limit {
        body["max_tokens"] = json!(limit);
    }
    Ok(body)
}

fn outcome_unknown() -> AgentLoopError {
    failure(
        "endpoint_outcome_unknown",
        "Endpoint is unavailable and the outcome is unknown: the request may have been charged. Check your usage before trying again.",
    )
}

/// Classify provider failures without forwarding untrusted bodies that can echo credentials.
fn provider_error(status: u16, body: &str) -> AgentLoopError {
    let text = body.to_ascii_lowercase();
    // Only the machine-readable code is read; the endpoint's own message is never shown.
    let json = match serde_json::from_str::<Value>(body) {
        Ok(json) => json,
        Err(_) => Value::Null,
    };
    match (status, json["error"]["code"].as_str()) {
        // `budget_exhausted` gives headless exit code 4 and ACP's budget stop.
        (402 | 403, Some("ai_insufficient_credits")) => {
            return failure(
                "budget_exhausted",
                "The endpoint account doesn't have enough AI credits for this request. Add credits, then try again.",
            )
        }
        (402 | 403, Some("ai_daily_limit")) => {
            return failure(
                "budget_exhausted",
                "This request would pass the endpoint account's daily spending limit. Raise the limit, or wait until it resets at midnight UTC.",
            )
        }
        (503, Some("ai_unavailable")) => return outcome_unknown(),
        _ => {}
    }
    match status {
        401 | 403 => failure(
            "endpoint_auth",
            "Endpoint rejected authentication. Check api_key_env or run ronin endpoints login.",
        ),
        429 => failure("rate_limited", "Endpoint rate limit exceeded."),
        400 | 413
            if [
                "context_length",
                "context length",
                "context window",
                "context_limit",
                "context_window_exceeded",
                "context size",
                "max_tokens_exceeded",
                "input_too_long",
                "too many tokens",
                "prompt is too long",
                "prompt_too_long",
                "maximum number of tokens",
                "input is too long",
            ]
            .iter()
            .any(|phrase| text.contains(phrase)) =>
        {
            failure(
                "context_length_exceeded",
                "Endpoint context window exceeded.",
            )
        }
        300..=399 => failure(
            "endpoint_redirect",
            "Endpoint redirected the request. Configure its final base_url.",
        ),
        0 => failure("endpoint_error", "Endpoint reported a generation error."),
        _ => failure(
            "endpoint_error",
            format!("Endpoint returned HTTP {status}."),
        ),
    }
}

fn retry_delay(response: &Response) -> Option<Duration> {
    let Some(value) = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
    else {
        return None;
    };
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds.min(30)));
    }
    chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|time| {
            Duration::from_millis(
                (time.to_utc() - chrono::Utc::now())
                    .num_milliseconds()
                    .clamp(0, 30000) as u64,
            )
        })
}

impl EndpointClient {
    async fn post(&self, body: &Value) -> Result<Response, AgentLoopError> {
        let builder = match self.request(Method::POST, "chat/completions").await {
            Ok(builder) => builder.json(body),
            Err(error) => return Err(error),
        };
        let mut retries = 0;
        loop {
            let Some(request) = builder.try_clone() else {
                return Err(failure(
                    "endpoint_request",
                    "Invalid endpoint request or credential.",
                ));
            };
            let mut delay = Duration::from_millis(500 << retries);
            match request.send().await {
                Ok(response) if response.status().is_success() => return Ok(response),
                Ok(response) => {
                    let status = response.status().as_u16();
                    // Read the header first: reading the body consumes the response.
                    let wait = retry_delay(&response);
                    let body = if matches!(status, 400 | 402 | 403 | 413 | 503) {
                        // The read timeout restarts on every byte, so bound the whole body.
                        match tokio::time::timeout(Duration::from_secs(10), response.text()).await {
                            Ok(Ok(text)) => Some(text),
                            _ => None,
                        }
                    } else {
                        Some(String::new())
                    };
                    let error = match body {
                        Some(body) => provider_error(status, &body),
                        // An unreadable 503 may be `ai_unavailable`, so it is not retried.
                        None if status == 503 => outcome_unknown(),
                        None => provider_error(status, ""),
                    };
                    // Retrying an unknown outcome could charge the same request twice.
                    if retries == 3
                        || !matches!(status, 429 | 503)
                        || error.code == "endpoint_outcome_unknown"
                    {
                        return Err(error);
                    }
                    if let Some(wait) = wait {
                        delay = wait;
                    }
                }
                Err(error) if retries < 3 && error.is_connect() => {}
                Err(_) => return Err(failure("endpoint_network", "Endpoint request failed.")),
            }
            retries += 1;
            tokio::time::sleep(delay).await;
        }
    }
}

type Sender = mpsc::Sender<Result<Event, AgentLoopError>>;

impl EndpointRegistry {
    pub(crate) async fn stop(&self, id: &str) {
        if let Some(cancel) = self.active.lock().await.remove(id) {
            cancel.cancel();
        }
    }

    pub(crate) async fn create(
        self: &Arc<Self>,
        request: AgentCompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        let Some((client, name, id)) = self.lookup(&request.model) else {
            return Err(failure(
                "endpoint_missing",
                "Unknown endpoint or missing model id.",
            ));
        };
        let model = client
            .discovered
            .read()
            .await
            .as_ref()
            .and_then(|map| map.get(&id))
            .or_else(|| client.configured.iter().find(|model| model.id == id))
            .cloned()
            .map_or_else(Model::default, |model| model);
        let body = match request_body(&request, &id, &model) {
            Ok(body) => body,
            Err(error) => return Err(error),
        };
        let name = name.to_owned();
        let budgeted = request.max_cost_micro.is_some();
        let generation_id = format!("custom/{}", Uuid::new_v4());
        let cancel = cancel.child_token();
        let (tx, rx) = mpsc::channel(64);
        self.active
            .lock()
            .await
            .insert(generation_id.clone(), cancel.clone());
        let registry = self.clone();
        let handle = generation_id.clone();
        tokio::spawn(async move {
            let run = async {
                let Some(client) = registry.clients.get(&name) else {
                    return;
                };
                let result = match client.post(&body).await {
                    Ok(response) => read_response(response, &tx, &model, budgeted).await,
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    let _ = tx.send(Err(error)).await;
                }
            };
            // Drop the entire operation, including stalled reads, backoff and blocked sends.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = tx.closed() => {},
                _ = run => {},
            }
            registry.active.lock().await.remove(&handle);
        });
        Ok(CompletionStream {
            generation_id,
            events: Box::pin(stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|event| (event, rx))
            })),
        })
    }
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct Round {
    calls: BTreeMap<u64, Call>,
    fields: Map<String, Value>,
    usage: Option<TokenUsage>,
    cost_micro: Option<u64>,
    finish: Option<String>,
    done: bool,
}

/// Only adjacent text and summary fragments can be combined. Preserve opaque records.
fn append_detail(details: &mut Vec<Value>, item: &Value) {
    if let Some(last) = details.last_mut() {
        if matches!(
            item["type"].as_str(),
            Some("reasoning.text" | "reasoning.summary" | "text" | "summary")
        ) && last["type"] == item["type"]
            && last["index"] == item["index"]
        {
            if let Some(fields) = item.as_object() {
                for (name, value) in fields {
                    if matches!(name.as_str(), "text" | "summary") {
                        if let (Value::String(previous), Some(fragment)) =
                            (&mut last[name], value.as_str())
                        {
                            previous.push_str(fragment);
                            continue;
                        }
                    }
                    if !value.is_null() {
                        last[name] = value.clone();
                    }
                }
            }
            return;
        }
    }
    details.push(item.clone());
}

impl Round {
    /// Without an index, prefer a repeated call ID, then the position in the delta.
    fn call_index(&self, fragment: &Value, position: u64, id: Option<&str>) -> u64 {
        if let Some(index) = fragment["index"].as_u64() {
            return index;
        }
        if let Some(id) = id {
            if let Some((index, _)) = self.calls.iter().find(|(_, call)| call.id == id) {
                return *index;
            }
            if self
                .calls
                .get(&position)
                .is_some_and(|call| !call.id.is_empty())
            {
                return self
                    .calls
                    .last_key_value()
                    .map_or(position, |(key, _)| key.saturating_add(1));
            }
        } else if self.calls.len() == 1 && position == 0 && fragment["function"]["name"].is_null() {
            return self
                .calls
                .first_key_value()
                .map_or(position, |(key, _)| *key);
        }
        position
    }

    fn consume(&mut self, chunk: &Value) -> Result<Vec<Event>, AgentLoopError> {
        if !chunk["error"].is_null() {
            let error = &chunk["error"];
            let status = number(&error["code"])
                .or_else(|| number(&error["status"]))
                .map_or(400, |v| v as u16);
            return Err(provider_error(status, &error.to_string()));
        }
        let usage = &chunk["usage"];
        if let (Some(input_tokens), Some(output_tokens)) = (
            usage["prompt_tokens"].as_u64(),
            usage["completion_tokens"].as_u64(),
        ) {
            self.usage = Some(TokenUsage {
                input_tokens,
                output_tokens,
                cached_tokens: usage["prompt_tokens_details"]["cached_tokens"].as_u64(),
                cache_write_tokens: None,
            });
        }
        if let Some(cost) = number(&usage["cost"]).or_else(|| number(&chunk["cost"])) {
            self.cost_micro = Some((cost * 1_000_000.0).round() as u64);
        }
        let choice = &chunk["choices"][0];
        if let Some(reason) = choice["finish_reason"].as_str() {
            if reason == "content_filter" {
                return Err(failure("content_filter", "Endpoint filtered the response."));
            }
            self.finish = Some(reason.into());
        }
        let delta = if choice["delta"].is_object() {
            &choice["delta"]
        } else {
            &choice["message"]
        };
        let mut events = Vec::new();
        if let Some(text) = delta["content"].as_str() {
            events.push(Event::Delta { text: text.into() });
        }
        for key in ["reasoning_content", "reasoning"] {
            if let Some(text) = delta[key].as_str() {
                if let Value::String(buffer) = self
                    .fields
                    .entry(key)
                    .or_insert_with(|| Value::String(String::new()))
                {
                    buffer.push_str(text);
                }
                if key != "reasoning" || delta["reasoning_content"] != text {
                    events.push(Event::Reasoning { text: text.into() });
                }
            }
        }
        if let Some(items) = delta["reasoning_details"].as_array() {
            if let Value::Array(details) = self
                .fields
                .entry("reasoning_details")
                .or_insert_with(|| Value::Array(vec![]))
            {
                for item in items {
                    append_detail(details, item);
                }
            }
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (position, fragment) in calls.iter().enumerate() {
                let id = fragment["id"].as_str().filter(|id| !id.is_empty());
                let index = self.call_index(fragment, position as u64, id);
                let call = self.calls.entry(index).or_default();
                if let Some(id) = id {
                    call.id = id.into();
                }
                if let Some(name) = fragment["function"]["name"].as_str() {
                    call.name.push_str(name);
                }
                if let Some(args) = fragment["function"]["arguments"].as_str() {
                    call.arguments.push_str(args);
                }
            }
        }
        Ok(events)
    }

    fn finish(self, model: &Model, budgeted: bool) -> Result<Vec<Event>, AgentLoopError> {
        if !self.done && self.finish.is_none() {
            return Err(incomplete());
        }
        let has_calls = !self.calls.is_empty();
        let finish_reason = match self.finish.as_deref() {
            Some("length") => {
                if self.calls.values().any(|call| {
                    call.name.is_empty()
                        || !serde_json::from_str::<Value>(&call.arguments)
                            .is_ok_and(|value| value.is_object())
                }) {
                    return Err(failure(
                        "output_truncated",
                        "Output limit reached during a tool call.",
                    ));
                }
                if has_calls {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Complete
                }
            }
            Some("tool_calls") => FinishReason::ToolCalls,
            Some("stop") | None if has_calls => FinishReason::ToolCalls,
            Some("stop") | None => FinishReason::Complete,
            _ => {
                return Err(failure(
                    "endpoint_error",
                    "Unexpected endpoint finish reason.",
                ))
            }
        };
        let cost_micro = self.cost_micro.or_else(|| {
            match (
                &self.usage,
                model.input_price_per_million,
                model.output_price_per_million,
            ) {
                (Some(usage), Some(input), Some(output)) => Some(
                    (usage.input_tokens as f64 * input + usage.output_tokens as f64 * output)
                        .round() as u64,
                ),
                _ => None,
            }
        });
        if budgeted && cost_micro.is_none() {
            return Err(failure("cost_unavailable","Endpoint did not report cost. Set input_price_per_million and output_price_per_million for this model in ~/.ronin/config.toml and enable usage reporting."));
        }
        let mut events = Vec::new();
        for call in self.calls.into_values() {
            events.push(Event::ToolCall {
                tool_call_id: if call.id.is_empty() {
                    format!("call_{}", Uuid::new_v4())
                } else {
                    call.id
                },
                tool_name: call.name,
                args: call.arguments,
            });
        }
        if !self.fields.is_empty() {
            events.push(Event::ReasoningData {
                fields: self.fields,
            });
        }
        events.push(Event::Done {
            message_id: None,
            usage: self.usage,
            cost_micro,
            finish_reason,
        });
        Ok(events)
    }
}

fn incomplete() -> AgentLoopError {
    failure(
        "stream_incomplete",
        "Endpoint stream ended before completion.",
    )
}

async fn read_response(
    response: Response,
    tx: &Sender,
    model: &Model,
    budgeted: bool,
) -> Result<(), AgentLoopError> {
    let mut chunks = response.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut round = Round::default();
    let mut plain = None;
    let mut body = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let Ok(bytes) = chunk else {
            return Err(incomplete());
        };
        if plain.is_none() {
            plain = bytes
                .iter()
                .find(|byte| !byte.is_ascii_whitespace())
                .map(|byte| *byte == b'{');
        }
        if plain == Some(true) {
            body.extend_from_slice(&bytes);
            continue;
        }
        for frame in decoder.push(&bytes) {
            let Some(data) = frame.data else { continue };
            if data.trim() == "[DONE]" {
                round.done = true;
                break;
            }
            if data.trim().is_empty() {
                continue;
            }
            let Ok(chunk) = serde_json::from_str::<Value>(&data) else {
                return Err(incomplete());
            };
            match round.consume(&chunk) {
                Ok(events) => {
                    for event in events {
                        if tx.send(Ok(event)).await.is_err() {
                            return Ok(());
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if round.done {
            break;
        }
    }
    if plain == Some(true) {
        let Ok(chunk) = serde_json::from_slice::<Value>(&body) else {
            return Err(incomplete());
        };
        match round.consume(&chunk) {
            Ok(events) => {
                for event in events {
                    let _ = tx.send(Ok(event)).await;
                }
            }
            Err(error) => return Err(error),
        }
    }
    match round.finish(model, budgeted) {
        Ok(events) => {
            for event in events {
                let _ = tx.send(Ok(event)).await;
            }
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

#[cfg(test)]
#[path = "endpoints_tests.rs"]
mod tests;
