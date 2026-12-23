use async_trait::async_trait;
use futures::{stream, StreamExt};
use ronin_agent_core::*;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct Scripted {
    stall: bool,
    rounds: Mutex<Vec<Vec<GenerationStreamEvent>>>,
    requests: Mutex<Vec<AgentCompletionRequest>>,
}
#[async_trait]
impl CompletionClient for Scripted {
    async fn create_completion(
        &self,
        request: AgentCompletionRequest,
        _: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        match self.requests.lock() {
            Ok(mut requests) => requests.push(request),
            Err(error) => panic!("requests mutex poisoned: {error}"),
        }
        let round = match self.rounds.lock() {
            Ok(mut rounds) => rounds.remove(0),
            Err(error) => panic!("rounds mutex poisoned: {error}"),
        };
        let events = stream::iter(round.into_iter().map(Ok));
        Ok(CompletionStream {
            generation_id: "g".into(),
            events: if self.stall {
                Box::pin(events.chain(stream::pending()))
            } else {
                Box::pin(events)
            },
        })
    }
    async fn resume_completion(
        &self,
        _: &str,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        self.create_completion(
            AgentCompletionRequest {
                model: String::new(),
                messages: vec![],
                tools: vec![],
                web_search: None,
                session_id: None,
                cache_control: None,
                max_output_tokens: None,
                max_cost_micro: None,
                reasoning_effort: None,
                temperature: None,
            },
            cancel,
        )
        .await
    }
    async fn stop_generation(&self, _: &str) -> Result<(), AgentLoopError> {
        Ok(())
    }
}

struct EchoTool;
#[async_trait]
impl AgentTool for EchoTool {
    fn definition(&self) -> AgentToolDefinition {
        AgentToolDefinition {
            name: "echo".into(),
            description: String::new(),
            parameters: serde_json::json!({"type":"object"}),
        }
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Read
    }
    async fn execute(&self, args: &serde_json::Value, _: &CancellationToken) -> ToolResult {
        match args["value"].as_str() {
            Some(value) => ToolResult::ok(value),
            None => panic!("missing echo value"),
        }
    }
}

fn loop_options(client: Arc<Scripted>) -> AgentLoopOptions {
    AgentLoopOptions {
        client,
        model: "m".into(),
        messages: vec![AgentMessage::user("go")],
        tools: vec![Arc::new(EchoTool)],
        max_rounds: 5,
        budget: Arc::new(CostBudget::new(None)),
        supports_images: false,
        hooks: None,
        reasoning_effort: None,
        temperature: None,
        max_output_tokens: None,
        context_window: None,
        context_limit_ratio: 0.9,
        session_id: None,
        cache_control: true,
        web_search: false,
        authorizer: None,
        cancel: CancellationToken::new(),
        resume_generation_id: None,
        on_event: None,
        on_checkpoint: None,
    }
}

async fn run_loop(options: AgentLoopOptions) -> AgentLoopResult {
    match run_agent_loop(options).await {
        Ok(result) => result,
        Err(error) => panic!("agent loop failed: {error}"),
    }
}

#[tokio::test]
async fn executes_tool_round_then_completes() {
    let client = Arc::new(Scripted {
        stall: false,
        requests: Mutex::new(vec![]),
        rounds: Mutex::new(vec![
            vec![
                GenerationStreamEvent::ToolCall {
                    tool_call_id: "1".into(),
                    tool_name: "echo".into(),
                    args: "{\"value\":\"ok\"}".into(),
                },
                GenerationStreamEvent::Done {
                    message_id: None,
                    usage: None,
                    cost_micro: Some(5),
                    finish_reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                GenerationStreamEvent::Citation {
                    url: "https://example.com/source".into(),
                    title: "Example".into(),
                    content: None,
                },
                GenerationStreamEvent::Citation {
                    url: "https://example.com/source".into(),
                    title: "Duplicate".into(),
                    content: None,
                },
                GenerationStreamEvent::Delta {
                    text: "finished".into(),
                },
                GenerationStreamEvent::Done {
                    message_id: None,
                    usage: None,
                    cost_micro: Some(7),
                    finish_reason: FinishReason::Complete,
                },
            ],
        ]),
    });
    let result = run_loop(loop_options(client)).await;
    assert_eq!(result.final_text, "finished");
    assert_eq!(result.cost_micro, 12);
    assert_eq!(result.stop_reason, AgentStopReason::Complete);
    assert_eq!(result.sources.len(), 1);
    assert!(
        matches!(result.messages[2], AgentMessage::Tool { ref content, .. } if content.text() == "ok")
    );
}

struct OneAnswer;

#[async_trait]
impl UserQuestioner for OneAnswer {
    async fn ask(
        &self,
        questions: Vec<UserQuestion>,
        _: &CancellationToken,
    ) -> Result<Vec<UserAnswer>, String> {
        Ok(vec![UserAnswer {
            question_id: questions[0].id.clone(),
            selected_option_ids: vec!["yes".into()],
            other_text: None,
        }])
    }
}

#[tokio::test]
async fn interaction_call_defers_sibling_tools() {
    let client = Arc::new(Scripted {
        stall: false,
        requests: Mutex::new(vec![]),
        rounds: Mutex::new(vec![
            vec![
                GenerationStreamEvent::ToolCall {
                    tool_call_id: "echo-call".into(),
                    tool_name: "echo".into(),
                    args: "{\"value\":\"must not run\"}".into(),
                },
                GenerationStreamEvent::ToolCall {
                    tool_call_id: "question-call".into(),
                    tool_name: "ask_user".into(),
                    args: serde_json::json!({
                        "questions": [{
                            "id": "confirm",
                            "header": "Confirm",
                            "question": "Continue?",
                            "options": [
                                { "id": "yes", "label": "Yes" },
                                { "id": "no", "label": "No" }
                            ]
                        }]
                    })
                    .to_string(),
                },
                GenerationStreamEvent::Done {
                    message_id: None,
                    usage: None,
                    cost_micro: Some(1),
                    finish_reason: FinishReason::ToolCalls,
                },
            ],
            vec![GenerationStreamEvent::Done {
                message_id: None,
                usage: None,
                cost_micro: Some(1),
                finish_reason: FinishReason::Complete,
            }],
        ]),
    });
    let result = run_loop(AgentLoopOptions {
        client,
        model: "m".into(),
        messages: vec![AgentMessage::user("go")],
        tools: vec![
            Arc::new(EchoTool),
            create_ask_user_tool(Arc::new(OneAnswer)),
        ],
        max_rounds: 5,
        budget: Arc::new(CostBudget::new(None)),
        supports_images: false,
        hooks: None,
        reasoning_effort: None,
        temperature: None,
        max_output_tokens: None,
        context_window: None,
        context_limit_ratio: 0.9,
        session_id: None,
        cache_control: false,
        web_search: false,
        authorizer: None,
        cancel: CancellationToken::new(),
        resume_generation_id: None,
        on_event: None,
        on_checkpoint: None,
    })
    .await;
    assert!(matches!(
        &result.messages[2],
        AgentMessage::Tool { content, .. } if content.text().contains("deferred_for_user_input")
    ));
    assert!(matches!(
        &result.messages[3],
        AgentMessage::Tool { content, .. } if content.text().contains("selectedOptionIds")
    ));
}

#[tokio::test]
async fn resumed_pending_interaction_is_represented_and_completed() {
    let client = Arc::new(Scripted {
        stall: false,
        requests: Mutex::new(vec![]),
        rounds: Mutex::new(vec![vec![GenerationStreamEvent::Done {
            message_id: None,
            usage: None,
            cost_micro: Some(1),
            finish_reason: FinishReason::Complete,
        }]]),
    });
    let pending = AgentToolCall {
        id: "question-call".into(),
        name: "ask_user".into(),
        arguments: serde_json::json!({
            "questions": [{
                "id": "confirm",
                "header": "Confirm",
                "question": "Continue?",
                "options": [
                    { "id": "yes", "label": "Yes" },
                    { "id": "no", "label": "No" }
                ]
            }]
        })
        .to_string(),
    };
    let result = run_loop(AgentLoopOptions {
        client,
        model: "m".into(),
        messages: vec![
            AgentMessage::user("go"),
            AgentMessage::Assistant {
                content: String::new(),
                reasoning: None,
                tool_calls: Some(vec![pending]),
            },
        ],
        tools: vec![create_ask_user_tool(Arc::new(OneAnswer))],
        max_rounds: 2,
        budget: Arc::new(CostBudget::new(None)),
        supports_images: false,
        hooks: None,
        reasoning_effort: None,
        temperature: None,
        max_output_tokens: None,
        context_window: None,
        context_limit_ratio: 0.9,
        session_id: None,
        cache_control: false,
        web_search: false,
        authorizer: None,
        cancel: CancellationToken::new(),
        resume_generation_id: None,
        on_event: None,
        on_checkpoint: None,
    })
    .await;
    assert!(matches!(
        &result.messages[2],
        AgentMessage::Tool { content, .. } if content.text().contains("selectedOptionIds")
    ));
}

#[tokio::test]
async fn budget_stops_between_rounds() {
    let client = Arc::new(Scripted {
        stall: false,
        requests: Mutex::new(vec![]),
        rounds: Mutex::new(vec![vec![
            GenerationStreamEvent::ToolCall {
                tool_call_id: "1".into(),
                tool_name: "echo".into(),
                args: "{}".into(),
            },
            GenerationStreamEvent::Done {
                message_id: None,
                usage: None,
                cost_micro: Some(10),
                finish_reason: FinishReason::ToolCalls,
            },
        ]]),
    });
    let result = run_loop(AgentLoopOptions {
        client: client.clone(),
        model: "m".into(),
        messages: vec![AgentMessage::user("go")],
        tools: vec![],
        max_rounds: 5,
        budget: Arc::new(CostBudget::new(Some(10))),
        supports_images: false,
        hooks: None,
        reasoning_effort: None,
        temperature: None,
        max_output_tokens: None,
        context_window: None,
        context_limit_ratio: 0.9,
        session_id: None,
        cache_control: false,
        web_search: false,
        authorizer: None,
        cancel: CancellationToken::new(),
        resume_generation_id: None,
        on_event: None,
        on_checkpoint: None,
    })
    .await;
    match client.requests.lock() {
        Ok(requests) => assert_eq!(requests[0].max_cost_micro, Some(10)),
        Err(error) => panic!("requests mutex poisoned: {error}"),
    }
    assert_eq!(result.stop_reason, AgentStopReason::BudgetExhausted);
}

fn scripted_round(events: Vec<GenerationStreamEvent>, stall: bool) -> Arc<Scripted> {
    Arc::new(Scripted {
        stall,
        requests: Mutex::new(vec![]),
        rounds: Mutex::new(vec![events]),
    })
}

#[tokio::test]
async fn cancelling_a_stalled_stream_preserves_only_received_text() {
    for text in ["", "partial"] {
        let mut events = Vec::new();
        let mut history = vec![AgentMessage::user("go")];
        if !text.is_empty() {
            events.push(GenerationStreamEvent::Delta { text: text.into() });
            history.push(AgentMessage::Assistant {
                content: text.into(),
                reasoning: None,
                tool_calls: None,
            });
        }
        let options = loop_options(scripted_round(events, true));
        let cancel = options.cancel.clone();
        let mut future = Box::pin(run_loop(options));
        assert!(futures::poll!(&mut future).is_pending());
        cancel.cancel();
        let result = match tokio::time::timeout(std::time::Duration::from_secs(1), future).await {
            Ok(result) => result,
            Err(_) => panic!("cancelled loop still waiting for stream"),
        };
        assert_eq!(result.stop_reason, AgentStopReason::Aborted);
        assert_eq!(result.final_text, text);
        assert_eq!(result.messages, history);
    }
}

#[tokio::test]
async fn dropping_a_stalled_loop_releases_the_stop_listener() {
    let client = scripted_round(vec![], true);
    let mut future = Box::pin(run_agent_loop(loop_options(client.clone())));
    assert!(futures::poll!(&mut future).is_pending());
    drop(future);
    assert_listener_released(&client).await;
}

#[tokio::test]
async fn stream_error_releases_the_stop_listener() {
    let client = scripted_round(
        vec![GenerationStreamEvent::Error {
            code: "failed".into(),
            message: "stream failed".into(),
            retryable: false,
        }],
        false,
    );
    match run_agent_loop(loop_options(client.clone())).await {
        Err(error) => assert_eq!(error.code, "failed"),
        Ok(_) => panic!("stream error was ignored"),
    }
    assert_listener_released(&client).await;
}

async fn assert_listener_released(client: &Arc<Scripted>) {
    // Tokio may need more than one scheduler turn to drop the aborted task.
    let released = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while Arc::strong_count(client) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(released.is_ok(), "stop listener retained the client");
}

#[tokio::test]
async fn empty_finishes_leave_history_unchanged() {
    for (finish_reason, expected) in [
        (FinishReason::Complete, AgentStopReason::Complete),
        (FinishReason::Stopped, AgentStopReason::Stopped),
    ] {
        let done = GenerationStreamEvent::Done {
            message_id: None,
            usage: None,
            cost_micro: None,
            finish_reason,
        };
        let result = run_loop(loop_options(scripted_round(vec![done], false))).await;
        assert_eq!(result.stop_reason, expected);
        assert_eq!(result.messages, vec![AgentMessage::user("go")]);
    }
}

#[tokio::test]
async fn cancellation_answers_remaining_new_and_pending_calls_without_replaying_them() {
    let calls: Vec<_> = ["first", "second", "third"]
        .into_iter()
        .map(|id| AgentToolCall {
            id: id.into(),
            name: "echo".into(),
            arguments: serde_json::json!({"value": id}).to_string(),
        })
        .collect();
    let mut events: Vec<_> = calls
        .iter()
        .map(|call| GenerationStreamEvent::ToolCall {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            args: call.arguments.clone(),
        })
        .collect();
    events.push(GenerationStreamEvent::Done {
        message_id: None,
        usage: None,
        cost_micro: None,
        finish_reason: FinishReason::ToolCalls,
    });
    let assistant = AgentMessage::Assistant {
        content: String::new(),
        reasoning: None,
        tool_calls: Some(calls),
    };
    for pending in [false, true] {
        let mut options = loop_options(scripted_round(events.clone(), false));
        options.max_rounds = 1;
        if pending {
            options.messages.push(assistant.clone());
        }
        let cancel = options.cancel.clone();
        options.on_event = Some(Arc::new(move |event| {
            if let AgentLoopEvent::ToolEnd(_, _, _, id, ..) = event {
                assert_eq!(id, "first");
                cancel.cancel();
            }
        }));
        let result = run_loop(options).await;
        assert_eq!(result.stop_reason, AgentStopReason::Aborted);
        assert_eq!(
            result.messages,
            vec![
                AgentMessage::user("go"),
                assistant.clone(),
                AgentMessage::Tool {
                    tool_call_id: "first".into(),
                    content: "first".into(),
                },
                AgentMessage::Tool {
                    tool_call_id: "second".into(),
                    content: "Cancelled by user.".into(),
                },
                AgentMessage::Tool {
                    tool_call_id: "third".into(),
                    content: "Cancelled by user.".into(),
                },
            ]
        );

        let mut next = loop_options(scripted_round(vec![], false));
        next.messages = result.messages;
        next.messages.push(AgentMessage::user("next prompt"));
        next.on_event = Some(Arc::new(|event| {
            if let AgentLoopEvent::ToolStart(_, _, id) = event {
                panic!("replayed tool call {id}");
            }
        }));
        assert_eq!(run_loop(next).await.stop_reason, AgentStopReason::Complete);
    }
}

#[test]
fn legacy_messages_keep_string_content() {
    let raw = r#"[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"tool","toolCallId":"a","content":"ok"}]"#;
    let messages = match serde_json::from_str::<Vec<AgentMessage>>(raw) {
        Ok(messages) => messages,
        Err(error) => panic!("{error}"),
    };
    assert!(matches!(serde_json::to_string(&messages), Ok(json) if json == raw));
}

fn tool_round(calls: &[(&str, &str, &str)]) -> Vec<GenerationStreamEvent> {
    let mut events: Vec<_> = calls
        .iter()
        .map(|&(id, name, args)| GenerationStreamEvent::ToolCall {
            tool_call_id: id.into(),
            tool_name: name.into(),
            args: args.into(),
        })
        .collect();
    events.push(GenerationStreamEvent::Done {
        message_id: None,
        usage: None,
        cost_micro: Some(2),
        finish_reason: FinishReason::ToolCalls,
    });
    events
}

#[tokio::test]
async fn reasoning_stays_with_its_round_in_history_and_requests() {
    let mut rounds = vec![];
    let mut expected = vec![];
    for id in ["one", "two", "final"] {
        let mut events = if id == "final" {
            vec![
                GenerationStreamEvent::Delta {
                    text: "done".into(),
                },
                GenerationStreamEvent::Done {
                    message_id: None,
                    usage: None,
                    cost_micro: None,
                    finish_reason: FinishReason::Complete,
                },
            ]
        } else {
            tool_round(&[(id, "echo", r#"{"value":"ok"}"#)])
        };
        let fields = serde_json::Map::from_iter([(
            "opaque".into(),
            serde_json::json!([id, {"signature":" a\nb "},null]),
        )]);
        events.insert(
            events.len() - 1,
            GenerationStreamEvent::ReasoningData {
                fields: fields.clone(),
            },
        );
        expected.push(AssistantReasoning {
            model: "m".into(),
            fields,
        });
        rounds.push(events);
    }
    let client = Arc::new(Scripted {
        stall: false,
        rounds: Mutex::new(rounds),
        requests: Mutex::new(vec![]),
    });
    let mut options = loop_options(client.clone());
    options.reasoning_effort = Some("high".into());
    let result = run_loop(options).await;
    let actual: Vec<_> = result
        .messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Assistant { reasoning, .. } => reasoning.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(actual, expected);
    let Ok(requests) = client.requests.lock() else {
        panic!("requests")
    };
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request.messages, result.messages[..1 + 2 * index]);
        assert_eq!(request.reasoning_effort.as_deref(), Some("high"));
    }
}

struct ImageTool(AgentToolKind);

#[async_trait]
impl AgentTool for ImageTool {
    fn definition(&self) -> AgentToolDefinition {
        AgentToolDefinition {
            name: "image".into(),
            ..EchoTool.definition()
        }
    }
    fn kind(&self) -> AgentToolKind {
        self.0
    }
    async fn describe_permission(
        &self,
        args: &serde_json::Value,
    ) -> Result<Option<ToolPermissionDescription>, String> {
        if args["invalid"] == true {
            return Err("invalid".into());
        }
        Ok(None)
    }
    async fn execute(&self, _: &serde_json::Value, _: &CancellationToken) -> ToolResult {
        let mut result = ToolResult::ok("picture");
        result.images.push(ToolImage {
            mime_type: "image/png".into(),
            data: "YQ==".into(),
        });
        result.metadata.cost_micro = Some(4);
        result
    }
}

#[tokio::test]
async fn tool_images_follow_capabilities_and_child_cost_is_not_charged_twice() {
    for supports_images in [true, false] {
        let mut options = loop_options(scripted_round(tool_round(&[("a", "image", "{}")]), false));
        options.max_rounds = 1;
        options.tools = vec![Arc::new(ImageTool(AgentToolKind::External))];
        options.authorizer = Some(Arc::new(Policy));
        options.supports_images = supports_images;
        let budget = Arc::new(CostBudget::new(Some(10)));
        options.budget = budget.clone();
        options.on_event = Some(Arc::new(move |event| {
            if let AgentLoopEvent::ToolEnd(_, _, error, _, _, _, images) = event {
                assert_eq!(error, !supports_images);
                assert_eq!(images.len(), 1);
            }
        }));
        let result = run_loop(options).await;
        assert_eq!(result.cost_micro, 6);
        assert_eq!(budget.remaining(), Some(8));
        let AgentMessage::Tool { content, .. } = &result.messages[2] else {
            panic!("missing tool result")
        };
        if supports_images {
            assert_eq!(
                content,
                &MessageContent::Parts(vec![
                    ContentPart::Text {
                        text: "picture".into()
                    },
                    ContentPart::Image {
                        mime_type: "image/png".into(),
                        data: "YQ==".into()
                    },
                ])
            );
        } else {
            assert!(!content.has_images());
            assert!(content.text().contains("cannot receive 1 image"));
        }
    }
}

struct Policy;

#[async_trait]
impl PermissionAuthorizer for Policy {
    async fn authorize(
        &self,
        _: &dyn AgentTool,
        _: &serde_json::Value,
        _: Option<&ToolPermissionDescription>,
        call_id: &str,
    ) -> bool {
        match call_id {
            "a" => true,
            "denied" => false,
            _ => panic!("unexpected permission request for {call_id}"),
        }
    }
}

#[async_trait]
impl ToolHooks for Policy {
    async fn before_tool(
        &self,
        _: &dyn AgentTool,
        _: &serde_json::Value,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        match id {
            "blocked" => Err("blocked".into()),
            "cancelled" => {
                cancel.cancel();
                futures::future::pending().await
            }
            _ => Ok(()),
        }
    }
    async fn after_tool(
        &self,
        _: &dyn AgentTool,
        _: &serde_json::Value,
        _: &str,
        _: &ToolResult,
        _: &CancellationToken,
    ) {
        panic!("rejected tool ran");
    }
}

#[tokio::test]
async fn each_rejection_has_one_ordered_result_and_event() {
    for calls in [
        vec![
            ("unknown", "missing", "{}"),
            ("bad", "image", "{"),
            ("blocked", "image", "{}"),
            ("invalid", "image", r#"{"invalid":true}"#),
            ("denied", "image", "{}"),
            ("cancelled", "image", "{}"),
            ("remaining", "image", "{}"),
        ],
        vec![("deferred", "image", "{}"), ("blocked", "ask_user", "{}")],
        vec![("unauthorized", "image", "{}")],
        vec![("stopped", "image", "{}")],
    ] {
        let mut round = tool_round(&calls);
        if calls[0].0 == "stopped" {
            if let Some(GenerationStreamEvent::Done { finish_reason, .. }) = round.last_mut() {
                *finish_reason = FinishReason::Stopped;
            }
        }
        let mut options = loop_options(scripted_round(round, false));
        options.tools = vec![
            Arc::new(ImageTool(AgentToolKind::External)),
            create_ask_user_tool(Arc::new(OneAnswer)),
        ];
        options.max_rounds = 1;
        if calls[0].0 != "unauthorized" {
            options.authorizer = Some(Arc::new(Policy));
        }
        options.hooks = Some(Arc::new(Policy));
        let log = Arc::new(Mutex::new(vec![]));
        let events = log.clone();
        options.on_event = Some(Arc::new(move |event| {
            let Ok(mut events) = events.lock() else {
                panic!("events")
            };
            match event {
                AgentLoopEvent::ToolRequested { call_id, .. } => events.push((call_id, None)),
                AgentLoopEvent::ToolRejected {
                    call_id, reason, ..
                } => events.push((call_id, Some(reason))),
                AgentLoopEvent::ToolStart(..) | AgentLoopEvent::ToolEnd(..) => {
                    panic!("unexpected execution")
                }
                _ => {}
            }
        }));
        let Ok(result) =
            tokio::time::timeout(std::time::Duration::from_secs(1), run_loop(options)).await
        else {
            panic!("hook stalled")
        };
        let Ok(events) = log.lock() else {
            panic!("events")
        };
        assert_eq!(events.len(), calls.len() * 2);
        assert_eq!(result.messages.len(), calls.len() + 2);
        for (index, (id, _, _)) in calls.iter().enumerate() {
            let AgentMessage::Tool {
                tool_call_id,
                content,
            } = &result.messages[index + 2]
            else {
                panic!("missing result")
            };
            assert_eq!(tool_call_id, id);
            assert_eq!(events[index * 2], (tool_call_id.clone(), None));
            assert_eq!(
                events[index * 2 + 1],
                (tool_call_id.clone(), Some(content.text().into_owned()))
            );
            let reason = match *id {
                "deferred" => "deferred_for_user_input",
                "unknown" => "Unknown tool",
                "bad" => "not valid JSON",
                "invalid" => "authorization failed",
                "blocked" => "blocked",
                "denied" | "unauthorized" => "Permission denied",
                "stopped" => "Generation ended",
                _ => "Cancelled by user",
            };
            assert!(content.text().contains(reason));
        }
    }
}
