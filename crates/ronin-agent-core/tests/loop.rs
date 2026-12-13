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
        max_credits_micro: None,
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
        matches!(result.messages[2], AgentMessage::Tool { ref content, .. } if content == "ok")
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
        max_credits_micro: None,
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
        AgentMessage::Tool { content, .. } if content.contains("deferred_for_user_input")
    ));
    assert!(matches!(
        &result.messages[3],
        AgentMessage::Tool { content, .. } if content.contains("selectedOptionIds")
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
                tool_calls: Some(vec![pending]),
            },
        ],
        tools: vec![create_ask_user_tool(Arc::new(OneAnswer))],
        max_rounds: 2,
        max_credits_micro: None,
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
        AgentMessage::Tool { content, .. } if content.contains("selectedOptionIds")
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
        max_credits_micro: Some(10),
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
