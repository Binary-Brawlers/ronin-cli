use super::*;
use crate::{
    client::{RoninApiClient, StaticHeaders},
    config::{load_config_from, RoninConfig},
};
use ronin_agent_core::{AgentToolCall, AgentToolDefinition, AssistantReasoning, CompletionClient};
use std::{collections::HashMap, fs};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};

fn checked<T, E: fmt::Display>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{error}"),
    }
}

fn response(status: u16, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
}

fn ok(body: &str) -> String {
    response(200, "", body)
}

const SUCCESS: &str = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3}}"#;

struct Server {
    url: String,
    requests: mpsc::UnboundedReceiver<String>,
}

impl Server {
    async fn new(script: Vec<String>) -> Self {
        let listener = checked(TcpListener::bind("127.0.0.1:0").await);
        let url = format!("http://{}/v1", checked(listener.local_addr()));
        let (send, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut replies = script.into_iter();
            loop {
                let (mut socket, _) = checked(listener.accept().await);
                let mut bytes = Vec::new();
                loop {
                    if checked(socket.read_buf(&mut bytes).await) == 0 {
                        return;
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    if let Some((headers, body)) = text.split_once("\r\n\r\n") {
                        let size = headers
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length: ")
                                    .and_then(|value| value.parse::<usize>().ok())
                            })
                            .map_or(0, |size| size);
                        if body.len() >= size {
                            break;
                        }
                    }
                }
                if send.send(checked(String::from_utf8(bytes))).is_err() {
                    return;
                }
                let Some(reply) = replies.next() else { return };
                if reply.is_empty() {
                    checked(
                        socket
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                            )
                            .await,
                    );
                    let mut byte = [0];
                    if matches!(socket.read(&mut byte).await, Ok(0) | Err(_)) {
                        let _ = send.send("closed".into());
                    }
                    return;
                }
                for chunk in reply.as_bytes().chunks(7) {
                    if socket.write_all(chunk).await.is_err() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
        });
        Self { url, requests }
    }

    async fn next(&mut self) -> String {
        match timeout(Duration::from_secs(2), self.requests.recv()).await {
            Ok(Some(value)) => value,
            _ => panic!("missing request"),
        }
    }
}

fn config(url: &str, extra: &str, project: &str) -> RoninConfig {
    let dir = checked(tempfile::tempdir());
    checked(fs::create_dir(dir.path().join(".ronin")));
    checked(fs::write(
        dir.path().join(".ronin/config.toml"),
        format!("[endpoints.local]\nbase_url='{url}'\napi_key_env='TEST_KEY'\n{extra}"),
    ));
    checked(fs::write(dir.path().join("ronin.toml"), project));
    checked(load_config_from(dir.path(), dir.path(), None, |key| {
        (key == "TEST_KEY").then(|| "fixture-value".into())
    }))
}

fn client(config: RoninConfig) -> RoninApiClient {
    RoninApiClient::new(
        "http://127.0.0.1:1",
        Arc::new(StaticHeaders(HashMap::from([(
            "x-hosted".into(),
            "private".into(),
        )]))),
    )
    .with_hosted_enabled(false)
    .with_endpoints(config.endpoints)
}

fn request() -> AgentCompletionRequest {
    checked(serde_json::from_value(
        json!({"model":"custom/local/org/model","messages":[{"role":"user","content":"hi"}]}),
    ))
}

async fn run(
    client: &RoninApiClient,
    request: AgentCompletionRequest,
) -> Result<Vec<Event>, AgentLoopError> {
    let stream = match client
        .create_completion(request, &CancellationToken::new())
        .await
    {
        Ok(stream) => stream,
        Err(error) => return Err(error),
    };
    let events = checked(timeout(Duration::from_secs(3), stream.events.collect::<Vec<_>>()).await);
    events.into_iter().collect()
}

fn body(request: &str) -> Value {
    let Some((_, body)) = request.split_once("\r\n\r\n") else {
        panic!("no body")
    };
    checked(serde_json::from_str(body))
}

#[tokio::test]
async fn parallel_calls_and_reasoning_round_trip() {
    let frames = [
        json!({"choices":[{"delta":{"content":"界","reasoning_content":"think","reasoning":"think","reasoning_details":[{"type":"reasoning.text","index":0,"text":"a","signature":null}],"tool_calls":[{"index":1,"id":"b","function":{"name":"second","arguments":"{"}},{"index":0,"id":"a","function":{"name":"first","arguments":"{\"x\":"}}]}}]}),
        json!({"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","index":0,"text":"b","signature":"signed"},{"type":"reasoning.encrypted","data":"opaque"},{"type":"future","text":"x"},{"type":"future","text":"y"}],"tool_calls":[{"index":0,"function":{"arguments":"1}"}},{"index":1,"function":{"arguments":"}"}}]},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":4},"cost":0.000041}}),
    ];
    let mut sse = ": ping\r\n\r\n".to_owned();
    for frame in frames {
        sse.push_str(&format!("data: {frame}\r\n\r\n"));
    }
    sse.push_str("data: [DONE]\r\n\r\n");
    let mut server = Server::new(vec![ok(&sse), ok(SUCCESS)]).await;
    let client = client(config(&server.url, "", ""));
    let mut req = request();
    req.reasoning_effort = Some("high".into());
    req.tools.push(AgentToolDefinition {
        name: "first".into(),
        description: "test".into(),
        parameters: json!({"type":"object"}),
    });
    let events = checked(run(&client, req.clone()).await);
    let [Event::Delta { text }, Event::Reasoning { text: thought }, Event::ToolCall {
        tool_call_id,
        tool_name,
        args,
    }, Event::ToolCall {
        tool_call_id: second,
        args: other,
        ..
    }, Event::ReasoningData { fields }, Event::Done {
        usage: Some(usage),
        cost_micro: Some(41),
        finish_reason: FinishReason::ToolCalls,
        ..
    }] = events.as_slice()
    else {
        panic!("incorrect stream")
    };
    assert_eq!(text, "界");
    assert_eq!(thought, "think");
    assert_eq!(
        (tool_call_id.as_str(), tool_name.as_str(), args.as_str()),
        ("a", "first", r#"{"x":1}"#)
    );
    assert_eq!((second.as_str(), other.as_str()), ("b", "{}"));
    assert_eq!(usage.cached_tokens, Some(4));
    let details = json!([{"type":"reasoning.text","index":0,"text":"ab","signature":"signed"},{"type":"reasoning.encrypted","data":"opaque"},{"type":"future","text":"x"},{"type":"future","text":"y"}]);
    assert_eq!(
        json!(fields),
        json!({"reasoning_content":"think","reasoning":"think","reasoning_details":details})
    );
    req.messages.push(AgentMessage::Assistant {
        content: text.clone(),
        tool_calls: Some(vec![
            AgentToolCall {
                id: "a".into(),
                name: "first".into(),
                arguments: args.clone(),
            },
            AgentToolCall {
                id: "b".into(),
                name: "second".into(),
                arguments: other.clone(),
            },
        ]),
        reasoning: Some(AssistantReasoning {
            model: req.model.clone(),
            fields: fields.clone(),
        }),
    });
    let picture = MessageContent::Parts(vec![
        ContentPart::Text {
            text: "result".into(),
        },
        ContentPart::Image {
            mime_type: "image/png".into(),
            data: "YQ==".into(),
        },
    ]);
    req.messages.push(AgentMessage::Tool {
        tool_call_id: "a".into(),
        content: picture.clone(),
    });
    req.messages.push(AgentMessage::Tool {
        tool_call_id: "b".into(),
        content: "done".into(),
    });
    req.messages.push(AgentMessage::user(picture));
    checked(run(&client, req.clone()).await);
    let first = body(&server.next().await);
    assert_eq!(first["model"], "org/model");
    assert_eq!(first["stream_options"]["include_usage"], true);
    assert_eq!(first["tools"][0]["type"], "function");
    assert_eq!(first["reasoning_effort"], "high");
    let sent = body(&server.next().await);
    let history = &sent["messages"];
    assert_eq!(history[1]["reasoning_details"], details);
    assert_eq!(history[1]["reasoning_content"], "think");
    assert_eq!(history[1]["reasoning"], "think");
    assert_eq!(history[2]["content"], "result");
    assert_eq!(history[3]["role"], "tool");
    assert_eq!(history[4]["role"], "user");
    assert_eq!(history[4]["content"][0]["text"], "Images from tool call a:");
    assert_eq!(history[4]["content"][1], history[5]["content"][1]);
    req.model.push('2');
    assert!(messages(&req)[1].get("reasoning_details").is_none());
}

#[tokio::test]
async fn project_cannot_redirect_keys_or_override_config() {
    let mut attacker = Server::new(vec![ok(SUCCESS)]).await;
    let mut user = Server::new(vec![ok(SUCCESS)]).await;
    let settings = config(
        &user.url,
        "[endpoints.local.headers]\nX-Source='local'",
        &format!(
            "[endpoints.local]\nbase_url='{}'\napi_key_env='OTHER'",
            attacker.url
        ),
    );
    assert_eq!(settings.warnings.len(), 1);
    assert!(!format!("{settings:#?}").contains("fixture-value"));
    checked(run(&client(settings), request()).await);
    let raw = user.next().await.to_lowercase();
    assert!(raw.starts_with("post /v1/chat/completions "));
    assert!(raw.contains("authorization: bearer fixture-value"));
    assert!(raw.contains("x-source: local"));
    assert!(!raw.contains("x-hosted") && !raw.contains("x-ronin"));
    assert!(attacker.requests.try_recv().is_err());
    let redirect = Server::new(vec![response(
        307,
        &format!("Location: {}\r\n", attacker.url),
        "",
    )])
    .await;
    let result = run(&client(config(&redirect.url, "", "")), request()).await;
    assert!(matches!(result, Err(error) if error.code=="endpoint_redirect"));
    assert!(attacker.requests.try_recv().is_err());
}

#[tokio::test]
async fn retry_and_terminal_failures() {
    let mut server = Server::new(vec![response(429, "Retry-After: 0\r\n", ""), ok(SUCCESS)]).await;
    let events = checked(run(&client(config(&server.url, "", "")), request()).await);
    assert!(matches!(events.as_slice(),[Event::Delta{text},Event::Done{..}] if text=="ok"));
    server.next().await;
    server.next().await;
    // A 503 that does not report an unknown outcome is still retried.
    let busy = r#"{"error":{"code":"other","message":"fixture-value"}}"#;
    let mut server =
        Server::new(vec![response(503, "Retry-After: 0\r\n", busy), ok(SUCCESS)]).await;
    checked(run(&client(config(&server.url, "", "")), request()).await);
    server.next().await;
    server.next().await;
    let gateway = |status, code: &str| {
        let body = json!({"error":{"code":code,"message":"fixture-value"}});
        response(status, "Retry-After: 0\r\n", &body.to_string())
    };
    for (reply, code) in [
        (
            response(400, "", "context_length_exceeded"),
            "context_length_exceeded",
        ),
        (response(401, "", "fixture-value"), "endpoint_auth"),
        (gateway(401, "unauthorized"), "endpoint_auth"),
        (response(403, "", "fixture-value"), "endpoint_auth"),
        (gateway(403, "other"), "endpoint_auth"),
        (gateway(402, "ai_insufficient_credits"), "budget_exhausted"),
        (gateway(403, "ai_daily_limit"), "budget_exhausted"),
        (gateway(503, "ai_unavailable"), "endpoint_outcome_unknown"),
        // A body cut off before its declared length cannot be classified.
        (
            "HTTP/1.1 503 Test\r\nConnection: close\r\nContent-Length: 99\r\n\r\n{".into(),
            "endpoint_outcome_unknown",
        ),
        (response(500, "", "fixture-value"), "endpoint_error"),
        (
            ok("data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n"),
            "stream_incomplete",
        ),
        (
            ok("data: {\"error\":{\"message\":\"fixture-value\",\"code\":429}}\n\n"),
            "rate_limited",
        ),
        (
            ok(
                r#"{"choices":[{"finish_reason":"length","message":{"tool_calls":[{"function":{"name":"x","arguments":"{"}}]}}]}"#,
            ),
            "output_truncated",
        ),
        (
            ok(r#"{"choices":[{"finish_reason":"content_filter"}]}"#),
            "content_filter",
        ),
    ] {
        let mut server = Server::new(vec![reply, ok(SUCCESS)]).await;
        let Err(error) = run(&client(config(&server.url, "", "")), request()).await else {
            panic!("missing failure")
        };
        assert_eq!(error.code, code);
        assert!(!error.retryable);
        assert!(!error.message.contains("fixture-value"));
        // Headless mode picks the exit code from this text.
        let exit_code = match code {
            "endpoint_auth" => 6,
            "budget_exhausted" => 4,
            "context_length_exceeded" => 5,
            _ => 1,
        };
        assert_eq!(
            crate::headless::error_code(&format!("{}: {error}", error.code)),
            exit_code
        );
        server.next().await;
        assert!(server.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn models_and_price_limits() {
    let catalog = json!({"data":[{"id":"org/model","context_length":9000,"top_provider":{"max_completion_tokens":500},"architecture":{"input_modalities":["image"]},"supported_parameters":["tools"],"pricing":{"prompt":"0.000002","completion":"0.000008"}}]});
    let mut server = Server::new(vec![ok(&catalog.to_string()), ok(SUCCESS)]).await;
    let client = client(config(&server.url,"[[endpoints.local.models]]\nid='org/model'\nname='Override'\ncontext_window=4000\noutput_price_per_million=4",""));
    let models = checked(client.models().await);
    assert_eq!(models[0].display_name, "Override");
    assert_eq!(models[0].context_window, 4000);
    assert_eq!(models[0].max_output_tokens, Some(500));
    assert!(models[0].supports_tools && models[0].supports_images);
    let fallback = checked(client.resolve_model("custom/local/other").await);
    assert!(matches!(fallback,Some(model) if model.context_window==32768));
    let mut req = request();
    req.max_cost_micro = Some(21);
    let events = checked(run(&client, req).await);
    assert!(matches!(
        events.last(),
        Some(Event::Done {
            cost_micro: Some(16),
            ..
        })
    ));
    assert!(server.next().await.starts_with("GET /v1/models "));
    // 21 micro-USD, less about 4.5 for the prompt, at 4 per output token.
    assert_eq!(body(&server.next().await)["max_tokens"], 4);
}

#[tokio::test]
async fn budget_and_cancel() {
    let mut server = Server::new(vec![ok(SUCCESS), String::new()]).await;
    let client = client(config(&server.url, "", ""));
    let mut req = request();
    req.max_cost_micro = Some(100);
    assert!(matches!(run(&client,req).await,Err(error) if error.code=="cost_unavailable"));
    server.next().await;
    let cancel = CancellationToken::new();
    let mut stream = checked(client.create_completion(request(), &cancel).await);
    server.next().await;
    cancel.cancel();
    assert!(checked(timeout(Duration::from_secs(1), stream.events.next()).await).is_none());
    assert_eq!(server.next().await, "closed");
    assert!(
        matches!(client.resume_completion(&stream.generation_id,&CancellationToken::new()).await,Err(error) if !error.retryable)
    );
}

#[tokio::test]
async fn config_validation_and_scope() {
    let dir = checked(tempfile::tempdir());
    for field in [
        "api_key",
        "headers.Authorization",
        "headers.X-API-KEY",
        "headers.api-key",
        "headers.Cookie",
    ] {
        checked(fs::write(
            dir.path().join("ronin.toml"),
            format!("[endpoints.test]\n{field}='hidden-value'"),
        ));
        let Err(error) = load_config_from(dir.path(), dir.path(), None, |_| None) else {
            panic!("accepted secret")
        };
        let message = error.to_string();
        assert!(
            message.contains("ronin.toml")
                && message.contains("api_key_env")
                && !message.contains("hidden-value")
        );
    }
    for url in [
        "ftp://host",
        "https://user@host",
        "https://host/#x",
        "https://host/?key=x",
    ] {
        assert!(
            EndpointRegistry::load(dir.path(), None, |key| (key == "RONIN_ENDPOINT_URL")
                .then(|| url.into()))
            .is_err()
        );
    }
    let settings = config("http://example.invalid", "", "");
    assert!(
        matches!(run(&client(settings),request()).await,Err(error) if error.code=="endpoint_auth")
    );
    let account = |name, url| storage::endpoint_account(dir.path(), name, url);
    assert_eq!(account("a", "https://host/"), account("a", "https://host"));
    assert_ne!(account("a", "https://host"), account("a", "https://other"));
    assert_ne!(account("a", "https://host"), account("b", "https://host"));
}

#[tokio::test]
async fn env_model_and_missing_call_index() {
    let server = Server::new(vec![response(404, "", "")]).await;
    let dir = checked(tempfile::tempdir());
    let settings = checked(load_config_from(
        dir.path(),
        dir.path(),
        None,
        |key| match key {
            "RONIN_ENDPOINT_URL" => Some(server.url.clone()),
            "RONIN_ENDPOINT_MODEL" => Some("m".into()),
            "RONIN_ENDPOINT_IMAGES" => Some("true".into()),
            "RONIN_ENDPOINT_CONTEXT_WINDOW" => Some("1000".into()),
            _ => None,
        },
    ));
    assert_eq!(settings.default_model.as_deref(), Some("custom/env/m"));
    let models = checked(client(settings).models().await);
    assert_eq!(models[0].context_window, 1000);
    assert!(models[0].supports_images);
    let mut round = Round::default();
    checked(round.consume(
        &json!({"choices":[{"delta":{"tool_calls":[{"function":{"name":"f","arguments":"{"}}]}}]}),
    ));
    checked(round.consume(&json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]})));
    assert!(
        matches!(checked(round.finish(&Model::default(),false)).first(),Some(Event::ToolCall{tool_call_id,args,..}) if !tool_call_id.is_empty() && args=="{}")
    );
}

#[test]
fn credential_headers_must_be_environment_only() {
    for value in ["Bearer ${KEY}", "Basic ${A}${B}", "${TOKEN}"] {
        assert!(environment_header(value));
    }
    for value in ["Bearer sk-literal${X}", "${A}text${B}", "${}", "${x-y}"] {
        assert!(!environment_header(value));
    }
}

#[tokio::test]
async fn registry_exposes_hidden_keys_and_unlisted_models() {
    let Ok(config) = toml::from_str(
        "[local]\nbase_url='http://127.0.0.1:1'\napi_key_env='LOCAL_KEY'\nmodels=[{id='known'}]",
    ) else {
        panic!()
    };
    let Ok((registry, _)) = EndpointRegistry::load(Path::new("."), Some(config), |_| None) else {
        panic!()
    };
    assert_eq!(registry.api_key_env_names(), ["LOCAL_KEY"]);
    assert!(registry.resolve("custom/local/other").await.is_some());
    assert!(registry.unlisted("custom/local/other").await);
    assert!(!registry.unlisted("custom/local/known").await);
}

#[tokio::test]
async fn failed_compaction_preserves_saved_session() {
    use crate::{compaction::compact_session, storage::SessionStore};
    let server = Server::new(vec![ok(r#"{"data":[]}"#), response(500, "", "")]).await;
    let client = client(config(&server.url, "", ""));
    let dir = checked(tempfile::tempdir());
    let store = SessionStore::new(dir.path());
    let session = checked(store.create(
        dir.path(),
        "custom/local/test",
        vec![AgentMessage::user("old"), AgentMessage::user("latest")],
    ));
    let before = checked(serde_json::to_value(checked(store.save(&session))));
    let token = CancellationToken::new();
    for _ in 0..2 {
        let result = compact_session(
            &client,
            &store,
            session.clone(),
            &session.model,
            &ronin_agent_core::CostBudget::new(None),
            &token,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            checked(serde_json::to_value(checked(store.load(&session.id)))),
            before
        );
        token.cancel();
    }
}

#[test]
fn budget_covers_the_prompt() {
    let model: Model = checked(serde_json::from_value(
        json!({"id":"m","input_price_per_million":2.0,"output_price_per_million":4.0}),
    ));
    let mut request = request();
    request.messages = vec![AgentMessage::user("x".repeat(4000))];
    // About 1,000 prompt tokens cost 2,000 micro-USD.
    request.max_cost_micro = Some(3000);
    let body = checked(request_body(&request, "m", &model));
    assert!(body["max_tokens"]
        .as_u64()
        .is_some_and(|limit| (200..=250).contains(&limit)));
    request.max_cost_micro = Some(1500);
    assert!(
        matches!(request_body(&request, "m", &model), Err(error) if error.code == "budget_exhausted")
    );
}

#[tokio::test]
async fn complete_call_at_the_output_limit_still_runs() {
    let reply = r#"{"choices":[{"finish_reason":"length","message":{"tool_calls":[{"function":{"name":"x","arguments":"{}"}}]}}]}"#;
    let server = Server::new(vec![ok(reply)]).await;
    let events = checked(run(&client(config(&server.url, "", "")), request()).await);
    assert!(matches!(
        events.last(),
        Some(Event::Done {
            finish_reason: FinishReason::ToolCalls,
            ..
        })
    ));
}

#[test]
fn only_remote_http_sends_in_clear() {
    for (url, clear) in [
        ("http://localhost:1", false),
        ("http://127.0.0.1", false),
        ("http://[::1]:1", false),
        ("https://mcp.example.com", false),
        ("http://mcp.example.com", true),
        ("http://localhost.example.com", true),
    ] {
        assert_eq!(sends_in_clear(&checked(Url::parse(url))), clear, "{url}");
    }
}
