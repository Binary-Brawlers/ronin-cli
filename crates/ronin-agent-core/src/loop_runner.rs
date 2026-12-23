use crate::*;
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::{pin::Pin, sync::Arc};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub type EventStream =
    Pin<Box<dyn Stream<Item = Result<GenerationStreamEvent, AgentLoopError>> + Send>>;

pub struct CompletionStream {
    pub generation_id: String,
    pub events: EventStream,
}

#[async_trait]
pub trait CompletionClient: Send + Sync {
    async fn create_completion(
        &self,
        request: AgentCompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError>;
    async fn resume_completion(
        &self,
        generation_id: &str,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError>;
    async fn stop_generation(&self, generation_id: &str) -> Result<(), AgentLoopError>;
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct AgentLoopError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}
impl AgentLoopError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStopReason {
    Complete,
    MaxRounds,
    BudgetExhausted,
    ContextLimit,
    Aborted,
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentLoopEvent {
    RoundStart(u32),
    GenerationStart(u32, String),
    Delta(String),
    Reasoning(String),
    /// Emitted before policy checks for every call.
    ToolRequested {
        name: String,
        arguments: String,
        call_id: String,
    },
    /// The tool never ran. The same reason is recorded in its result message.
    ToolRejected {
        name: String,
        call_id: String,
        reason: String,
        /// Policy refused the call: a hook, the authorizer, or an unavailable tool.
        /// False for invalid arguments, cancellation and deferred calls.
        denied: bool,
    },
    ToolStart(String, String, String),
    ToolEnd(
        String,
        String,
        bool,
        String,
        u64,
        ToolResultMetadata,
        Vec<ToolImage>,
    ),
    Citation(SourceCitation),
    RoundCost(u64, u64),
    RoundUsage(TokenUsage, Option<f64>),
}

#[derive(Debug, Clone)]
pub struct AgentLoopCheckpoint {
    pub phase: &'static str,
    pub messages: Vec<AgentMessage>,
    pub rounds: u32,
    pub cost_micro: u64,
    pub active_generation_id: Option<String>,
    pub last_usage: Option<TokenUsage>,
    pub context_percent: Option<f64>,
    pub stop_reason: Option<AgentStopReason>,
}

pub struct AgentLoopOptions {
    pub client: Arc<dyn CompletionClient>,
    pub model: String,
    pub messages: Vec<AgentMessage>,
    pub tools: Vec<DynTool>,
    pub max_rounds: u32,
    /// Shared spending limit, including child generations.
    pub budget: Arc<CostBudget>,
    /// Whether tool images may be included in the next generation.
    pub supports_images: bool,
    /// Model-specific effort sent on each fresh completion.
    pub reasoning_effort: Option<String>,
    /// Optional policy and observation hooks for fresh and resumed calls.
    pub hooks: Option<Arc<dyn ToolHooks>>,
    pub temperature: Option<f64>,
    pub max_output_tokens: Option<u32>,
    pub context_window: Option<u64>,
    pub context_limit_ratio: f64,
    pub session_id: Option<String>,
    pub cache_control: bool,
    pub web_search: bool,
    pub authorizer: Option<Arc<dyn PermissionAuthorizer>>,
    pub cancel: CancellationToken,
    pub resume_generation_id: Option<String>,
    pub on_event: Option<Arc<dyn Fn(AgentLoopEvent) + Send + Sync>>,
    pub on_checkpoint: Option<Arc<dyn Fn(AgentLoopCheckpoint) + Send + Sync>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentLoopResult {
    pub messages: Vec<AgentMessage>,
    pub final_text: String,
    pub rounds: u32,
    pub cost_micro: u64,
    pub last_usage: Option<TokenUsage>,
    pub context_percent: Option<f64>,
    pub stop_reason: AgentStopReason,
    pub sources: Vec<SourceCitation>,
}

// Dropping a JoinHandle alone would leave the cancellation listener running.
struct StopTask(tokio::task::JoinHandle<()>);

impl Drop for StopTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn run_agent_loop(
    mut options: AgentLoopOptions,
) -> Result<AgentLoopResult, AgentLoopError> {
    let mut messages = std::mem::take(&mut options.messages);
    let mut cost = 0u64;
    let mut final_text = String::new();
    let mut last_usage = None;
    let mut context_percent = None;
    let mut sources = Vec::<SourceCitation>::new();
    let tool_map: std::collections::HashMap<String, DynTool> = options
        .tools
        .iter()
        .map(|t| (t.name().into_owned(), t.clone()))
        .collect();
    // Tool schemas are fixed for the whole run, so build them once rather than every round.
    let tool_definitions: Vec<AgentToolDefinition> =
        options.tools.iter().map(|t| t.definition()).collect();
    execute_pending(
        &options,
        &tool_map,
        &mut messages,
        0,
        &mut cost,
        (&last_usage, context_percent),
        false,
    )
    .await;
    let mut resume = options.resume_generation_id.take();
    for round in 0..options.max_rounds {
        if options.cancel.is_cancelled() {
            return Ok(finish(
                &options,
                messages,
                final_text,
                round + 1,
                cost,
                last_usage,
                context_percent,
                sources,
                AgentStopReason::Aborted,
            ));
        }
        let remaining_cost_micro = options.budget.remaining();
        if remaining_cost_micro == Some(0) {
            return Ok(finish(
                &options,
                messages,
                final_text,
                round,
                cost,
                last_usage,
                context_percent,
                sources,
                AgentStopReason::BudgetExhausted,
            ));
        }
        emit(&options, AgentLoopEvent::RoundStart(round));
        checkpoint(
            &options,
            "before_generation",
            &messages,
            round,
            cost,
            None,
            &last_usage,
            context_percent,
            None,
        );
        let completion = if let Some(id) = resume.take() {
            options.client.resume_completion(&id, &options.cancel).await
        } else {
            // Only a fresh generation needs the request, so resumes skip cloning the history.
            let request = AgentCompletionRequest {
                model: options.model.clone(),
                messages: messages.clone(),
                tools: tool_definitions.clone(),
                web_search: options.web_search.then_some(true),
                session_id: options.session_id.clone(),
                cache_control: options.cache_control.then(CacheControl::default),
                max_output_tokens: options.max_output_tokens,
                max_cost_micro: remaining_cost_micro,
                temperature: options.temperature,
                reasoning_effort: options.reasoning_effort.clone(),
            };
            options
                .client
                .create_completion(request, &options.cancel)
                .await
        };
        let stream = match completion {
            Ok(stream) => stream,
            // The client can price the prompt, so it may find the rest of the budget too small.
            Err(error) if error.code == "budget_exhausted" => {
                return Ok(finish(
                    &options,
                    messages,
                    final_text,
                    round,
                    cost,
                    last_usage,
                    context_percent,
                    sources,
                    AgentStopReason::BudgetExhausted,
                ))
            }
            Err(error) => return Err(error),
        };
        emit(
            &options,
            AgentLoopEvent::GenerationStart(round, stream.generation_id.clone()),
        );
        checkpoint(
            &options,
            "generation_started",
            &messages,
            round,
            cost,
            Some(stream.generation_id.clone()),
            &last_usage,
            context_percent,
            None,
        );
        let client = options.client.clone();
        let id = stream.generation_id.clone();
        let cancel = options.cancel.clone();
        let mut stop_task = StopTask(tokio::spawn(async move {
            cancel.cancelled().await;
            let _ = client.stop_generation(&id).await;
        }));
        let mut events = stream.events;
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut reasoning = None;
        let mut reason = FinishReason::Complete;
        loop {
            let event = tokio::select! {
                biased;
                _ = options.cancel.cancelled() => {
                    // Allow a brief window to send the stop request even on a stalled stream.
                    tokio::select! {
                        _ = &mut stop_task.0 => {}
                        _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                    }
                    break;
                }
                item = events.next() => match item {
                    Some(Ok(event)) => event,
                    Some(Err(error)) => return Err(error),
                    None => break,
                },
            };
            match event {
                GenerationStreamEvent::Delta { text: delta } => {
                    text.push_str(&delta);
                    emit(&options, AgentLoopEvent::Delta(delta));
                }
                GenerationStreamEvent::Reasoning { text } => {
                    emit(&options, AgentLoopEvent::Reasoning(text))
                }
                GenerationStreamEvent::ReasoningData { fields } => {
                    reasoning = Some(AssistantReasoning {
                        model: options.model.clone(),
                        fields,
                    });
                }
                GenerationStreamEvent::Citation {
                    url,
                    title,
                    content,
                } => {
                    if !sources.iter().any(|source| source.url == url) {
                        let citation = SourceCitation {
                            url,
                            title,
                            content,
                        };
                        emit(&options, AgentLoopEvent::Citation(citation.clone()));
                        sources.push(citation);
                    }
                }
                GenerationStreamEvent::ToolCall {
                    tool_call_id,
                    tool_name,
                    args,
                } => calls.push(AgentToolCall {
                    id: tool_call_id,
                    name: tool_name,
                    arguments: args,
                }),
                GenerationStreamEvent::Done {
                    usage,
                    cost_micro,
                    finish_reason,
                    ..
                } => {
                    reason = finish_reason;
                    if let Some(u) = usage {
                        context_percent = options
                            .context_window
                            .map(|w| (u.input_tokens + u.output_tokens) as f64 / w as f64);
                        emit(
                            &options,
                            AgentLoopEvent::RoundUsage(u.clone(), context_percent),
                        );
                        last_usage = Some(u);
                    }
                    if let Some(c) = cost_micro {
                        options.budget.add(c);
                        cost = cost.saturating_add(c);
                        emit(&options, AgentLoopEvent::RoundCost(c, cost));
                    }
                }
                GenerationStreamEvent::Error {
                    code,
                    message,
                    retryable,
                } => return Err(AgentLoopError::new(code, message, retryable)),
                GenerationStreamEvent::ToolResult { .. } => {}
            }
        }
        drop(stop_task);
        // `final_text` reuses its buffer; the text itself moves into the assistant message.
        if !text.is_empty() {
            final_text.clone_from(&text);
        }
        let stop_reason = if options.cancel.is_cancelled() {
            Some(AgentStopReason::Aborted)
        } else if reason == FinishReason::Stopped {
            Some(AgentStopReason::Stopped)
        } else if reason != FinishReason::ToolCalls || calls.is_empty() {
            Some(AgentStopReason::Complete)
        } else {
            None
        };
        let has_calls = !calls.is_empty();
        if has_calls || !text.is_empty() || reasoning.is_some() {
            messages.push(AgentMessage::Assistant {
                content: text,
                tool_calls: has_calls.then_some(calls),
                reasoning,
            });
        }
        if has_calls {
            if stop_reason.is_none() {
                checkpoint(
                    &options,
                    "after_round",
                    &messages,
                    round + 1,
                    cost,
                    None,
                    &last_usage,
                    context_percent,
                    None,
                );
            }
            execute_pending(
                &options,
                &tool_map,
                &mut messages,
                round + 1,
                &mut cost,
                (&last_usage, context_percent),
                stop_reason.is_some(),
            )
            .await;
        }
        let stop_reason = if let Some(stop) = stop_reason {
            stop
        } else if options.cancel.is_cancelled() {
            AgentStopReason::Aborted
        } else if options.budget.is_exhausted() {
            AgentStopReason::BudgetExhausted
        } else if context_percent.is_some_and(|p| p >= options.context_limit_ratio) {
            AgentStopReason::ContextLimit
        } else {
            continue;
        };
        return Ok(finish(
            &options,
            messages,
            final_text,
            round + 1,
            cost,
            last_usage,
            context_percent,
            sources,
            stop_reason,
        ));
    }
    Ok(finish(
        &options,
        messages,
        final_text,
        options.max_rounds,
        cost,
        last_usage,
        context_percent,
        sources,
        if options.cancel.is_cancelled() {
            AgentStopReason::Aborted
        } else {
            AgentStopReason::MaxRounds
        },
    ))
}

async fn execute_call(
    options: &AgentLoopOptions,
    tools: &std::collections::HashMap<String, DynTool>,
    call: &AgentToolCall,
    exclusive_interaction_id: Option<&str>,
    cost: &mut u64,
    stopped: bool,
) -> MessageContent {
    emit(
        options,
        AgentLoopEvent::ToolRequested {
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            call_id: call.id.clone(),
        },
    );
    let reject = |denied: bool, reason: String| {
        emit(
            options,
            AgentLoopEvent::ToolRejected {
                name: call.name.clone(),
                call_id: call.id.clone(),
                reason: reason.clone(),
                denied,
            },
        );
        MessageContent::Text(reason)
    };
    let cancelled = || reject(false, "Cancelled by user.".into());
    if options.cancel.is_cancelled() {
        return cancelled();
    }
    if stopped {
        return reject(false, "Generation ended before tool execution.".into());
    }
    if exclusive_interaction_id.is_some_and(|id| id != call.id) {
        return reject(false, serde_json::json!({
            "error": {
                "code": "deferred_for_user_input",
                "message": "This tool was not executed because ask_user must run alone. Reconsider and retry it after reading the user's answer."
            }
        }).to_string());
    }
    let Some(tool) = tools.get(&call.name) else {
        return reject(true, format!("Unknown tool: {}", call.name));
    };
    let args = match parse_tool_args(&call.arguments) {
        Ok(v) => v,
        Err(e) => return reject(false, e),
    };
    let tool = tool.as_ref();
    if let Some(hooks) = &options.hooks {
        tokio::select! {
            biased;
            _ = options.cancel.cancelled() => return cancelled(),
            decision = hooks.before_tool(tool, &args, &call.id, &options.cancel) => {
                if let Err(reason) = decision { return reject(true, reason); }
            }
        }
    }
    if !matches!(tool.kind(), AgentToolKind::Read | AgentToolKind::Interact) {
        let permission = async {
            let desc = match tool.describe_permission(&args).await {
                Ok(v) => v,
                Err(e) => return Err((false, format!("Tool authorization failed: {e}"))),
            };
            if let Some(authorizer) = &options.authorizer {
                if authorizer
                    .authorize(tool, &args, desc.as_ref(), &call.id)
                    .await
                {
                    return Ok(());
                }
            }
            Err((true, "Permission denied for this tool call. Ask before retrying, or take another approach.".into()))
        };
        tokio::select! {
            biased;
            _ = options.cancel.cancelled() => return cancelled(),
            decision = permission => if let Err((denied, reason)) = decision { return reject(denied, reason); }
        }
    }
    if options.cancel.is_cancelled() {
        return cancelled();
    }
    if let Some(on_event) = &options.on_event {
        on_event(AgentLoopEvent::ToolStart(
            call.name.clone(),
            call.arguments.clone(),
            call.id.clone(),
        ));
    }
    let started = std::time::Instant::now();
    if options.cancel.is_cancelled() {
        return cancelled();
    }
    let mut result = tool.execute(&args, &options.cancel).await;
    let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    if let Some(hooks) = &options.hooks {
        hooks
            .after_tool(tool, &args, &call.id, &result, &options.cancel)
            .await;
    }
    if let Some(child_cost) = result.metadata.cost_micro {
        *cost = cost.saturating_add(child_cost);
    }
    if !options.supports_images && !result.images.is_empty() {
        result.is_error = true;
        result.result = format!(
            "Model {} cannot receive {} image(s) returned by this tool.\n{}",
            options.model,
            result.images.len(),
            result.result
        );
    }
    if let Some(on_event) = &options.on_event {
        on_event(AgentLoopEvent::ToolEnd(
            call.name.clone(),
            result.result.clone(),
            result.is_error,
            call.id.clone(),
            elapsed_ms,
            result.metadata,
            result.images.clone(),
        ));
    }
    if result.images.is_empty() || !options.supports_images {
        return result.result.into();
    }
    let mut parts = vec![ContentPart::Text {
        text: result.result,
    }];
    parts.extend(
        result
            .images
            .into_iter()
            .map(|ToolImage { mime_type, data }| ContentPart::Image { mime_type, data }),
    );
    MessageContent::Parts(parts)
}

async fn execute_pending(
    options: &AgentLoopOptions,
    tools: &std::collections::HashMap<String, DynTool>,
    messages: &mut Vec<AgentMessage>,
    rounds: u32,
    cost: &mut u64,
    (usage, context): (&Option<TokenUsage>, Option<f64>),
    stopped: bool,
) {
    let Some((idx, calls)) = messages.iter().enumerate().rev().find_map(|(i, m)| {
        if let AgentMessage::Assistant {
            tool_calls: Some(c),
            ..
        } = m
        {
            Some((i, c.clone()))
        } else {
            None
        }
    }) else {
        return;
    };
    let completed: std::collections::HashSet<_> = messages[idx + 1..]
        .iter()
        .filter_map(|m| {
            if let AgentMessage::Tool { tool_call_id, .. } = m {
                Some(tool_call_id.clone())
            } else {
                None
            }
        })
        .collect();
    let exclusive = interaction_call_id(tools, &calls);
    for call in calls {
        if !completed.contains(&call.id) {
            let value =
                execute_call(options, tools, &call, exclusive.as_deref(), cost, stopped).await;
            messages.push(AgentMessage::Tool {
                tool_call_id: call.id,
                content: value,
            });
            checkpoint(
                options,
                "after_tool",
                messages,
                rounds,
                *cost,
                None,
                usage,
                context,
                None,
            );
        }
    }
}

fn interaction_call_id(
    tools: &std::collections::HashMap<String, DynTool>,
    calls: &[AgentToolCall],
) -> Option<String> {
    calls.iter().find_map(|call| {
        tools
            .get(&call.name)
            .filter(|tool| tool.kind() == AgentToolKind::Interact)
            .map(|_| call.id.clone())
    })
}

fn emit(o: &AgentLoopOptions, e: AgentLoopEvent) {
    if let Some(f) = &o.on_event {
        f(e);
    }
}
#[allow(clippy::too_many_arguments)]
fn checkpoint(
    o: &AgentLoopOptions,
    phase: &'static str,
    messages: &[AgentMessage],
    rounds: u32,
    cost: u64,
    active: Option<String>,
    usage: &Option<TokenUsage>,
    context: Option<f64>,
    stop: Option<AgentStopReason>,
) {
    if let Some(f) = &o.on_checkpoint {
        f(AgentLoopCheckpoint {
            phase,
            messages: messages.to_vec(),
            rounds,
            cost_micro: cost,
            active_generation_id: active,
            last_usage: usage.clone(),
            context_percent: context,
            stop_reason: stop,
        });
    }
}
#[allow(clippy::too_many_arguments)]
fn finish(
    o: &AgentLoopOptions,
    messages: Vec<AgentMessage>,
    final_text: String,
    rounds: u32,
    cost: u64,
    usage: Option<TokenUsage>,
    context: Option<f64>,
    sources: Vec<SourceCitation>,
    stop: AgentStopReason,
) -> AgentLoopResult {
    checkpoint(
        o,
        "terminal",
        &messages,
        rounds,
        cost,
        None,
        &usage,
        context,
        Some(stop.clone()),
    );
    AgentLoopResult {
        messages,
        final_text,
        rounds,
        cost_micro: cost,
        last_usage: usage,
        context_percent: context,
        stop_reason: stop,
        sources,
    }
}
