use async_trait::async_trait;
use fs2::FileExt;
use futures::stream;
use ronin_agent_core::{
    AgentCompletionRequest, AgentLoopError, AgentMessage, CompletionClient, CompletionStream,
    FinishReason, GenerationStreamEvent, ModelSummary, TokenUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::PermissionMode,
    storage::{atomic_json, secure_dir},
};

const CODEX_PREFIX: &str = "codex/";
const CLAUDE_PREFIX: &str = "claude/";
const OPENCODE_PREFIX: &str = "opencode/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessKind {
    Codex,
    Claude,
    OpenCode,
}

impl HarnessKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
        }
    }

    fn binary(self) -> &'static str {
        self.id()
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HarnessStatus {
    pub kind: HarnessKind,
    pub installed: bool,
    pub authenticated: bool,
    pub detail: String,
}

/// Workspace and permission policy a native harness run executes under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessContext {
    pub cwd: PathBuf,
    pub permission_mode: PermissionMode,
}

impl HarnessContext {
    pub fn new(cwd: &Path, permission_mode: PermissionMode) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            permission_mode,
        }
    }
}

/// Bounds for local harness probes so a hung binary cannot stall startup.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(15);

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct NativeSessions {
    #[serde(default)]
    sessions: HashMap<String, NativeSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeSession {
    harness: String,
    native_id: String,
}

#[derive(Clone)]
pub struct HarnessRegistry {
    home: PathBuf,
    context: Arc<RwLock<HarnessContext>>,
    sessions: Arc<Mutex<NativeSessions>>,
    cancellations: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl HarnessRegistry {
    pub fn new(home: &Path, cwd: &Path, permission_mode: PermissionMode) -> Self {
        let sessions = load_native_sessions(home);
        Self {
            home: home.to_path_buf(),
            context: Arc::new(RwLock::new(HarnessContext {
                cwd: cwd.to_path_buf(),
                permission_mode,
            })),
            sessions: Arc::new(Mutex::new(sessions)),
            cancellations: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn configure(&self, cwd: &Path, permission_mode: PermissionMode) {
        let context = HarnessContext {
            cwd: cwd.to_path_buf(),
            permission_mode,
        };
        match self.context.write() {
            Ok(mut guard) => *guard = context,
            Err(poisoned) => *poisoned.into_inner() = context,
        }
    }

    pub fn handles_model(model: &str) -> bool {
        model.starts_with(CODEX_PREFIX)
            || model.starts_with(CLAUDE_PREFIX)
            || model.starts_with(OPENCODE_PREFIX)
    }

    pub fn cancel_generation(&self, generation_id: &str) -> bool {
        let cancellation = lock_or_recover(&self.cancellations)
            .get(generation_id)
            .cloned();
        if let Some(cancellation) = cancellation {
            cancellation.cancel();
            true
        } else {
            false
        }
    }

    pub async fn statuses(&self) -> Vec<HarnessStatus> {
        let (codex, claude, opencode) = tokio::join!(
            probe_status_with_timeout(HarnessKind::Codex),
            probe_status_with_timeout(HarnessKind::Claude),
            probe_status_with_timeout(HarnessKind::OpenCode),
        );
        vec![codex, claude, opencode]
    }

    pub async fn setup(&self, kind: HarnessKind) -> Result<(), String> {
        let mut command = Command::new(kind.binary());
        match kind {
            HarnessKind::Codex => {
                command.arg("login");
            }
            HarnessKind::Claude => {
                command.args(["auth", "login"]);
            }
            HarnessKind::OpenCode => {
                command.args(["auth", "login"]);
            }
        }
        let status = command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .await
            .map_err(|error| format!("Could not start {} login: {error}", kind.id()))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{} login exited with {status}.", kind.id()))
        }
    }

    pub async fn models(&self) -> Vec<ModelSummary> {
        let (codex, claude, opencode) = tokio::join!(
            models_for_kind(HarnessKind::Codex),
            models_for_kind(HarnessKind::Claude),
            models_for_kind(HarnessKind::OpenCode),
        );
        let mut models = codex;
        models.extend(claude);
        models.extend(opencode);
        models
    }

    /// Models offered by the one harness that owns `model_id`, probing and
    /// listing only that harness. Empty when no harness owns the id, or the
    /// owner is not installed and authenticated.
    pub async fn models_for_model(&self, model_id: &str) -> Vec<ModelSummary> {
        match split_model(model_id) {
            Some((kind, _)) => models_for_kind(kind).await,
            None => vec![],
        }
    }

    fn context(&self) -> HarnessContext {
        match self.context.read() {
            Ok(context) => context.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn native_session(&self, ronin_session_id: Option<&str>, kind: HarnessKind) -> Option<String> {
        let Some(id) = ronin_session_id else {
            return None;
        };
        lock_or_recover(&self.sessions)
            .sessions
            .get(&native_session_key(id, kind))
            .filter(|session| session.harness == kind.id())
            .map(|session| session.native_id.clone())
    }

    fn save_native_session(
        &self,
        ronin_session_id: Option<&str>,
        kind: HarnessKind,
        native_id: &str,
    ) {
        let Some(id) = ronin_session_id else {
            return;
        };
        let key = native_session_key(id, kind);
        let session = NativeSession {
            harness: kind.id().into(),
            native_id: native_id.into(),
        };
        self.update_native_sessions(|sessions| {
            sessions.sessions.insert(key.clone(), session.clone());
        });
    }

    /// [`Self::save_native_session`] on the blocking pool, so the file lock
    /// and disk write never stall an async worker thread.
    async fn save_native_session_off_thread(
        &self,
        ronin_session_id: Option<&str>,
        kind: HarnessKind,
        native_id: &str,
    ) {
        let Some(id) = ronin_session_id else {
            return;
        };
        let (registry, id, native_id) = (self.clone(), id.to_string(), native_id.to_string());
        // A JoinError means the save panicked; the run itself can continue.
        let _ = tokio::task::spawn_blocking(move || {
            registry.save_native_session(Some(&id), kind, &native_id)
        })
        .await;
    }

    /// Forgets every native harness session linked to `ronin_session_id`, so
    /// the next turn starts fresh native sessions (e.g. after `/clear`).
    pub fn clear_native_sessions(&self, ronin_session_id: &str) {
        let prefix = format!("{ronin_session_id}:");
        self.update_native_sessions(|sessions| {
            sessions.sessions.retain(|key, _| !key.starts_with(&prefix));
        });
    }

    /// Applies `mutate` to the latest on-disk session map under an exclusive
    /// cross-process lock, then mirrors the result in memory. If the disk is
    /// unavailable the change still applies to this process.
    fn update_native_sessions(&self, mutate: impl Fn(&mut NativeSessions)) {
        match update_native_sessions_on_disk(&self.home, &mutate) {
            Ok(latest) => *lock_or_recover(&self.sessions) = latest,
            Err(_) => mutate(&mut lock_or_recover(&self.sessions)),
        }
    }

    /// Like [`CompletionClient::create_completion`], but runs under `context`
    /// instead of the registry's shared context when one is given, so
    /// concurrent requests for different workspaces cannot affect each other.
    pub async fn create_completion_with_context(
        &self,
        request: AgentCompletionRequest,
        cancel: &CancellationToken,
        context: Option<&HarnessContext>,
    ) -> Result<CompletionStream, AgentLoopError> {
        if request.messages.iter().any(AgentMessage::has_images) {
            return Err(AgentLoopError::new(
                "images_unsupported",
                format!(
                    "Native harness model {} cannot accept images. Pick a model with image support.",
                    request.model
                ),
                false,
            ));
        }
        let (kind, model) = match split_model(&request.model) {
            Some(value) => value,
            None => {
                return Err(AgentLoopError::new(
                    "unsupported_harness_model",
                    format!("No native harness owns model {}", request.model),
                    false,
                ))
            }
        };
        let native_session = self.native_session(request.session_id.as_deref(), kind);
        let prompt = match harness_prompt(&request.messages, native_session.is_some()) {
            Some(prompt) => prompt,
            None => {
                return Err(AgentLoopError::new(
                    "missing_prompt",
                    "No user prompt was supplied",
                    false,
                ))
            }
        };
        let context = match context {
            Some(context) => context.clone(),
            None => self.context(),
        };
        let generation_id = Uuid::new_v4().to_string();
        let generation_cancel = cancel.child_token();
        lock_or_recover(&self.cancellations)
            .insert(generation_id.clone(), generation_cancel.clone());

        let (tx, rx) = mpsc::channel(128);
        let registry = self.clone();
        let request_session_id = request.session_id.clone();
        let generation_for_cleanup = generation_id.clone();
        tokio::spawn(async move {
            let result = run_harness(
                kind,
                &model,
                &prompt,
                native_session.as_deref(),
                request_session_id.as_deref(),
                &context,
                &generation_cancel,
                &tx,
                &registry,
            )
            .await;
            if let Err(error) = result {
                let _ = tx
                    .send(Ok(GenerationStreamEvent::Error {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    }))
                    .await;
            }
            lock_or_recover(&registry.cancellations).remove(&generation_for_cleanup);
        });
        Ok(CompletionStream {
            generation_id,
            events: Box::pin(stream::unfold(rx, |mut receiver| async move {
                receiver.recv().await.map(|event| (event, receiver))
            })),
        })
    }
}

fn native_session_key(ronin_session_id: &str, kind: HarnessKind) -> String {
    format!("{ronin_session_id}:{}", kind.id())
}

/// Builds the stdin prompt for a native harness from Ronin's conversation.
///
/// Resumed native sessions already hold the conversation, so they get only the
/// latest user message. A fresh native session (first turn, or switching to a
/// harness mid-conversation) also gets the system instructions (safety prompt,
/// `RONIN.md`/`AGENTS.md`, compacted summaries) and the earlier user/assistant
/// turns, so no context is silently lost. Returns `None` without a user message.
fn harness_prompt(messages: &[AgentMessage], has_native_session: bool) -> Option<String> {
    let last_user = match messages
        .iter()
        .rposition(|message| matches!(message, AgentMessage::User { .. }))
    {
        Some(index) => index,
        None => return None,
    };
    let prompt = match &messages[last_user] {
        AgentMessage::User { content } => content.text().into_owned(),
        _ => return None,
    };
    if has_native_session {
        return Some(prompt);
    }
    let mut instructions = Vec::new();
    let mut history = Vec::new();
    for message in &messages[..last_user] {
        match message {
            AgentMessage::System { content } if !content.trim().is_empty() => {
                instructions.push(content.trim().to_string())
            }
            AgentMessage::User { content } => {
                let text = content.text();
                if !text.trim().is_empty() {
                    history.push(format!("User: {}", text.trim()));
                }
            }
            AgentMessage::Assistant { content, .. } if !content.trim().is_empty() => {
                history.push(format!("Assistant: {}", content.trim()))
            }
            _ => {}
        }
    }
    if instructions.is_empty() && history.is_empty() {
        return Some(prompt);
    }
    let mut out = String::new();
    if !instructions.is_empty() {
        out.push_str("<instructions>\n");
        out.push_str(&instructions.join("\n\n"));
        out.push_str("\n</instructions>\n\n");
    }
    if !history.is_empty() {
        out.push_str("<conversation_so_far>\n");
        out.push_str(&history.join("\n\n"));
        out.push_str("\n</conversation_so_far>\n\n");
    }
    out.push_str("<current_request>\n");
    out.push_str(&prompt);
    out.push_str("\n</current_request>\n");
    Some(out)
}

#[async_trait]
impl CompletionClient for HarnessRegistry {
    async fn create_completion(
        &self,
        request: AgentCompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        self.create_completion_with_context(request, cancel, None)
            .await
    }

    async fn resume_completion(
        &self,
        _generation_id: &str,
        _cancel: &CancellationToken,
    ) -> Result<CompletionStream, AgentLoopError> {
        Err(AgentLoopError::new(
            "native_generation_not_resumable",
            "Interrupted native harness generations cannot be reattached; send the turn again.",
            false,
        ))
    }

    async fn stop_generation(&self, generation_id: &str) -> Result<(), AgentLoopError> {
        self.cancel_generation(generation_id);
        Ok(())
    }
}

fn split_model(model: &str) -> Option<(HarnessKind, String)> {
    if let Some(model) = model.strip_prefix(CODEX_PREFIX) {
        return Some((HarnessKind::Codex, model.into()));
    }
    if let Some(model) = model.strip_prefix(CLAUDE_PREFIX) {
        return Some((HarnessKind::Claude, model.into()));
    }
    model
        .strip_prefix(OPENCODE_PREFIX)
        .map(|model| (HarnessKind::OpenCode, model.into()))
}

/// Models from `kind`, or none unless it is installed and authenticated.
/// Claude's list is static, so it needs no listing subprocess.
async fn models_for_kind(kind: HarnessKind) -> Vec<ModelSummary> {
    let status = probe_status_with_timeout(kind).await;
    if !(status.installed && status.authenticated) {
        return vec![];
    }
    match kind {
        HarnessKind::Codex => codex_models().await,
        HarnessKind::Claude => claude_models(),
        HarnessKind::OpenCode => opencode_models().await,
    }
}

async fn probe_status_with_timeout(kind: HarnessKind) -> HarnessStatus {
    match tokio::time::timeout(PROBE_TIMEOUT, probe_status(kind)).await {
        Ok(status) => status,
        // Dropping the probe future kills its child (kill_on_drop).
        Err(_) => HarnessStatus {
            kind,
            installed: false,
            authenticated: false,
            detail: format!(
                "{} did not respond within {} seconds",
                kind.binary(),
                PROBE_TIMEOUT.as_secs()
            ),
        },
    }
}

/// A short-lived probe command that dies with the future that awaits it.
fn probe_command(kind: HarnessKind) -> Command {
    let mut command = Command::new(kind.binary());
    isolate_process_group(&mut command);
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

async fn probe_output(command: &mut Command) -> std::io::Result<std::process::Output> {
    let child = match command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return Err(error),
    };
    let _group = crate::hooks::ProcessGroup(child.id());
    child.wait_with_output().await
}

async fn probe_status(kind: HarnessKind) -> HarnessStatus {
    let version = probe_output(probe_command(kind).arg("--version")).await;
    let Ok(version) = version else {
        return HarnessStatus {
            kind,
            installed: false,
            authenticated: false,
            detail: format!("{} is not installed or is not on PATH", kind.binary()),
        };
    };
    if !version.status.success() {
        return HarnessStatus {
            kind,
            installed: false,
            authenticated: false,
            detail: String::from_utf8_lossy(&version.stderr).trim().into(),
        };
    }
    let auth = match kind {
        HarnessKind::Codex => probe_output(probe_command(kind).args(["login", "status"])).await,
        HarnessKind::Claude => {
            probe_output(probe_command(kind).args(["auth", "status", "--json"])).await
        }
        HarnessKind::OpenCode => probe_output(probe_command(kind).args(["auth", "list"])).await,
    };
    let (authenticated, auth_detail) = match auth {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let authenticated = match kind {
                HarnessKind::Claude => {
                    serde_json::from_str::<Value>(&stdout)
                        .ok()
                        .and_then(|value| value.get("loggedIn").and_then(Value::as_bool))
                        == Some(true)
                }
                HarnessKind::OpenCode => {
                    !stdout.trim().is_empty()
                        && !stdout.to_ascii_lowercase().contains("no credentials")
                        && !stdout.to_ascii_lowercase().contains("0 credentials")
                }
                HarnessKind::Codex => true,
            };
            (authenticated, stdout.trim().to_string())
        }
        Ok(output) => (false, String::from_utf8_lossy(&output.stderr).trim().into()),
        Err(error) => (false, error.to_string()),
    };
    let version = String::from_utf8_lossy(&version.stdout).trim().to_string();
    HarnessStatus {
        kind,
        installed: true,
        authenticated,
        detail: if authenticated {
            version
        } else if auth_detail.is_empty() {
            format!("{version}; not authenticated")
        } else {
            format!("{version}; {auth_detail}")
        },
    }
}

fn claude_models() -> Vec<ModelSummary> {
    [
        ("claude/sonnet", "Claude Sonnet"),
        ("claude/opus", "Claude Opus"),
        ("claude/haiku", "Claude Haiku"),
        ("claude/fable", "Claude Fable"),
    ]
    .into_iter()
    .map(|(model_id, display_name)| ModelSummary {
        model_id: model_id.into(),
        display_name: display_name.into(),
        category: "Claude Code subscription".into(),
        supports_tools: true,
        supports_images: false,
        max_output_tokens: None,
        reasoning_efforts: vec![],
        context_window: 200_000,
        credit_price_micro: None,
    })
    .collect()
}

async fn opencode_models() -> Vec<ModelSummary> {
    let output = tokio::time::timeout(
        MODEL_LIST_TIMEOUT,
        probe_output(probe_command(HarnessKind::OpenCode).arg("models")),
    )
    .await;
    let Ok(Ok(output)) = output else {
        return vec![];
    };
    if !output.status.success() {
        return vec![];
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && line.contains('/'))
        .map(|slug| ModelSummary {
            model_id: format!("{OPENCODE_PREFIX}{slug}"),
            display_name: slug.into(),
            category: "OpenCode harness".into(),
            supports_tools: true,
            supports_images: false,
            max_output_tokens: None,
            reasoning_efforts: vec![],
            context_window: 200_000,
            credit_price_micro: None,
        })
        .collect()
}

async fn codex_models() -> Vec<ModelSummary> {
    let mut child = match probe_command(HarnessKind::Codex)
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return vec![],
    };
    let _group = crate::hooks::ProcessGroup(child.id());
    let Some(mut stdin) = child.stdin.take() else {
        return vec![];
    };
    let Some(stdout) = child.stdout.take() else {
        return vec![];
    };
    let requests = [
        serde_json::json!({"method":"initialize","id":1,"params":{"clientInfo":{"name":"ronin-cli","title":"Ronin CLI","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}}),
        serde_json::json!({"method":"initialized","params":{}}),
        serde_json::json!({"method":"model/list","id":2,"params":{"includeHidden":false,"limit":100}}),
    ];
    for request in requests {
        if stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .is_err()
        {
            let _ = child.kill().await;
            return vec![];
        }
    }
    let mut lines = BufReader::new(stdout).lines();
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value.get("id").and_then(Value::as_i64) == Some(2) {
                return Some(value);
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    let _ = child.kill().await;
    response
        .and_then(|value| {
            value
                .pointer("/result/data")
                .and_then(Value::as_array)
                .cloned()
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|model| {
            let id = model
                .get("model")
                .or_else(|| model.get("id"))?
                .as_str()?
                .to_string();
            let display = model
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            Some(ModelSummary {
                model_id: format!("{CODEX_PREFIX}{id}"),
                display_name: display,
                category: "Codex subscription".into(),
                supports_tools: true,
                supports_images: false,
                max_output_tokens: None,
                reasoning_efforts: vec![],
                context_window: 256_000,
                credit_price_micro: None,
            })
        })
        .collect()
}

/// Command-line arguments for one native harness run. Each harness gets the
/// closest native equivalent of Ronin's permission mode; modes that need an
/// interactive approval the harness cannot surface fall back to read-only.
fn harness_args(
    kind: HarnessKind,
    model: &str,
    native_session: Option<&str>,
    ronin_session_id: Option<&str>,
    context: &HarnessContext,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut push = |values: &[&str]| args.extend(values.iter().map(|value| value.to_string()));
    match kind {
        HarnessKind::Codex => {
            push(&["exec"]);
            if let Some(session) = native_session {
                push(&["resume", session]);
            } else {
                push(&["--cd", context.cwd.to_string_lossy().as_ref()]);
            }
            push(&["--model", model, "--json", "--skip-git-repo-check"]);
            match context.permission_mode {
                PermissionMode::Plan | PermissionMode::Default => push(&[
                    "--config",
                    "approval_policy=\"never\"",
                    "--config",
                    "sandbox_mode=\"read-only\"",
                ]),
                PermissionMode::AcceptEdits | PermissionMode::Auto => push(&[
                    "--config",
                    "approval_policy=\"never\"",
                    "--config",
                    "sandbox_mode=\"workspace-write\"",
                ]),
                PermissionMode::Yolo => push(&["--dangerously-bypass-approvals-and-sandbox"]),
            }
            push(&["-"]);
        }
        HarnessKind::Claude => {
            push(&["--print", "--output-format", "stream-json"]);
            push(&["--include-partial-messages", "--verbose"]);
            push(&["--model", model]);
            if let Some(session) = native_session {
                push(&["--resume", session]);
            } else if let Some(session) = ronin_session_id {
                push(&["--session-id", session]);
            }
            let mode = match context.permission_mode {
                // Print mode cannot surface Claude's interactive permission UI.
                // Deny approval-requiring actions instead of silently granting them.
                PermissionMode::Default => "dontAsk",
                PermissionMode::AcceptEdits => "acceptEdits",
                PermissionMode::Plan => "plan",
                PermissionMode::Auto => "auto",
                PermissionMode::Yolo => "bypassPermissions",
            };
            push(&["--permission-mode", mode]);
            if context.permission_mode == PermissionMode::Yolo {
                push(&["--allow-dangerously-skip-permissions"]);
            }
        }
        HarnessKind::OpenCode => {
            push(&["run"]);
            if let Some(session) = native_session {
                push(&["--session", session]);
            }
            push(&["--model", model, "--format", "json"]);
            match context.permission_mode {
                // OpenCode's built-in `plan` agent denies file edits. Like Codex,
                // Default runs read-only because `opencode run` cannot ask.
                PermissionMode::Plan | PermissionMode::Default => push(&["--agent", "plan"]),
                PermissionMode::AcceptEdits => {}
                PermissionMode::Auto | PermissionMode::Yolo => push(&["--auto"]),
            }
        }
    }
    args
}

/// Puts the harness in its own process group so cancellation can stop every
/// process it started, not just the direct child.
fn isolate_process_group(command: &mut Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(not(unix))]
    let _ = command;
}

/// Stops a harness run: kills its whole process group (Unix), reaps the child,
/// and stops the stderr collector.
async fn terminate_child(
    child: &mut tokio::process::Child,
    stderr_task: &tokio::task::JoinHandle<String>,
) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        if let Ok(pid) = i32::try_from(pid) {
            // SAFETY: kill(2) only sends a signal; the negative pid targets the
            // process group created for this child by `isolate_process_group`.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    stderr_task.abort();
}

/// Tracks emitted assistant text for one harness run and drops events that
/// repeat text which was already streamed.
#[derive(Debug, Default)]
struct HarnessOutput {
    emitted_text: bool,
    /// Codex streamed deltas for the current agent message, so its
    /// `item.completed` full text would be a duplicate.
    codex_message_streamed: bool,
}

impl HarnessOutput {
    fn text_for(&mut self, kind: HarnessKind, value: &Value) -> Option<String> {
        let event_type = value.get("type").and_then(Value::as_str);
        match kind {
            HarnessKind::Claude if self.emitted_text && event_type == Some("result") => {
                return None
            }
            HarnessKind::Codex
                if event_type == Some("item.completed")
                    && value.pointer("/item/type").and_then(Value::as_str)
                        == Some("agent_message") =>
            {
                if self.codex_message_streamed {
                    self.codex_message_streamed = false;
                    return None;
                }
            }
            _ => {}
        }
        let text = match extract_delta(kind, value) {
            Some(text) if !text.is_empty() => text,
            _ => return None,
        };
        if kind == HarnessKind::Codex && event_type == Some("item.agentMessage.delta") {
            self.codex_message_streamed = true;
        }
        self.emitted_text = true;
        Some(text)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_harness(
    kind: HarnessKind,
    model: &str,
    prompt: &str,
    native_session: Option<&str>,
    ronin_session_id: Option<&str>,
    context: &HarnessContext,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<Result<GenerationStreamEvent, AgentLoopError>>,
    registry: &HarnessRegistry,
) -> Result<(), AgentLoopError> {
    let mut command = Command::new(kind.binary());
    command
        .current_dir(&context.cwd)
        .args(harness_args(
            kind,
            model,
            native_session,
            ronin_session_id,
            context,
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    isolate_process_group(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(AgentLoopError::new(
                "harness_spawn_failed",
                format!("Could not start {}: {error}", kind.id()),
                false,
            ))
        }
    };
    let _group = crate::hooks::ProcessGroup(child.id());
    let pipes_missing = || {
        AgentLoopError::new(
            "harness_spawn_failed",
            format!("{} started without piped stdio", kind.id()),
            false,
        )
    };
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill().await;
        return Err(pipes_missing());
    };
    let mut stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut output = String::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if output.len() < 32_000 {
                output.push_str(&line);
                output.push('\n');
            }
        }
        output
    });
    let mut output = HarnessOutput::default();
    let mut usage = None;
    // Harnesses repeat their session id on many events; persist only changes.
    let mut known_native_id = native_session.map(str::to_string);
    // Race the whole exchange, including blocked pipe writes, event delivery,
    // process exit and descendants holding stderr open, against cancellation.
    let exchange = async {
        if let Err(error) = stdin.write_all(prompt.as_bytes()).await {
            return Err(AgentLoopError::new(
                "harness_prompt_failed",
                format!("Could not send the prompt to {}: {error}", kind.id()),
                true,
            ));
        }
        drop(stdin);
        let mut lines = BufReader::new(stdout).lines();
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    return Err(AgentLoopError::new(
                        "harness_stream_failed",
                        error.to_string(),
                        true,
                    ))
                }
            };
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(native_id) = native_session_id(kind, &value) {
                if known_native_id.as_deref() != Some(native_id.as_str()) {
                    registry
                        .save_native_session_off_thread(ronin_session_id, kind, &native_id)
                        .await;
                    known_native_id = Some(native_id);
                }
            }
            if let Some(next_usage) = extract_usage(&value) {
                usage = Some(next_usage);
            }
            if let Some(reasoning) = extract_reasoning(kind, &value) {
                let _ = tx
                    .send(Ok(GenerationStreamEvent::Reasoning { text: reasoning }))
                    .await;
            }
            if let Some(text) = output.text_for(kind, &value) {
                let _ = tx.send(Ok(GenerationStreamEvent::Delta { text })).await;
            }
        }
        // Keep the process group ID reserved until descendants close stderr.
        let stderr = match (&mut stderr_task).await {
            Ok(stderr) => stderr,
            Err(_) => String::new(),
        };
        let status = match child.wait().await {
            Ok(status) => status,
            Err(error) => {
                return Err(AgentLoopError::new(
                    "harness_wait_failed",
                    error.to_string(),
                    true,
                ))
            }
        };
        Ok((status, stderr))
    };
    let (status, stderr) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            terminate_child(&mut child, &stderr_task).await;
            let _ = tx.send(Ok(GenerationStreamEvent::Done {
                message_id: None,
                usage,
                cost_micro: None,
                finish_reason: FinishReason::Stopped,
            })).await;
            return Ok(());
        }
        result = exchange => match result {
            Ok(result) => result,
            Err(error) => {
                terminate_child(&mut child, &stderr_task).await;
                return Err(error);
            }
        },
    };
    if !status.success() {
        return Err(AgentLoopError::new(
            "harness_failed",
            if stderr.trim().is_empty() {
                format!("{} exited with {status}", kind.id())
            } else {
                stderr.trim().to_string()
            },
            false,
        ));
    }
    if !output.emitted_text {
        return Err(AgentLoopError::new(
            "harness_empty_response",
            format!("{} completed without returning assistant text", kind.id()),
            true,
        ));
    }
    let _ = tx
        .send(Ok(GenerationStreamEvent::Done {
            message_id: None,
            usage,
            cost_micro: None,
            finish_reason: FinishReason::Complete,
        }))
        .await;
    Ok(())
}

fn native_session_id(kind: HarnessKind, value: &Value) -> Option<String> {
    match kind {
        HarnessKind::Codex => value
            .get("thread_id")
            .or_else(|| value.pointer("/thread/id"))
            .and_then(Value::as_str),
        HarnessKind::Claude => value
            .get("session_id")
            .or_else(|| value.pointer("/message/session_id"))
            .and_then(Value::as_str),
        HarnessKind::OpenCode => value
            .get("sessionID")
            .or_else(|| value.get("session_id"))
            .and_then(Value::as_str),
    }
    .map(str::to_string)
}

fn extract_delta(kind: HarnessKind, value: &Value) -> Option<String> {
    match kind {
        HarnessKind::Codex => {
            if value.get("type").and_then(Value::as_str) == Some("item.completed")
                && value.pointer("/item/type").and_then(Value::as_str) == Some("agent_message")
            {
                return value
                    .pointer("/item/text")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if value.get("type").and_then(Value::as_str) == Some("item.agentMessage.delta") {
                return value
                    .get("delta")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            None
        }
        HarnessKind::Claude => {
            if value.get("type").and_then(Value::as_str) == Some("stream_event")
                && value.pointer("/event/type").and_then(Value::as_str)
                    == Some("content_block_delta")
            {
                return value
                    .pointer("/event/delta/text")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if value.get("type").and_then(Value::as_str) == Some("result") {
                return value
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            None
        }
        HarnessKind::OpenCode => {
            if value.get("type").and_then(Value::as_str) == Some("text") {
                return value
                    .pointer("/part/text")
                    .or_else(|| value.get("text"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            None
        }
    }
}

fn extract_reasoning(kind: HarnessKind, value: &Value) -> Option<String> {
    match kind {
        HarnessKind::Claude
            if value.get("type").and_then(Value::as_str) == Some("stream_event")
                && value.pointer("/event/type").and_then(Value::as_str)
                    == Some("content_block_delta") =>
        {
            value
                .pointer("/event/delta/thinking")
                .and_then(Value::as_str)
                .map(str::to_string)
        }
        HarnessKind::OpenCode if value.get("type").and_then(Value::as_str) == Some("reasoning") => {
            value
                .pointer("/part/text")
                .or_else(|| value.get("text"))
                .and_then(Value::as_str)
                .map(str::to_string)
        }
        _ => None,
    }
}

fn extract_usage(value: &Value) -> Option<TokenUsage> {
    let usage = value
        .get("usage")
        .or_else(|| value.pointer("/message/usage"))?;
    let input_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("inputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("outputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if input_tokens == 0 && output_tokens == 0 {
        return None;
    }
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_tokens: usage
            .get("cached_input_tokens")
            .or_else(|| usage.get("cache_read_input_tokens"))
            .and_then(Value::as_u64),
        cache_write_tokens: usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64),
    })
}

fn native_sessions_path(home: &Path) -> PathBuf {
    home.join(".ronin").join("harness-sessions.json")
}

fn load_native_sessions(home: &Path) -> NativeSessions {
    match std::fs::read_to_string(native_sessions_path(home)) {
        Ok(raw) => match serde_json::from_str(&raw) {
            Ok(sessions) => sessions,
            Err(_) => NativeSessions::default(),
        },
        Err(_) => NativeSessions::default(),
    }
}

/// Reloads the session map from disk, applies `mutate`, and writes it back
/// atomically, all under an exclusive lock on `harness-sessions.lock` so
/// concurrent Ronin processes never drop each other's native sessions.
fn update_native_sessions_on_disk(
    home: &Path,
    mutate: &dyn Fn(&mut NativeSessions),
) -> std::io::Result<NativeSessions> {
    let path = native_sessions_path(home);
    let Some(dir) = path.parent() else {
        return Err(std::io::Error::other("harness session path has no parent"));
    };
    if let Err(error) = secure_dir(dir) {
        return Err(error);
    }
    let lock = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("harness-sessions.lock"))
    {
        Ok(file) => file,
        Err(error) => return Err(error),
    };
    if let Err(error) = lock.lock_exclusive() {
        return Err(error);
    }
    let mut latest = load_native_sessions(home);
    mutate(&mut latest);
    let result = atomic_json(&path, &latest);
    let _ = FileExt::unlock(&lock);
    match result {
        Ok(()) => Ok(latest),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_namespaced_models() {
        assert_eq!(
            split_model("codex/gpt-test"),
            Some((HarnessKind::Codex, "gpt-test".into()))
        );
        assert_eq!(
            split_model("claude/sonnet"),
            Some((HarnessKind::Claude, "sonnet".into()))
        );
        assert_eq!(
            split_model("opencode/openai/gpt-test"),
            Some((HarnessKind::OpenCode, "openai/gpt-test".into()))
        );
        assert_eq!(split_model("openrouter/model"), None);
    }

    #[tokio::test]
    async fn models_for_model_ignores_ids_no_harness_owns() {
        let home = temp_dir();
        let registry = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        // No harness owns these ids, so nothing is probed or listed.
        assert!(registry
            .models_for_model("openrouter/model")
            .await
            .is_empty());
        assert!(registry.models_for_model("codex").await.is_empty());
    }

    #[test]
    fn native_session_file_is_compact_and_owner_only() {
        let home = temp_dir();
        let registry = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        registry.save_native_session(Some("ronin-id"), HarnessKind::Codex, "native-id");
        let path = native_sessions_path(home.path());
        match std::fs::read_to_string(&path) {
            Ok(raw) => assert_eq!(raw.matches('\n').count(), 1, "{raw}"),
            Err(error) => panic!("read: {error}"),
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match std::fs::metadata(&path) {
                Ok(metadata) => assert_eq!(metadata.permissions().mode() & 0o777, 0o600),
                Err(error) => panic!("metadata: {error}"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn off_thread_save_persists_the_native_session() {
        let home = temp_dir();
        let registry = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        registry
            .save_native_session_off_thread(Some("ronin-id"), HarnessKind::OpenCode, "ses_1")
            .await;
        registry
            .save_native_session_off_thread(None, HarnessKind::Codex, "ignored")
            .await;
        let restored = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        assert_eq!(
            restored
                .native_session(Some("ronin-id"), HarnessKind::OpenCode)
                .as_deref(),
            Some("ses_1")
        );
        assert!(restored
            .native_session(Some("ronin-id"), HarnessKind::Codex)
            .is_none());
    }

    #[test]
    fn parses_claude_stream_delta() {
        let value = serde_json::json!({
            "type":"stream_event",
            "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}
        });
        assert_eq!(
            extract_delta(HarnessKind::Claude, &value).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn persists_native_session_mapping() {
        let home = tempfile::tempdir().unwrap();
        let registry = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        registry.save_native_session(Some("ronin-id"), HarnessKind::Codex, "native-id");
        registry.save_native_session(Some("ronin-id"), HarnessKind::Claude, "claude-native-id");
        let restored = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        assert_eq!(
            restored
                .native_session(Some("ronin-id"), HarnessKind::Codex)
                .as_deref(),
            Some("native-id")
        );
        assert_eq!(
            restored
                .native_session(Some("ronin-id"), HarnessKind::Claude)
                .as_deref(),
            Some("claude-native-id")
        );
    }

    fn temp_dir() -> tempfile::TempDir {
        match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        }
    }

    fn assistant(content: &str) -> AgentMessage {
        AgentMessage::Assistant {
            content: content.into(),
            tool_calls: None,
            reasoning: None,
        }
    }

    #[test]
    fn concurrent_registries_do_not_lose_native_sessions() {
        let home = temp_dir();
        // Two processes, each with its own stale in-memory copy.
        let first = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        let second = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        first.save_native_session(Some("a"), HarnessKind::Codex, "codex-a");
        second.save_native_session(Some("b"), HarnessKind::Claude, "claude-b");
        let restored = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        assert_eq!(
            restored
                .native_session(Some("a"), HarnessKind::Codex)
                .as_deref(),
            Some("codex-a")
        );
        assert_eq!(
            restored
                .native_session(Some("b"), HarnessKind::Claude)
                .as_deref(),
            Some("claude-b")
        );
    }

    #[test]
    fn clear_native_sessions_only_forgets_one_ronin_session() {
        let home = temp_dir();
        let registry = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        registry.save_native_session(Some("keep"), HarnessKind::Codex, "codex-keep");
        registry.save_native_session(Some("drop"), HarnessKind::Codex, "codex-drop");
        registry.save_native_session(Some("drop"), HarnessKind::OpenCode, "open-drop");
        registry.clear_native_sessions("drop");
        assert!(registry
            .native_session(Some("drop"), HarnessKind::Codex)
            .is_none());
        let restored = HarnessRegistry::new(home.path(), home.path(), PermissionMode::Default);
        assert!(restored
            .native_session(Some("drop"), HarnessKind::OpenCode)
            .is_none());
        assert_eq!(
            restored
                .native_session(Some("keep"), HarnessKind::Codex)
                .as_deref(),
            Some("codex-keep")
        );
    }

    #[test]
    fn opencode_plan_and_default_modes_use_the_read_only_plan_agent() {
        let cwd = temp_dir();
        for mode in [PermissionMode::Plan, PermissionMode::Default] {
            let args = harness_args(
                HarnessKind::OpenCode,
                "openai/gpt",
                None,
                None,
                &HarnessContext::new(cwd.path(), mode),
            );
            let joined = args.join(" ");
            assert!(joined.contains("--agent plan"), "{mode:?}: {joined}");
            assert!(
                !args.iter().any(|arg| arg == "--auto"),
                "{mode:?}: {joined}"
            );
        }
        let auto = harness_args(
            HarnessKind::OpenCode,
            "openai/gpt",
            Some("ses_1"),
            None,
            &HarnessContext::new(cwd.path(), PermissionMode::Auto),
        );
        assert!(auto.iter().any(|arg| arg == "--auto"));
        assert!(!auto.iter().any(|arg| arg == "--agent"));
        assert!(auto.join(" ").contains("--session ses_1"));
    }

    #[test]
    fn codex_and_claude_args_follow_the_permission_mode() {
        let cwd = temp_dir();
        let plan = harness_args(
            HarnessKind::Codex,
            "gpt",
            None,
            None,
            &HarnessContext::new(cwd.path(), PermissionMode::Plan),
        )
        .join(" ");
        assert!(plan.contains("sandbox_mode=\"read-only\""));
        assert!(plan.ends_with(" -"));
        let claude = harness_args(
            HarnessKind::Claude,
            "sonnet",
            None,
            Some("ronin-session"),
            &HarnessContext::new(cwd.path(), PermissionMode::Plan),
        )
        .join(" ");
        assert!(claude.contains("--permission-mode plan"));
        assert!(claude.contains("--session-id ronin-session"));
    }

    #[test]
    fn codex_streamed_message_is_not_emitted_twice() {
        let mut output = HarnessOutput::default();
        let delta =
            |text: &str| serde_json::json!({"type": "item.agentMessage.delta", "delta": text});
        let completed = |text: &str| serde_json::json!({"type": "item.completed", "item": {"type": "agent_message", "text": text}});
        let mut emitted = Vec::new();
        for event in [delta("Hel"), delta("lo"), completed("Hello")] {
            if let Some(text) = output.text_for(HarnessKind::Codex, &event) {
                emitted.push(text);
            }
        }
        assert_eq!(emitted, ["Hel", "lo"]);
        // A later message that was not streamed still arrives in full.
        assert_eq!(
            output
                .text_for(HarnessKind::Codex, &completed("Second"))
                .as_deref(),
            Some("Second")
        );
        assert!(output.emitted_text);
    }

    #[test]
    fn claude_final_result_is_suppressed_after_streaming() {
        let mut output = HarnessOutput::default();
        let delta = serde_json::json!({
            "type":"stream_event",
            "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}}
        });
        let result = serde_json::json!({"type": "result", "result": "hi"});
        assert_eq!(
            output.text_for(HarnessKind::Claude, &delta).as_deref(),
            Some("hi")
        );
        assert!(output.text_for(HarnessKind::Claude, &result).is_none());
        let mut fresh = HarnessOutput::default();
        assert_eq!(
            fresh.text_for(HarnessKind::Claude, &result).as_deref(),
            Some("hi")
        );
    }

    #[test]
    fn fresh_native_session_receives_instructions_and_history() {
        let messages = vec![
            AgentMessage::system("Project instructions from RONIN.md:\n\nUse tabs."),
            AgentMessage::user("first question"),
            assistant("first answer"),
            AgentMessage::user("follow up"),
        ];
        let prompt = match harness_prompt(&messages, false) {
            Some(prompt) => prompt,
            None => panic!("missing prompt"),
        };
        assert!(prompt.contains("Use tabs."));
        assert!(prompt.contains("User: first question"));
        assert!(prompt.contains("Assistant: first answer"));
        assert!(prompt.contains("<current_request>\nfollow up\n</current_request>"));
        // A resumed native session already holds that context.
        assert_eq!(
            harness_prompt(&messages, true).as_deref(),
            Some("follow up")
        );
        // No extra context: the prompt is sent verbatim.
        assert_eq!(
            harness_prompt(&[AgentMessage::user("solo")], false).as_deref(),
            Some("solo")
        );
        assert!(harness_prompt(&[assistant("no user")], false).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminating_a_harness_kills_its_process_group() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 60 & echo $!; wait"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        isolate_process_group(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => panic!("spawn: {error}"),
        };
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => panic!("missing stdout"),
        };
        let grandchild = match BufReader::new(stdout).lines().next_line().await {
            Ok(Some(line)) => match line.trim().parse::<i32>() {
                Ok(pid) => pid,
                Err(error) => panic!("pid {line:?}: {error}"),
            },
            other => panic!("no grandchild pid: {other:?}"),
        };
        let stderr_task = tokio::spawn(std::future::pending::<String>());
        terminate_child(&mut child, &stderr_task).await;
        assert!(matches!(stderr_task.await, Err(error) if error.is_cancelled()));
        let mut alive = true;
        for _ in 0..50 {
            // SAFETY: signal 0 only checks whether the process exists.
            alive = unsafe { libc::kill(grandchild, 0) } == 0;
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive, "grandchild {grandchild} survived cancellation");
    }
}
