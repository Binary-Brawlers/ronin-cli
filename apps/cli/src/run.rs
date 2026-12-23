use crate::{
    agents::AgentRunner, compaction::estimate, extensions::Extensions, frontmatter::matches_tool,
};
use crate::{
    client::RoninApiClient,
    config::{PermissionMode, RoninConfig},
    context::initial_messages,
    permissions::{resolve_permission_mode, PermissionController},
    storage::{user_home_dir, LocalSession, SessionActivity, SessionState, SessionStore},
};
use ronin_agent_core::*;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

/// Invocation-specific restrictions inherited by delegated runs.
#[derive(Clone, Default)]
pub struct RunLimits {
    /// Override the configured round limit.
    pub max_rounds: Option<u32>,
    /// Exact names and trailing wildcard patterns, applied before delegation.
    pub allowed_tools: Option<Vec<String>>,
}
impl RunLimits {
    fn allows(&self, name: &str) -> bool {
        self.allowed_tools
            .as_ref()
            .is_none_or(|patterns| patterns.iter().any(|p| matches_tool(p, name)))
    }
}

/// One prompt or resumed generation.
pub struct RunRequest<'a> {
    /// Workspace integrations loaded once by the caller.
    pub extensions: Option<Arc<Extensions>>,
    /// Tool visibility and generation limits for this invocation.
    pub limits: RunLimits,
    /// New user input, empty when resuming a generation.
    pub content: MessageContent,
    /// Optional model-specific reasoning effort for this turn.
    pub reasoning_effort: Option<String>,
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
    Started {
        session_id: String,
        model: String,
        cwd: String,
        permission_mode: PermissionMode,
        tools: Vec<String>,
    },
    Subagent {
        agent: String,
        run_id: String,
        parent_call_id: String,
        event: AgentLoopEvent,
    },
    Agent(AgentLoopEvent),
    Warning(RunWarning),
    CompactionStarted {
        model: String,
    },
    CompactionCompleted {
        succeeded: bool,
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
    pub denied_tools: Vec<String>,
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
    denied_tools: Vec<String>,
    pending_commands: HashMap<String, String>,
}

/// ToolStart precedes bash validation and spawn. Only count errors with evidence
/// of execution, including redacted output and timeouts.
pub(crate) fn command_ran(output: &str, is_error: bool, metadata: &ToolResultMetadata) -> bool {
    !is_error
        || metadata.exit_code.is_some()
        || output.starts_with("Command exit code ")
        || output.starts_with("Command output withheld because ")
        || output.starts_with("Command timed out.")
        || output.starts_with("Failed to capture command output.")
}

impl TurnRecord {
    fn new(activity: Vec<SessionActivity>) -> Self {
        Self {
            activity,
            ..Self::default()
        }
    }

    fn record(&mut self, event: &AgentLoopEvent) {
        self.record_scoped("", event)
    }
    fn record_scoped(&mut self, scope: &str, event: &AgentLoopEvent) {
        let key = |id: &str| {
            if scope.is_empty() {
                id.to_owned()
            } else {
                format!("{scope}/{id}")
            }
        };
        if let AgentLoopEvent::ToolRejected {
            name, denied: true, ..
        } = event
        {
            self.denied_tools.push(name.clone());
        }
        if let AgentLoopEvent::ToolStart(name, arguments, call_id) = event {
            if name == "bash" {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) {
                    if let Some(command) = value.get("command").and_then(|v| v.as_str()) {
                        self.pending_commands
                            .insert(key(call_id), command.to_owned());
                    }
                }
            }
        }
        if let AgentLoopEvent::ToolEnd(_, output, is_error, call_id, _, metadata, _) = event {
            if let Some(command) = self.pending_commands.remove(&key(call_id)) {
                if command_ran(output, *is_error, metadata) {
                    self.commands.push(command);
                }
            }
            // The outer delegate aggregates changes in execution order, before
            // concurrent after-hooks can reorder the child ToolEnd events.
            if !is_error && scope.is_empty() {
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
            AgentLoopEvent::ToolEnd(name, output, is_error, call_id, ..) => Some(SessionActivity {
                id: key(call_id),
                kind: "tool".into(),
                label: format!(
                    "{} {}",
                    if *is_error { "Failed" } else { "Completed" },
                    name
                ),
                detail: output.chars().take(24_000).collect(),
                created_at: chrono::Utc::now().to_rfc3339(),
            }),
            AgentLoopEvent::ToolRejected {
                name,
                call_id,
                reason,
                ..
            } => Some(SessionActivity {
                id: key(call_id),
                kind: "tool".into(),
                label: format!("Failed {name}"),
                detail: reason.chars().take(24_000).collect(),
                created_at: chrono::Utc::now().to_rfc3339(),
            }),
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

fn remove_denied_tools(tools: &mut Vec<DynTool>, denied: &[String]) {
    tools.retain(|tool| {
        let name = tool.name();
        !denied.iter().any(|entry| entry.as_str() == name)
    });
}

// The core loop only knows reported usage. Check the completed tool group
// before the next request so a missing usage field cannot disable compaction.
struct EndpointTurn {
    client: RoninApiClient,
    window: u64,
    missing_usage: Arc<AtomicBool>,
}
#[async_trait::async_trait]
impl CompletionClient for EndpointTurn {
    async fn create_completion(
        &self,
        request: AgentCompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        use futures::StreamExt;
        if request.session_id.is_none() {
            return self.client.create_completion(request, cancel).await;
        }
        if self.missing_usage.load(Ordering::Relaxed)
            && estimate(&request.messages, self.window) >= 0.9
        {
            return Err(AgentLoopError::new(
                "context_length_exceeded",
                "Estimated context limit reached.",
                false,
            ));
        }
        let mut stream = match self.client.create_completion(request, cancel).await {
            Ok(s) => s,
            Err(e) => return Err(e),
        };
        let flag = self.missing_usage.clone();
        stream.events = Box::pin(stream.events.inspect(move |event| {
            if let Ok(GenerationStreamEvent::Done { usage, .. }) = event {
                flag.store(usage.is_none(), Ordering::Relaxed)
            }
        }));
        Ok(stream)
    }
    async fn resume_completion(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        self.client.resume_completion(id, cancel).await
    }
    async fn stop_generation(&self, id: &str) -> Result<(), AgentLoopError> {
        self.client.stop_generation(id).await
    }
}

/// Execute a turn with cooperative cancellation and durable checkpoints.
pub async fn run_prompt(
    client: RoninApiClient,
    config: &RoninConfig,
    store: Arc<SessionStore>,
    request: RunRequest<'_>,
) -> Result<RunOutcome, String> {
    run_prompt_inner(client, config, store, request, None).await
}

// ACP owns the lease from session creation through close, including between turns.
pub(crate) async fn run_prompt_inner(
    client: RoninApiClient,
    config: &RoninConfig,
    store: Arc<SessionStore>,
    request: RunRequest<'_>,
    lease: Option<&crate::storage::SessionLease>,
) -> Result<RunOutcome, String> {
    let cancel = request
        .cancel
        .clone()
        .map_or_else(CancellationToken::new, |v| v);
    let native = crate::harness::HarnessRegistry::handles_model(request.model);
    let extensions = request.extensions.as_ref();
    if native
        && (request.limits.allowed_tools.is_some()
            || extensions.is_some_and(|ext| ext.hooks.has_before_tool()))
    {
        return Err(
            "Native harness models cannot enforce --allowed-tools or before_tool hooks.".into(),
        );
    }
    let resolution = tokio::select! {
        _ = cancel.cancelled() => return Err("Cancelled".into()),
        model = client.resolve_model(request.model) => model,
    };
    let selected = match resolution {
        Ok(Some(model)) if model.supports_tools => model,
        Err(error) => return Err(format!("{}: {error}", error.code)),
        Ok(_) => {
            return Err(format!(
                "Model {} is unavailable or does not support tools.",
                request.model
            ))
        }
    };
    if !selected.supports_images
        && (request.content.has_images()
            || request
                .session
                .as_ref()
                .is_some_and(|session| session.messages.iter().any(AgentMessage::has_images)))
    {
        return Err(format!(
            "Model {} does not support images. Pick a model with image support.",
            selected.model_id
        ));
    }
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
    tools.push(create_update_plan_tool());
    // ACP requests can change mode after the tool list is sent. Its authorizer
    // enforces the current policy on each call, including delegated calls.
    let live_policy = lease.is_some() && request.authorizer.is_some();
    if mode != PermissionMode::Plan || live_policy {
        match create_mutation_tools(request.cwd) {
            Ok(mutation_tools) => tools.extend(mutation_tools),
            Err(error) => return Err(error),
        }
        let shell = if live_policy {
            create_session_bash_tool(request.cwd)
        } else {
            create_bash_tool(request.cwd)
        };
        match shell {
            Ok(bash) => tools.push(bash),
            Err(error) => return Err(error),
        }
    }

    let custom = selected.model_id.starts_with("custom/");
    if let Some(ext) = extensions.filter(|_| !native) {
        if mode != PermissionMode::Plan || live_policy {
            tools.extend(ext.mcp.tools());
        }
        tools.extend(ext.skills.tool());
    }
    tools.retain(|t| request.limits.allows(&t.name()));
    tools.sort_by_key(|t| t.name().into_owned());
    let delegate = extensions.is_some()
        && !native
        && request.limits.allows("run_agents")
        && !config.denied_tools.iter().any(|n| n == "run_agents");
    remove_denied_tools(&mut tools, &config.denied_tools);
    if !custom && tools.len() + usize::from(delegate) > 64 {
        return Err("Hosted models support at most 64 tools. Limit the selected tools.".into());
    }

    let mut warnings = Vec::new();
    // Repeating a notice on every turn of one session would only be noise.
    let is_first_turn_with_model = request
        .session
        .as_ref()
        .is_none_or(|session| session.model != request.model || session.rounds == 0);
    let ignores_extensions = native && extensions.is_some_and(|ext| ext.has_configured_entries());
    if is_first_turn_with_model
        && (ignores_extensions || config.endpoints.unlisted(request.model).await)
    {
        let warning = if native {
            RunWarning {
                code:"native_extensions_unavailable".into(),
                message: "Native harness models manage their own tools. Hooks, MCP, skills and subagents are unavailable.".into(),
            }
        } else {
            RunWarning {
                code: "endpoint_model_unlisted".into(),
                message: format!(
                    "{} is unlisted. Assuming a context window of {} tokens.",
                    request.model, selected.context_window
                ),
            }
        };
        publish(&request.event_tx, RunEvent::Warning(warning.clone()));
        warnings.push(warning);
    }
    let fresh = request.session.is_none();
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
    if native || custom || session.model.starts_with("custom/") {
        // Native harnesses persist and resume their own sessions. A Ronin
        // generation id is only attachable to the hosted SSE transport.
        session.active_generation_id = None;
    }
    // The OS lock guarantees no live client holds this lease, so an owner
    // sidecar left by a crashed process is reclaimed instead of locking the
    // user out of the session forever.
    let _run_lease = if request.source == "cli" && lease.is_none() {
        match store.acquire_lease(&session.id, "cli", env!("CARGO_PKG_VERSION"), true) {
            Ok(lease) => Some(lease),
            Err(_) => return Err("This session is owned by another Ronin client. Open it there or start a new session.".to_string()),
        }
    } else {
        None
    };
    let invocation_start_cost = session.cost_micro;
    let mut names: Vec<_> = tools.iter().map(|tool| tool.name().into_owned()).collect();
    if delegate {
        names.push("run_agents".into())
    }
    publish(
        &request.event_tx,
        RunEvent::Started {
            session_id: session.id.clone(),
            model: selected.model_id.clone(),
            cwd: request.cwd.display().to_string(),
            permission_mode: mode,
            tools: names,
        },
    );
    let active = extensions.filter(|_| !native);
    let hook_tx = request.event_tx.clone();
    let hooks = active.filter(|e| !e.hooks.is_empty()).map(|ext| {
        ext.hooks
            .clone()
            .with_warning_handler(move |message| {
                publish(
                    &hook_tx,
                    RunEvent::Warning(RunWarning {
                        code: "hook_warning".into(),
                        message,
                    }),
                )
            })
            .bind(&session.id)
    });
    let mut extra = None;
    if let Some(hooks) = &hooks {
        if fresh {
            let context = tokio::select! {
                _ = cancel.cancelled() => return Err("Cancelled".into()),
                context = hooks.session_start() => context,
            };
            if let Some(context) = context {
                session.messages.push(AgentMessage::system(context));
            }
        }
        if !request.content.text().is_empty() || request.content.has_images() {
            let prompt = request.content.text();
            let submitted = tokio::select! {
                _ = cancel.cancelled() => return Err("Cancelled".into()),
                result = hooks.prompt_submit(&prompt) => result,
            };
            extra = match submitted {
                Ok(context) => context,
                Err(e) => {
                    tokio::select! { _ = hooks.error(&e) => {}, _ = cancel.cancelled() => {} }
                    return Err(e);
                }
            };
        }
    }
    const SKILLS: &str = "[RONIN_SKILLS]\n";
    session
        .messages
        .retain(|m| !matches!(m,AgentMessage::System{content} if content.starts_with(SKILLS)));
    if tools.iter().any(|t| t.name() == "load_skill") {
        if let Some(section) = active.and_then(|e| e.skills.prompt_section()) {
            session
                .messages
                .insert(0, AgentMessage::system(format!("{SKILLS}{section}")));
        }
    }
    if session.pending_turn_base.is_some() {
        session.pending_turn_base = session
            .messages
            .iter()
            .rposition(|m| matches!(m, AgentMessage::User { .. }));
    }
    let system: Vec<_> = session
        .messages
        .iter()
        .filter(|m| is_project_instruction(m))
        .filter_map(|m| match m {
            AgentMessage::System { content } => Some(content.clone()),
            _ => None,
        })
        .collect();
    let cap_micro = request
        .max_credits
        .or(config.max_credits)
        .map(|value| (value * 1_000_000.0).round() as u64);
    let budget = Arc::new(CostBudget::new(cap_micro));
    let window = selected.context_window;
    let compact = |snapshot: LocalSession| {
        let client = &client;
        let store = &store;
        let cancel = &cancel;
        let budget = &budget;
        let tx = &request.event_tx;
        async move {
            let internal = match config.internal_model.as_deref() {
                Some(id)
                    if id != request.model
                        && matches!(
                            tokio::select! {_=cancel.cancelled()=>return Err("Cancelled".into()),resolved=client.resolve_model(id)=>resolved},
                            Ok(Some(_))
                        ) =>
                {
                    id
                }
                _ => request.model,
            };
            publish(
                tx,
                RunEvent::CompactionStarted {
                    model: internal.into(),
                },
            );
            let before = snapshot.cost_micro;
            let result = compact_session(client, store, snapshot, internal, budget, cancel).await;
            publish(
                tx,
                RunEvent::CompactionCompleted {
                    succeeded: result.is_ok(),
                    model: internal.into(),
                    cost_micro: result
                        .as_ref()
                        .map_or(0, |s| s.cost_micro.saturating_sub(before)),
                },
            );
            result
        }
    };
    let pressure = session.last_usage.as_ref().map_or_else(
        || estimate(&session.messages, window),
        |u| (u.input_tokens + u.output_tokens) as f64 / window.max(1) as f64,
    );
    if !native
        && (pressure >= 0.8
            || session.model == request.model && session.context_percent.is_some_and(|p| p >= 0.8))
    {
        match compact(session.clone()).await {
            Ok(next) => session = next,
            Err(e) if e == "Nothing to compact." => {}
            Err(e) => return Err(e),
        }
    }
    if let Some(extra) = extra {
        session
            .messages
            .push(AgentMessage::system(format!("{PROMPT_CONTEXT}{extra}")));
    }
    let text = request.content.text();
    if session.title.is_none() {
        session.title = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(80).collect())
            // An untitled session with no rounds counts as never prompted.
            .or_else(|| request.content.has_images().then(|| "Image".into()));
    }
    let mut invocation_messages = std::mem::take(&mut session.messages);
    let continuing = text.trim().is_empty() && !request.content.has_images();
    if !continuing {
        session.pending_turn_base = Some(invocation_messages.len());
        invocation_messages.push(AgentMessage::user(request.content));
    }
    let permissions: Arc<dyn PermissionAuthorizer> = match request.authorizer {
        Some(value) => value,
        None => match PermissionController::new(
            request.cwd,
            &user_home_dir(),
            RoninConfig {
                permission_mode: if request.limits.allowed_tools.is_some()
                    && mode != PermissionMode::Plan
                {
                    PermissionMode::Auto
                } else {
                    mode
                },
                ..config.clone()
            },
            request.dangerous,
            false,
        ) {
            Ok(controller) => Arc::new(controller),
            Err(error) => return Err(error),
        },
    };
    let initial_rounds = session.rounds;
    let max_rounds = request.limits.max_rounds.map_or(config.max_rounds, |n| n);
    let mut retries = 0;
    let mut sources = Vec::new();
    session.model = selected.model_id.clone();
    let provider_session_id = session.provider_session_id.clone();
    let mut resume_generation_id = session.active_generation_id.take();
    let mut turn = TurnRecord::new(std::mem::take(&mut session.activity));
    if session.pending_turn_base.is_some() && continuing {
        turn.changes = session.last_turn_changes.clone();
        turn.affected_paths = session.last_turn_affected_paths.clone();
        turn.commands = session.last_turn_commands.clone();
    }
    let turn_cell = Arc::new(Mutex::new(turn));
    let mut result = loop {
        let base_cost = session.cost_micro;
        let base_rounds = session.rounds;
        let remaining = max_rounds.saturating_sub(base_rounds - initial_rounds);
        let session_cell = Arc::new(Mutex::new(session));
        let checkpoint_cell = session_cell.clone();
        let checkpoint_turn = turn_cell.clone();
        let checkpoint_tx = request.event_tx.clone();
        let checkpoints = Arc::new(CheckpointQueue::default());
        let shutdown = CancellationToken::new();
        let writer = tokio::spawn(checkpoints.clone().write(store.clone(), shutdown.clone()));
        let shutdown_guard = shutdown.drop_guard();
        let on_checkpoint = Arc::new(move |mut checkpoint: AgentLoopCheckpoint| {
            if custom {
                checkpoint.active_generation_id = None;
            }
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
            checkpoint.rounds += base_rounds - initial_rounds;
            checkpoint.cost_micro += base_cost - invocation_start_cost;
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
        let round_offset = base_rounds - initial_rounds;
        let cost_offset = base_cost - invocation_start_cost;
        let on_event = Arc::new(move |mut event: AgentLoopEvent| {
            match &mut event {
                AgentLoopEvent::RoundStart(n) | AgentLoopEvent::GenerationStart(n, _) => {
                    *n += round_offset
                }
                AgentLoopEvent::RoundCost(_, n) => *n += cost_offset,
                _ => {}
            }
            lock(&event_turn).record(&event);
            publish(&agent_tx, RunEvent::Agent(event));
        });
        let missing_usage = Arc::new(AtomicBool::new(false));
        let mut options = AgentLoopOptions {
            client: if custom {
                Arc::new(EndpointTurn {
                    client: client.clone(),
                    window,
                    missing_usage: missing_usage.clone(),
                })
            } else {
                Arc::new(client.clone())
            },
            model: selected.model_id.clone(),
            messages: invocation_messages,
            tools: tools.clone(),
            max_rounds: remaining,
            budget: budget.clone(),
            hooks: hooks.clone().map(|h| h as Arc<dyn ToolHooks>),
            supports_images: selected.supports_images,
            reasoning_effort: request.reasoning_effort.clone(),
            temperature: None,
            max_output_tokens: None,
            context_window: Some(selected.context_window),
            context_limit_ratio: 0.9,
            session_id: Some(provider_session_id.clone()),
            cache_control: !custom,
            web_search: !custom && request.web_search,
            authorizer: Some(permissions.clone()),
            cancel: cancel.clone(),
            resume_generation_id: resume_generation_id.take(),
            on_event: Some(on_event),
            on_checkpoint: Some(on_checkpoint),
        };
        if let Some(ext) = active.filter(|_| delegate) {
            let resolver = client.clone();
            let tx = request.event_tx.clone();
            let record = turn_cell.clone();
            AgentRunner::install_scoped(
                &mut options,
                ext.agents.clone(),
                // Only apply the child's own restrictions statically. The
                // parent authorizer still has final say even in Plan mode.
                if live_policy {
                    PermissionMode::Auto
                } else {
                    mode
                },
                system.clone(),
                Arc::new(move |model| {
                    let client = resolver.clone();
                    Box::pin(async move {
                        match client.resolve_model(&model).await {
                            Ok(Some(m)) if m.supports_tools => Ok(m),
                            Err(e) => Err(e.to_string()),
                            _ => Err(format!("Unavailable agent model {model}")),
                        }
                    })
                }),
                Arc::new(move |agent, run_id, parent_call_id, event| {
                    lock(&record).record_scoped(run_id, &event);
                    publish(
                        &tx,
                        RunEvent::Subagent {
                            agent: agent.into(),
                            run_id: run_id.into(),
                            parent_call_id: parent_call_id.into(),
                            event,
                        },
                    );
                }),
                live_policy,
            );
        }
        let loop_result = run_agent_loop(options).await;
        // Drain before error recovery or the final save so an older write cannot win.
        drop(shutdown_guard);
        let flush = writer.await;
        session = match Arc::into_inner(session_cell) {
            Some(cell) => match cell.into_inner() {
                Ok(session) => session,
                Err(poisoned) => poisoned.into_inner(),
            },
            None => return Err("Session still in use after the agent loop.".into()),
        };
        let mut partial = match loop_result {
            Ok(result) => result,
            Err(e) if e.code == "context_length_exceeded" || cancel.is_cancelled() => {
                AgentLoopResult {
                    messages: session.messages.clone(),
                    final_text: String::new(),
                    rounds: session.rounds - base_rounds,
                    cost_micro: session.cost_micro - base_cost,
                    last_usage: session.last_usage.clone(),
                    context_percent: session.context_percent,
                    stop_reason: if cancel.is_cancelled() {
                        AgentStopReason::Aborted
                    } else {
                        AgentStopReason::ContextLimit
                    },
                    sources: vec![],
                }
            }
            Err(error) => {
                if !matches!(flush, Ok(Ok(()))) {
                    let _ = save_session(store.clone(), session).await;
                }
                if let Some(h) = &hooks {
                    tokio::select! { _ = h.error(&error.message) => {}, _ = cancel.cancelled() => {} }
                }
                return Err(format!("{}: {error}", error.code));
            }
        };
        if missing_usage.load(Ordering::Relaxed) {
            partial.last_usage = None;
            session.last_usage = None;
        }
        sources.append(&mut partial.sources);
        if custom
            && partial.stop_reason == AgentStopReason::Complete
            && cap_micro.is_some_and(|cap| session.cost_micro - invocation_start_cost > cap)
        {
            partial.stop_reason = AgentStopReason::BudgetExhausted;
        }
        if partial.stop_reason != AgentStopReason::ContextLimit || native || retries >= 3 {
            break partial;
        }
        if session.rounds - initial_rounds >= max_rounds {
            partial.stop_reason = AgentStopReason::MaxRounds;
            break partial;
        }
        match compact(session.clone()).await {
            Ok(next) => session = next,
            Err(message) => {
                if cancel.is_cancelled() {
                    partial.stop_reason = AgentStopReason::Aborted
                } else {
                    publish(
                        &request.event_tx,
                        RunEvent::Warning(RunWarning {
                            code: "compaction_failed".into(),
                            message,
                        }),
                    );
                }
                break partial;
            }
        }
        retries += 1;
        invocation_messages = std::mem::take(&mut session.messages);
    };
    result.sources = sources;
    result.rounds = session.rounds - initial_rounds;
    result.cost_micro = session.cost_micro - invocation_start_cost;
    if result.last_usage.is_none() {
        result.context_percent = Some(estimate(&session.messages, window));
        session.context_percent = result.context_percent;
    }
    session.stop_reason = Some(result.stop_reason.clone());
    session.state = SessionState::Completed;
    if let Some(h) = hooks {
        let reason = serde_json::json!(result.stop_reason);
        let stop = h.stop(reason.as_str().map_or("stopped", |s| s));
        tokio::select! { _ = stop => {}, _ = cancel.cancelled() => {} }
    }
    if session.model_history.last() != Some(&session.model) {
        session.model_history.push(session.model.clone());
    }
    session.pending_turn_base = None;
    let TurnRecord {
        changes: file_changes,
        affected_paths,
        commands,
        denied_tools,
        ..
    } = std::mem::take(&mut *lock(&turn_cell));
    session = match save_session(store, session).await {
        Ok(session) => session,
        Err(error) => return Err(error),
    };
    if !native && !session.model.starts_with("custom/") {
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
    let code = match result.stop_reason {
        AgentStopReason::Complete if !denied_tools.is_empty() => 7,
        AgentStopReason::Complete => 0,
        AgentStopReason::MaxRounds => 3,
        AgentStopReason::BudgetExhausted => 4,
        AgentStopReason::ContextLimit => 5,
        AgentStopReason::Aborted => 130,
        AgentStopReason::Stopped => 1,
    };
    Ok(RunOutcome {
        code,
        session,
        result,
        invocation_cost_micro,
        warnings,
        file_changes,
        affected_paths,
        commands,
        denied_tools,
    })
}

/// Marks hook output that belongs to one prompt, so compaction can fold it into the summary.
const PROMPT_CONTEXT: &str = "[RONIN_PROMPT_CONTEXT]\n";

/// Keeps project instructions while discarding summaries and hook context of earlier turns.
pub(crate) fn is_project_instruction(message: &AgentMessage) -> bool {
    matches!(message, AgentMessage::System { content }
        if !content.starts_with("[RONIN_COMPACTED_CONTEXT]") && !content.starts_with(PROMPT_CONTEXT))
}

pub use crate::compaction::compact_session;

/// Derives a provider session id for an internal scope (e.g. compaction),
/// kept within 256 bytes and cut on a UTF-8 character boundary.
pub(crate) fn scoped_session_id(base: &str, scope: &str) -> String {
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

    #[test]
    fn denied_read_tools_are_removed_by_exact_name() {
        let mut tools = vec![
            create_update_plan_tool(),
            create_ask_user_tool(Arc::new(UnavailableQuestioner)),
        ];
        remove_denied_tools(&mut tools, &["update_plan".into(), "ask".into()]);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "ask_user");
    }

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
            vec![],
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
                vec![],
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
