use crate::{
    client::RoninApiClient,
    config::{PermissionMode, RoninConfig},
    context::initial_messages,
    permissions::{resolve_permission_mode, PermissionController},
    storage::{user_home_dir, LocalSession, SessionActivity, SessionState, SessionStore},
};
use futures::StreamExt;
use ronin_agent_core::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

pub struct RunRequest<'a> {
    pub prompt: &'a str,
    pub model: &'a str,
    pub max_credits: Option<f64>,
    pub dangerous: bool,
    pub cwd: &'a Path,
    pub session: Option<LocalSession>,
    pub cancel: Option<CancellationToken>,
    pub event_tx: Option<mpsc::UnboundedSender<RunEvent>>,
    pub authorizer: Option<Arc<dyn PermissionAuthorizer>>,
    pub web_search: bool,
    pub questioner: Option<Arc<dyn UserQuestioner>>,
    pub source: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunWarning {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum RunEvent {
    Agent(AgentLoopEvent),
    Warning(RunWarning),
    CompactionStarted {
        model: String,
    },
    CompactionCompleted {
        model: String,
        cost_micro: u64,
    },
    Checkpoint {
        session_id: String,
        checkpoint: AgentLoopCheckpoint,
    },
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub code: i32,
    pub session: LocalSession,
    pub result: AgentLoopResult,
    pub invocation_cost_micro: u64,
    pub warnings: Vec<RunWarning>,
    pub file_changes: Vec<FileChange>,
    pub affected_paths: Vec<String>,
    pub commands: Vec<String>,
}

fn publish(tx: &Option<mpsc::UnboundedSender<RunEvent>>, event: RunEvent) {
    if let Some(tx) = tx {
        let _ = tx.send(event);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

const MAX_ACTIVITY_ENTRIES: usize = 500;

/// Tool activity recorded during one turn. Shared by the event callback (which
/// records it) and the checkpoint callback (which persists it), so `/diff` and
/// `/undo` keep working when a turn is interrupted or fails mid-way.
#[derive(Debug, Default)]
struct TurnRecord {
    activity: Vec<SessionActivity>,
    changes: Vec<FileChange>,
    affected_paths: Vec<String>,
    /// Every bash command that ran this turn, including ones that failed.
    commands: Vec<String>,
    pending_commands: HashMap<String, String>,
}

impl TurnRecord {
    fn new(activity: Vec<SessionActivity>) -> Self {
        Self {
            activity,
            ..Self::default()
        }
    }

    fn record(&mut self, event: &AgentLoopEvent) {
        if let AgentLoopEvent::ToolStart(name, arguments, call_id) = event {
            if name == "bash" {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) {
                    if let Some(command) = value.get("command").and_then(|v| v.as_str()) {
                        self.pending_commands
                            .insert(call_id.clone(), command.to_owned());
                    }
                }
            }
        }
        if let AgentLoopEvent::ToolEnd(_, output, is_error, call_id, _, metadata) = event {
            if let Some(command) = self.pending_commands.remove(call_id) {
                // ToolStart precedes bash validation and spawn. Only count errors
                // with evidence of execution, including redacted output and timeouts.
                if !is_error
                    || metadata.exit_code.is_some()
                    || output.starts_with("Command exit code ")
                    || output.starts_with("Command output withheld because ")
                    || output.starts_with("Command timed out.")
                    || output.starts_with("Failed to capture command output.")
                {
                    self.commands.push(command);
                }
            }
            if !is_error {
                for path in &metadata.affected_paths {
                    if !self.affected_paths.contains(path) {
                        self.affected_paths.push(path.clone());
                    }
                }
                for change in &metadata.file_changes {
                    self.changes.push(change.clone());
                }
            }
        }
        let entry = match event {
            AgentLoopEvent::ToolEnd(name, output, is_error, call_id, _, _metadata) => {
                Some(SessionActivity {
                    id: call_id.clone(),
                    kind: "tool".into(),
                    label: format!(
                        "{} {}",
                        if *is_error { "Failed" } else { "Completed" },
                        name
                    ),
                    detail: output.chars().take(24_000).collect(),
                    created_at: chrono::Utc::now().to_rfc3339(),
                })
            }
            AgentLoopEvent::Citation(source) => Some(SessionActivity {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "citation".into(),
                label: source.title.clone(),
                detail: source.url.clone(),
                created_at: chrono::Utc::now().to_rfc3339(),
            }),
            _ => None,
        };
        if let Some(entry) = entry {
            self.activity.push(entry);
            if self.activity.len() > MAX_ACTIVITY_ENTRIES {
                let excess = self.activity.len() - MAX_ACTIVITY_ENTRIES;
                self.activity.drain(..excess);
            }
        }
    }
}

/// Copies an agent-loop checkpoint and the turn's tool record into `session`.
fn apply_checkpoint(
    session: &mut LocalSession,
    checkpoint: &AgentLoopCheckpoint,
    base_cost: u64,
    base_rounds: u32,
    turn: &TurnRecord,
) {
    session.messages = checkpoint.messages.clone();
    session.cost_micro = base_cost + checkpoint.cost_micro;
    session.rounds = base_rounds + checkpoint.rounds;
    session.active_generation_id = checkpoint.active_generation_id.clone();
    session.last_usage = checkpoint.last_usage.clone();
    session.context_percent = checkpoint.context_percent;
    session.stop_reason = checkpoint.stop_reason.clone();
    session.activity = turn.activity.clone();
    session.last_turn_changes = turn.changes.clone();
    session.last_turn_affected_paths = turn.affected_paths.clone();
    session.last_turn_commands = turn.commands.clone();
    session.state = if session.stop_reason.is_some() {
        SessionState::Completed
    } else {
        SessionState::Interrupted
    };
}

/// Serializes disk writes while keeping only the newest waiting checkpoint.
#[derive(Default)]
struct CheckpointQueue {
    pending: Mutex<Option<LocalSession>>,
    ready: Notify,
}

impl CheckpointQueue {
    fn enqueue(&self, session: LocalSession) {
        *lock(&self.pending) = Some(session);
        self.ready.notify_one();
    }

    async fn write(
        self: Arc<Self>,
        store: Arc<SessionStore>,
        shutdown: CancellationToken,
    ) -> Result<(), String> {
        let mut latest = Ok(());
        loop {
            tokio::select! {
                _ = self.ready.notified() => {}
                _ = shutdown.cancelled() => {}
            }
            // Shutdown is signalled only after the last enqueue.
            let closing = shutdown.is_cancelled();
            let snapshot = lock(&self.pending).take();
            if let Some(snapshot) = snapshot {
                latest = save_session(store.clone(), snapshot).await.map(|_| ());
            }
            if closing {
                return latest;
            }
        }
    }
}

async fn save_session(
    store: Arc<SessionStore>,
    session: LocalSession,
) -> Result<LocalSession, String> {
    match tokio::task::spawn_blocking(move || store.save(&session)).await {
        Ok(Ok(saved)) => Ok(saved),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

pub async fn run_prompt(
    client: RoninApiClient,
    config: &RoninConfig,
    store: Arc<SessionStore>,
    request: RunRequest<'_>,
) -> Result<RunOutcome, String> {
    let selected = match client.resolve_model(request.model).await {
        Ok(Some(model)) if model.supports_tools => model,
        Err(error) => return Err(error.to_string()),
        Ok(_) => {
            return Err(format!(
                "Model {} is unavailable or does not support tools.",
                request.model
            ))
        }
    };
    let mode = resolve_permission_mode(config.permission_mode, request.dangerous);
    // Scope the harness workspace and policy to this run instead of mutating
    // the registry shared with concurrent runs.
    let client = client.with_harness_context(request.cwd, mode);
    let mut tools = match create_read_only_tools(request.cwd) {
        Ok(tools) => tools,
        Err(error) => return Err(error),
    };
    let questioner: Arc<dyn UserQuestioner> = match request.questioner.clone() {
        Some(questioner) => questioner,
        None => Arc::new(UnavailableQuestioner),
    };
    tools.push(create_ask_user_tool(questioner));
    if mode != PermissionMode::Plan {
        match create_mutation_tools(request.cwd) {
            Ok(mutation_tools) => tools.extend(mutation_tools),
            Err(error) => return Err(error),
        }
        match create_bash_tool(request.cwd) {
            Ok(bash) => tools.push(bash),
            Err(error) => return Err(error),
        }
    }

    let mut warnings = Vec::new();
    let (mut messages, context_warning) = if request.session.is_some() {
        (vec![], None)
    } else {
        initial_messages(request.cwd)
    };
    if let Some(message) = context_warning {
        let warning = RunWarning {
            code: "project_instructions_warning".into(),
            message,
        };
        publish(&request.event_tx, RunEvent::Warning(warning.clone()));
        warnings.push(warning);
    }
    let mut session = match request.session {
        Some(value) => value,
        None => match store.create(
            request.cwd,
            &selected.model_id,
            std::mem::take(&mut messages),
        ) {
            Ok(session) => session,
            Err(error) => return Err(error.to_string()),
        },
    };
    let external_harness = crate::harness::HarnessRegistry::handles_model(&selected.model_id);
    if external_harness {
        // Native harnesses persist and resume their own sessions. A Ronin
        // generation id is only attachable to the hosted SSE transport.
        session.active_generation_id = None;
    }
    // The OS lock guarantees no live client holds this lease, so an owner
    // sidecar left by a crashed process is reclaimed instead of locking the
    // user out of the session forever.
    let _run_lease = if request.source == "cli" {
        match store.acquire_lease(&session.id, "cli", env!("CARGO_PKG_VERSION"), true) {
            Ok(lease) => Some(lease),
            Err(_) => return Err("This session is owned by another Ronin client. Open it there or start a new session.".to_string()),
        }
    } else {
        None
    };
    let invocation_start_cost = session.cost_micro;
    let switching_smaller = if !external_harness && session.model != request.model {
        match client.resolve_model(&session.model).await {
            Ok(Some(prior)) => selected.context_window < prior.context_window,
            Ok(None) | Err(_) => false,
        }
    } else {
        false
    };
    let used_tokens = session
        .last_usage
        .as_ref()
        .map(|usage| usage.input_tokens + usage.output_tokens);
    let switch_needs_compaction = switching_smaller
        && match used_tokens {
            Some(tokens) => tokens as f64 / selected.context_window as f64 >= 0.8,
            None => session
                .messages
                .iter()
                .filter(|message| matches!(message, AgentMessage::User { .. }))
                .nth(1)
                .is_some(),
        };
    let context_nearly_full = session
        .context_percent
        .is_some_and(|percent| percent >= 0.8);
    if !external_harness && (context_nearly_full || switch_needs_compaction) {
        let internal = match config.internal_model.as_deref() {
            Some(id) if id != request.model => match client.resolve_model(id).await {
                Ok(Some(model)) => model.model_id,
                Ok(None) | Err(_) => selected.model_id.clone(),
            },
            _ => selected.model_id.clone(),
        };
        if config.internal_model.as_deref() != Some(&internal) {
            let warning = RunWarning {
                code: "internal_model_fallback".into(),
                message: format!("No eligible internal_model is configured; using {internal}."),
            };
            publish(&request.event_tx, RunEvent::Warning(warning.clone()));
            warnings.push(warning);
        }
        publish(
            &request.event_tx,
            RunEvent::CompactionStarted {
                model: internal.clone(),
            },
        );
        let before = session.cost_micro;
        let remaining_compaction_budget = request
            .max_credits
            .or(config.max_credits)
            .map(|cap| cap - (session.cost_micro - invocation_start_cost) as f64 / 1_000_000.0);
        session = match compact_session(
            &client,
            &store,
            session,
            &internal,
            remaining_compaction_budget,
        )
        .await
        {
            Ok(session) => session,
            Err(error) => return Err(error),
        };
        publish(
            &request.event_tx,
            RunEvent::CompactionCompleted {
                model: internal,
                cost_micro: session.cost_micro.saturating_sub(before),
            },
        );
    }
    let invocation_spent_micro = session.cost_micro.saturating_sub(invocation_start_cost);
    let invocation_cap_micro = request
        .max_credits
        .or(config.max_credits)
        .map(|value| (value * 1_000_000.0).round() as u64);
    if invocation_cap_micro.is_some_and(|cap| invocation_spent_micro >= cap) {
        return Err("The invocation credit budget was exhausted by context compaction.".into());
    }

    if session.title.is_none() && !request.prompt.trim().is_empty() {
        session.title = request
            .prompt
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(80).collect());
    }
    let mut invocation_messages = std::mem::take(&mut session.messages);
    if !request.prompt.trim().is_empty() {
        session.pending_turn_base = Some(invocation_messages.len());
        invocation_messages.push(AgentMessage::user(request.prompt));
    }
    let permissions: Arc<dyn PermissionAuthorizer> = match request.authorizer {
        Some(value) => value,
        None => match PermissionController::new(
            request.cwd,
            &user_home_dir(),
            RoninConfig {
                permission_mode: mode,
                ..config.clone()
            },
            request.dangerous,
            false,
        ) {
            Ok(controller) => Arc::new(controller),
            Err(error) => return Err(error),
        },
    };
    let base_cost = session.cost_micro;
    let base_rounds = session.rounds;
    let provider_session_id = session.provider_session_id.clone();
    let resume_generation_id = session.active_generation_id.take();
    let turn = TurnRecord::new(std::mem::take(&mut session.activity));
    let turn_cell = Arc::new(Mutex::new(turn));
    let session_cell = Arc::new(Mutex::new(session));
    let checkpoint_cell = session_cell.clone();
    let checkpoint_turn = turn_cell.clone();
    let checkpoint_tx = request.event_tx.clone();
    let checkpoints = Arc::new(CheckpointQueue::default());
    let shutdown = CancellationToken::new();
    let writer = tokio::spawn(checkpoints.clone().write(store.clone(), shutdown.clone()));
    let shutdown_guard = shutdown.drop_guard();
    let on_checkpoint = Arc::new(move |checkpoint: AgentLoopCheckpoint| {
        let mut current = lock(&checkpoint_cell);
        apply_checkpoint(
            &mut current,
            &checkpoint,
            base_cost,
            base_rounds,
            &lock(&checkpoint_turn),
        );
        // finish() always emits the result's messages and turn data here.
        // Persist that terminal snapshot once, with the final model and turn flags.
        if checkpoint.phase != "terminal" {
            checkpoints.enqueue(current.clone());
        }
        publish(
            &checkpoint_tx,
            RunEvent::Checkpoint {
                session_id: current.id.clone(),
                checkpoint,
            },
        );
    });
    let agent_tx = request.event_tx.clone();
    let event_turn = turn_cell.clone();
    let on_event = Arc::new(move |event: AgentLoopEvent| {
        lock(&event_turn).record(&event);
        publish(&agent_tx, RunEvent::Agent(event));
    });
    let cancel = match request.cancel {
        Some(cancel) => cancel,
        None => CancellationToken::new(),
    };
    let loop_result = run_agent_loop(AgentLoopOptions {
        client: Arc::new(client.clone()),
        model: selected.model_id.clone(),
        messages: invocation_messages,
        tools,
        max_rounds: config.max_rounds,
        max_credits_micro: request
            .max_credits
            .or(config.max_credits)
            .map(|value| (value * 1_000_000.0).round() as u64)
            .map(|cap| cap.saturating_sub(invocation_spent_micro)),
        temperature: None,
        max_output_tokens: None,
        context_window: Some(selected.context_window),
        context_limit_ratio: 0.9,
        session_id: Some(provider_session_id),
        cache_control: true,
        web_search: request.web_search,
        authorizer: Some(permissions),
        cancel,
        resume_generation_id,
        on_event: Some(on_event),
        on_checkpoint: Some(on_checkpoint),
    })
    .await;
    // Drain before error recovery or the final save so an older write cannot win.
    drop(shutdown_guard);
    let flush = writer.await;
    let mut session = match Arc::into_inner(session_cell) {
        Some(cell) => match cell.into_inner() {
            Ok(session) => session,
            Err(poisoned) => poisoned.into_inner(),
        },
        None => return Err("Session still in use after the agent loop.".into()),
    };
    let result = match loop_result {
        Ok(result) => result,
        Err(error) => {
            // Retry a failed flush once, preserving the original agent error.
            if !matches!(flush, Ok(Ok(()))) {
                if let Err(message) = save_session(store, session).await {
                    publish(
                        &request.event_tx,
                        RunEvent::Warning(RunWarning {
                            code: "checkpoint_failed".into(),
                            message,
                        }),
                    );
                }
            }
            return Err(error.to_string());
        }
    };
    session.model = selected.model_id;
    if session.model_history.last() != Some(&session.model) {
        session.model_history.push(session.model.clone());
    }
    session.pending_turn_base = None;
    let TurnRecord {
        changes: file_changes,
        affected_paths,
        commands,
        ..
    } = std::mem::take(&mut *lock(&turn_cell));
    session = match save_session(store, session).await {
        Ok(session) => session,
        Err(error) => return Err(error),
    };
    if !external_harness {
        let sync_result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.upsert_agent_session(&session.metadata_for(request.cwd, request.source)),
        )
        .await;
        let sync_error = match sync_result {
            Ok(Ok(_)) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some("request timed out".into()),
        };
        if let Some(message) = sync_error {
            let warning = RunWarning {
                code: "session_metadata_sync_failed".into(),
                message,
            };
            publish(&request.event_tx, RunEvent::Warning(warning.clone()));
            warnings.push(warning);
        }
    }
    let invocation_cost_micro = session.cost_micro.saturating_sub(invocation_start_cost);
    let code = i32::from(result.stop_reason != AgentStopReason::Complete);
    Ok(RunOutcome {
        code,
        session,
        result,
        invocation_cost_micro,
        warnings,
        file_changes,
        affected_paths,
        commands,
    })
}

/// Keeps project instructions while discarding summaries of earlier turns.
pub(crate) fn is_project_instruction(message: &AgentMessage) -> bool {
    matches!(message, AgentMessage::System { content } if !content.starts_with("[RONIN_COMPACTED_CONTEXT]"))
}

pub async fn compact_session(
    client: &RoninApiClient,
    store: &SessionStore,
    mut session: LocalSession,
    model: &str,
    max_credits: Option<f64>,
) -> Result<LocalSession, String> {
    if max_credits.is_some_and(|cap| cap <= 0.0) {
        return Err("The session credit budget is exhausted; compaction cannot run.".into());
    }
    let mut messages = vec![AgentMessage::system("Summarize the coding-agent session for loss-minimized continuation. Preserve user intent, decisions, constraints, files inspected or changed, commands and test outcomes, unresolved work, and exact identifiers. Do not add commentary or Markdown fences.")];
    messages.extend(session.messages.clone());
    messages.push(AgentMessage::user(
        "Return only the durable continuation summary now.",
    ));
    let cancel = CancellationToken::new();
    let stream = match client
        .create_completion(
            AgentCompletionRequest {
                model: model.into(),
                messages,
                tools: vec![],
                web_search: None,
                session_id: Some(scoped_session_id(&session.provider_session_id, "compact")),
                cache_control: Some(CacheControl::default()),
                max_output_tokens: Some(4096),
                max_cost_micro: max_credits
                    .map(|value| (value * 1_000_000.0).max(0.0).round() as u64),
                temperature: None,
            },
            &cancel,
        )
        .await
    {
        Ok(stream) => stream,
        Err(error) => return Err(error.to_string()),
    };
    let mut events = stream.events;
    let mut summary = String::new();
    let mut cost = 0;
    let mut complete = false;
    while let Some(event) = events.next().await {
        let event = match event {
            Ok(event) => event,
            Err(error) => return Err(error.to_string()),
        };
        match event {
            GenerationStreamEvent::Delta { text } => summary.push_str(&text),
            GenerationStreamEvent::Done {
                cost_micro,
                finish_reason,
                ..
            } => {
                cost = match cost_micro {
                    Some(cost) => cost,
                    None => 0,
                };
                complete = finish_reason == FinishReason::Complete;
            }
            GenerationStreamEvent::Error { message, .. } => return Err(message),
            _ => {}
        }
    }
    if !complete || summary.trim().is_empty() {
        return Err("Internal generation did not complete.".into());
    }
    let last_user = session
        .messages
        .iter()
        .rposition(|message| matches!(message, AgentMessage::User { .. }));
    let mut compacted = session
        .messages
        .iter()
        .filter(|message| is_project_instruction(message))
        .cloned()
        .collect::<Vec<_>>();
    compacted.push(AgentMessage::system(format!(
        "[RONIN_COMPACTED_CONTEXT]\n{}",
        summary.trim()
    )));
    if let Some(index) = last_user {
        compacted.extend_from_slice(&session.messages[index..]);
    }
    session.messages = compacted;
    session.cost_micro += cost;
    session.compaction_count += 1;
    session.context_percent = None;
    session.last_usage = None;
    session.active_generation_id = None;
    store.save(&session).map_err(|error| error.to_string())
}

/// Derives a provider session id for an internal scope (e.g. compaction),
/// kept within 256 bytes and cut on a UTF-8 character boundary.
fn scoped_session_id(base: &str, scope: &str) -> String {
    let suffix = format!(":{scope}");
    let mut end = base.len().min(256usize.saturating_sub(suffix.len()));
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &base[..end], suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash_start(call_id: &str, command: &str) -> AgentLoopEvent {
        AgentLoopEvent::ToolStart(
            "bash".into(),
            serde_json::json!({ "command": command }).to_string(),
            call_id.into(),
        )
    }

    fn tool_end(
        name: &str,
        call_id: &str,
        is_error: bool,
        metadata: ToolResultMetadata,
    ) -> AgentLoopEvent {
        AgentLoopEvent::ToolEnd(
            name.into(),
            "output".into(),
            is_error,
            call_id.into(),
            5,
            metadata,
        )
    }

    fn change(path: &str, before: Option<&str>, after: &str) -> FileChange {
        FileChange {
            path: path.into(),
            before: before.map(str::to_string),
            after: after.into(),
        }
    }

    #[test]
    fn config_alone_cannot_enable_harness_bypass() {
        assert_eq!(
            resolve_permission_mode(PermissionMode::Yolo, false),
            PermissionMode::Default
        );
        assert_eq!(
            resolve_permission_mode(PermissionMode::Default, true),
            PermissionMode::Yolo
        );
    }

    #[test]
    fn rejected_bash_commands_are_excluded() {
        let mut turn = TurnRecord::default();
        for output in [
            "Permission denied for this tool call. Ask before retrying, or take another approach.",
            "Tool call aborted.",
            "Command aborted.",
            "Refusing to run a command containing a detected token.",
            "timeout_seconds must be from 1 to 120.",
            "Invalid working directory: Path escapes the workspace.",
            "Failed to start command: permission denied",
        ] {
            turn.record(&bash_start("1", "echo rejected"));
            turn.record(&AgentLoopEvent::ToolEnd(
                "bash".into(),
                output.into(),
                true,
                "1".into(),
                0,
                ToolResultMetadata::default(),
            ));
        }
        assert!(turn.commands.is_empty());
        assert!(turn.pending_commands.is_empty());
    }

    #[test]
    fn failed_bash_commands_are_recorded_but_their_changes_are_not() {
        let mut turn = TurnRecord::default();
        turn.record(&bash_start("1", "cargo test"));
        turn.record(&tool_end(
            "bash",
            "1",
            true,
            ToolResultMetadata {
                exit_code: Some(1),
                affected_paths: vec!["ignored.txt".into()],
                ..ToolResultMetadata::default()
            },
        ));
        turn.record(&bash_start("2", "echo ok"));
        turn.record(&tool_end("bash", "2", false, ToolResultMetadata::default()));
        assert_eq!(turn.commands, ["cargo test", "echo ok"]);
        assert!(turn.affected_paths.is_empty());
        assert!(turn.pending_commands.is_empty());
        assert_eq!(
            turn.activity
                .iter()
                .map(|entry| entry.label.as_str())
                .collect::<Vec<_>>(),
            ["Failed bash", "Completed bash"]
        );
    }

    #[test]
    fn undo_rejects_a_gap_in_the_recorded_edit_chain() {
        let mut turn = TurnRecord::default();
        for (call_id, after) in [("1", "v2"), ("2", "v3")] {
            turn.record(&tool_end(
                "edit_file",
                call_id,
                false,
                ToolResultMetadata {
                    affected_paths: vec!["a.txt".into()],
                    file_changes: vec![change(
                        "a.txt",
                        Some(if call_id == "1" { "v1" } else { "external" }),
                        after,
                    )],
                    ..ToolResultMetadata::default()
                },
            ));
        }
        assert_eq!(
            turn.changes,
            [
                change("a.txt", Some("v1"), "v2"),
                change("a.txt", Some("external"), "v3")
            ]
        );
        let cwd = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        };
        let path = cwd.path().join("a.txt");
        assert!(std::fs::write(&path, "v3").is_ok());
        assert!(undo_file_changes(cwd.path(), &turn.changes).is_err());
        assert!(matches!(std::fs::read_to_string(path), Ok(text) if text == "v3"));
        assert_eq!(turn.affected_paths, ["a.txt"]);
    }

    #[test]
    fn activity_keeps_the_newest_entries() {
        let mut turn = TurnRecord::new(
            (0..MAX_ACTIVITY_ENTRIES)
                .map(|index| SessionActivity {
                    id: format!("old-{index}"),
                    ..SessionActivity::default()
                })
                .collect(),
        );
        turn.record(&tool_end(
            "read_file",
            "newest",
            false,
            ToolResultMetadata::default(),
        ));
        assert_eq!(turn.activity.len(), MAX_ACTIVITY_ENTRIES);
        assert_eq!(
            turn.activity.first().map(|entry| entry.id.as_str()),
            Some("old-1")
        );
        assert_eq!(
            turn.activity.last().map(|entry| entry.id.as_str()),
            Some("newest")
        );
    }

    #[tokio::test]
    async fn interrupted_checkpoint_persists_turn_changes_for_diff_and_undo() {
        let home = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        };
        let store = Arc::new(SessionStore::new(home.path()));
        let mut session = match store.create(home.path(), "openai/test", vec![]) {
            Ok(session) => session,
            Err(error) => panic!("create: {error}"),
        };
        let checkpoints = Arc::new(CheckpointQueue::default());
        let shutdown = CancellationToken::new();
        let writer = tokio::spawn(checkpoints.clone().write(store.clone(), shutdown.clone()));
        checkpoints.enqueue(session.clone());
        let mut turn = TurnRecord::default();
        turn.record(&bash_start("1", "touch a.txt"));
        turn.record(&tool_end(
            "bash",
            "1",
            false,
            ToolResultMetadata {
                file_changes: vec![change("a.txt", None, "new")],
                ..ToolResultMetadata::default()
            },
        ));
        let checkpoint = AgentLoopCheckpoint {
            phase: "tool",
            messages: vec![AgentMessage::user("make a file")],
            rounds: 1,
            cost_micro: 10,
            active_generation_id: None,
            last_usage: None,
            context_percent: None,
            stop_reason: None,
        };
        apply_checkpoint(&mut session, &checkpoint, 5, 2, &turn);
        assert!(matches!(session.state, SessionState::Interrupted));
        assert_eq!(session.cost_micro, 15);
        assert_eq!(session.rounds, 3);
        let id = session.id.clone();
        checkpoints.enqueue(session);
        shutdown.cancel();
        assert!(matches!(writer.await, Ok(Ok(()))));
        let reloaded = match store.load(&id) {
            Ok(session) => session,
            Err(error) => panic!("load: {error}"),
        };
        assert_eq!(reloaded.last_turn_changes, [change("a.txt", None, "new")]);
        assert_eq!(reloaded.last_turn_commands, ["touch a.txt"]);
    }

    #[test]
    fn scoped_session_id_truncates_on_a_char_boundary() {
        let base = "é".repeat(200); // 400 bytes of two-byte characters
        let scoped = scoped_session_id(&base, "compact");
        assert!(scoped.len() <= 256);
        assert!(scoped.ends_with(":compact"));
        assert!(scoped
            .trim_end_matches(":compact")
            .chars()
            .all(|c| c == 'é'));
        assert_eq!(scoped_session_id("short", "compact"), "short:compact");
    }
}
