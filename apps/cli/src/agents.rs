//! Custom agent definitions and isolated, permission-limited delegation.
use crate::{
    config::PermissionMode,
    frontmatter::{discover, matches_tool, parse, read_text, valid_pattern},
    harness::HarnessRegistry,
};
use async_trait::async_trait;
use futures::{future::BoxFuture, stream, StreamExt};
use ronin_agent_core::*;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    name: String,
    description: String,
    model: Option<String>,
    tools: Option<Vec<String>>,
    permission_mode: Option<PermissionMode>,
    max_rounds: Option<u32>,
    #[serde(skip)]
    max_credits_micro: Option<u64>,
    #[serde(skip)]
    instructions: String,
}

fn definition(text: &str) -> Result<Definition, String> {
    let (mut fields, instructions) = match parse(text) {
        Ok(value) => value,
        Err(e) => return Err(e),
    };
    if let Some(rounds) = fields.get_mut("max_rounds") {
        match rounds.as_str().and_then(|s| s.parse::<u32>().ok()) {
            Some(n) if n > 0 => *rounds = json!(n),
            _ => return Err("max_rounds must be a positive integer".into()),
        }
    }
    let cap = match fields
        .as_object_mut()
        .and_then(|fields| fields.remove("max_credits"))
    {
        None => None,
        Some(value) => match value.as_str().and_then(|s| s.parse::<f64>().ok()) {
            Some(n) if n.is_finite() && n > 0.0 => Some((n * 1_000_000.0).round() as u64),
            _ => return Err("max_credits must be finite and positive".into()),
        },
    };
    let mut agent = match serde_json::from_value::<Definition>(fields) {
        Ok(agent) => agent,
        Err(e) => return Err(e.to_string()),
    };
    if agent.name == "general"
        || agent.name.contains(char::is_whitespace)
        || agent.model.as_deref().is_some_and(|s| s.trim().is_empty())
    {
        return Err("invalid agent name or model (general is reserved)".into());
    }
    if agent
        .tools
        .iter()
        .flatten()
        .any(|name| !valid_pattern(name))
    {
        return Err("tools must be exact names or trailing-star patterns".into());
    }
    agent.max_credits_micro = cap;
    agent.instructions = instructions;
    Ok(agent)
}

impl Definition {
    fn allows(&self, name: &str) -> bool {
        name != "ask_user"
            && self
                .tools
                .as_ref()
                .is_none_or(|patterns| patterns.iter().any(|pattern| matches_tool(pattern, name)))
    }
}

/// Available child agents, including the built-in general agent.
#[derive(Clone)]
pub struct AgentCatalog(Arc<BTreeMap<String, Definition>>);
impl AgentCatalog {
    /// Load both scopes and return diagnostics for unreadable or invalid definitions.
    pub fn load(cwd: &Path, home: &Path) -> (Self, Vec<String>) {
        let mut agents = BTreeMap::new();
        agents.insert(
            "general".into(),
            Definition {
                name: "general".into(),
                description: "General-purpose agent with inherited limits.".into(),
                ..Definition::default()
            },
        );
        let warnings = discover(cwd, home, "agents", |folder, path| {
            if path.extension().is_none_or(|ext| ext != "md") {
                return Ok(());
            }
            let Some(file) = path.file_name() else {
                return Err("missing filename".into());
            };
            let text = match read_text(folder, Path::new(file)) {
                Ok(text) => text,
                Err(e) => return Err(e),
            };
            let agent = match definition(&text) {
                Ok(agent) => agent,
                Err(e) => return Err(e),
            };
            agents.insert(agent.name.clone(), agent);
            Ok(())
        });
        (Self(Arc::new(agents)), warnings)
    }

    /// Names and descriptions in name order.
    pub fn list(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, agent)| (name.as_str(), agent.description.as_str()))
    }
}

fn narrow(parent: PermissionMode, requested: Option<PermissionMode>) -> PermissionMode {
    use PermissionMode::*;
    for mode in [Plan, Default, AcceptEdits, Auto, Yolo] {
        if parent == mode || requested == Some(mode) {
            return mode;
        }
    }
    parent
}

struct ChildPolicy {
    run_id: Option<String>,
    parent: Arc<dyn PermissionAuthorizer>,
    parent_mode: PermissionMode,
    mode: PermissionMode,
    names: Vec<String>,
}

#[async_trait]
impl PermissionAuthorizer for ChildPolicy {
    async fn authorize(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        description: Option<&ToolPermissionDescription>,
        call_id: &str,
    ) -> bool {
        let name = tool.name();
        if name == "ask_user" || !self.names.iter().any(|allowed| allowed == &name) {
            return false;
        }
        let kind = tool.kind();
        if !matches!(kind, AgentToolKind::Read | AgentToolKind::Delegate) {
            // A looser parent could auto-approve a call that requires a manual decision
            // under the child's policy. No independent child prompt exists, so fail closed.
            match self.mode {
                PermissionMode::Plan => return false,
                PermissionMode::Default if self.parent_mode != self.mode => return false,
                PermissionMode::AcceptEdits
                    if self.parent_mode != self.mode && kind != AgentToolKind::Edit =>
                {
                    return false
                }
                _ => {}
            }
        }
        let scoped;
        let id = if let Some(run) = &self.run_id {
            scoped = format!("{run}/{call_id}");
            &scoped
        } else {
            call_id
        };
        self.parent.authorize(tool, args, description, id).await
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    match value.lock() {
        Ok(guard) => guard,
        Err(e) => e.into_inner(),
    }
}

// Record at tool completion, before a slow after-hook can reorder parallel edits.
// Nested wrappers forward individual changes, never the delegate's aggregate again.
struct ChildHooks {
    parent: Option<Arc<dyn ToolHooks>>,
    metadata: Arc<Mutex<ToolResultMetadata>>,
}
#[async_trait]
impl ToolHooks for ChildHooks {
    async fn before_tool(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        match &self.parent {
            Some(parent) => parent.before_tool(tool, args, id, cancel).await,
            None => Ok(()),
        }
    }
    async fn after_tool(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        id: &str,
        result: &ToolResult,
        cancel: &CancellationToken,
    ) {
        if tool.name() != "run_agents" {
            let mut metadata = lock(&self.metadata);
            metadata
                .file_changes
                .extend_from_slice(&result.metadata.file_changes);
            metadata
                .affected_paths
                .extend_from_slice(&result.metadata.affected_paths);
        }
        if let Some(parent) = &self.parent {
            parent.after_tool(tool, args, id, result, cancel).await;
        }
    }
}

/// Resolve a model ID against the same catalog as the parent run.
pub type ModelResolver =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<ModelSummary, String>> + Send + Sync>;
/// Receives agent name, child run ID, parent call ID and the original core event.
pub type ChildEvents = Arc<dyn Fn(&str, &str, &str, AgentLoopEvent) + Send + Sync>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    agent: String,
    prompt: String,
    description: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    tasks: Vec<Task>,
    #[serde(default)]
    parallel: bool,
}

/// One delegate tool per loop. Descendants share the same concurrency limit.
#[derive(Clone)]
pub struct AgentRunner {
    catalog: AgentCatalog,
    client: Arc<dyn CompletionClient>,
    resolve: ModelResolver,
    model: String,
    system: Arc<Vec<String>>,
    tools: Vec<DynTool>,
    authorizer: Arc<dyn PermissionAuthorizer>,
    hooks: Option<Arc<dyn ToolHooks>>,
    mode: PermissionMode,
    budget: Arc<CostBudget>,
    max_rounds: u32,
    web_search: bool,
    events: ChildEvents,
    depth: u8,
    scope: String,
    scoped: bool,
    slots: Arc<Semaphore>,
    permit: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    call_id: Arc<Mutex<String>>,
}

impl AgentRunner {
    /// Append run_agents after parent tool filtering. Pass only safety and project
    /// instructions in system. Without a parent authorizer no delegation is installed.
    pub fn install(
        options: &mut AgentLoopOptions,
        catalog: AgentCatalog,
        mode: PermissionMode,
        system: Vec<String>,
        resolve: ModelResolver,
        events: ChildEvents,
    ) {
        Self::install_scoped(options, catalog, mode, system, resolve, events, false)
    }

    pub(crate) fn install_scoped(
        options: &mut AgentLoopOptions,
        catalog: AgentCatalog,
        mode: PermissionMode,
        system: Vec<String>,
        resolve: ModelResolver,
        events: ChildEvents,
        scoped: bool,
    ) {
        let Some(authorizer) = options.authorizer.clone() else {
            return;
        };
        let runner = Self {
            catalog,
            client: options.client.clone(),
            resolve,
            model: options.model.clone(),
            system: Arc::new(system),
            tools: options.tools.clone(),
            authorizer,
            hooks: options.hooks.clone(),
            mode,
            budget: options.budget.clone(),
            max_rounds: options.max_rounds,
            web_search: options.web_search,
            events,
            depth: 0,
            scope: String::new(),
            scoped,
            slots: Arc::new(Semaphore::new(3)),
            permit: Arc::default(),
            call_id: Arc::default(),
        };
        runner.attach(options);
    }

    fn attach(self, options: &mut AgentLoopOptions) {
        // Core runs calls serially within each loop and emits ToolStart just before execute.
        let call_id = self.call_id.clone();
        let forward = options.on_event.take();
        options.on_event = Some(Arc::new(move |event| {
            if let AgentLoopEvent::ToolStart(name, _, id) = &event {
                if name == "run_agents" {
                    lock(&call_id).clone_from(id);
                }
            }
            if let Some(forward) = &forward {
                forward(event);
            }
        }));
        options.tools.push(Arc::new(self));
    }

    async fn acquire(&self, cancel: &CancellationToken) -> Option<OwnedSemaphorePermit> {
        tokio::select! {
            biased;
            _=cancel.cancelled()=>None,
            permit=self.slots.clone().acquire_owned()=>permit.ok()
        }
    }

    async fn child(
        &self,
        task: &Task,
        share: Option<u64>,
        metadata: Arc<Mutex<ToolResultMetadata>>,
        cancel: &CancellationToken,
    ) -> Result<AgentLoopResult, String> {
        let Some(agent) = self.catalog.0.get(&task.agent) else {
            return Err(format!("Unknown agent: {}", task.agent));
        };
        let model = agent.model.as_ref().map_or(&self.model, |id| id);
        let native_error =
            "Native harness models cannot run as subagents because their tools cannot be limited.";
        if HarnessRegistry::handles_model(model) {
            return Err(native_error.into());
        }
        let Some(permit) = self.acquire(cancel).await else {
            return Err("Cancelled".into());
        };
        let permit = Arc::new(Mutex::new(Some(permit)));
        let selected = tokio::select! {
            biased;
            _=cancel.cancelled()=>return Err("Cancelled".into()),
            model=(self.resolve)(model.clone())=>match model{Ok(model)=>model,Err(e)=>return Err(e)}
        };
        if HarnessRegistry::handles_model(&selected.model_id) {
            return Err(native_error.into());
        }
        let mode = narrow(self.mode, agent.permission_mode);
        let mut messages: Vec<_> = self
            .system
            .iter()
            .cloned()
            .map(AgentMessage::system)
            .collect();
        if !agent.instructions.is_empty() {
            messages.push(AgentMessage::system(agent.instructions.clone()));
        }
        messages.push(AgentMessage::user(task.prompt.clone()));
        let tools: Vec<_> = self
            .tools
            .iter()
            .filter(|tool| {
                let name = tool.name();
                name != "run_agents"
                    && agent.allows(&name)
                    && (mode != PermissionMode::Plan
                        || matches!(tool.kind(), AgentToolKind::Read | AgentToolKind::Delegate))
            })
            .cloned()
            .collect();
        let depth = self.depth + 1;
        let delegate = depth < 2 && agent.allows("run_agents");
        let mut names: Vec<_> = tools.iter().map(|tool| tool.name().into_owned()).collect();
        if delegate {
            names.push("run_agents".into());
        }
        let child_id = uuid::Uuid::new_v4().to_string();
        let run_id = format!("{}{child_id}", self.scope);
        let scope = if self.scoped {
            format!("{run_id}/")
        } else {
            String::new()
        };
        let authorizer = Arc::new(ChildPolicy {
            run_id: self.scoped.then_some(child_id),
            parent: self.authorizer.clone(),
            parent_mode: self.mode,
            mode,
            names,
        });
        let budget = Arc::new(CostBudget::child(
            self.budget.clone(),
            agent.max_credits_micro.into_iter().chain(share).min(),
        ));
        let max_rounds = agent
            .max_rounds
            .map_or(self.max_rounds, |n| n.min(self.max_rounds));
        let hooks = Arc::new(ChildHooks {
            parent: self.hooks.clone(),
            metadata: metadata.clone(),
        });
        let events = self.events.clone();
        let name = task.agent.clone();
        let parent_call = format!("{}{}", self.scope, lock(&self.call_id));
        let on_event = Arc::new(move |event: AgentLoopEvent| {
            // Accumulate even if a later generation fails and no loop result is returned.
            let charge = match &event {
                AgentLoopEvent::RoundCost(cost, _) => Some(*cost),
                AgentLoopEvent::ToolEnd(_, _, _, _, _, details, _) => details.cost_micro,
                _ => None,
            };
            if let Some(cost) = charge {
                let mut result = lock(&metadata);
                let total = result.cost_micro.get_or_insert(0);
                *total = total.saturating_add(cost);
            }
            events(&name, &run_id, &parent_call, event);
        });
        let mut options = AgentLoopOptions {
            client: self.client.clone(),
            model: selected.model_id,
            messages,
            tools,
            max_rounds,
            budget: budget.clone(),
            supports_images: selected.supports_images,
            reasoning_effort: None,
            hooks: Some(hooks.clone()),
            temperature: None,
            max_output_tokens: selected.max_output_tokens,
            context_window: Some(selected.context_window),
            context_limit_ratio: 0.9,
            session_id: None,
            cache_control: true,
            web_search: self.web_search,
            authorizer: Some(authorizer.clone()),
            cancel: cancel.child_token(),
            resume_generation_id: None,
            on_event: Some(on_event),
            on_checkpoint: None,
        };
        if delegate {
            Self {
                model: options.model.clone(),
                tools: options.tools.clone(),
                authorizer,
                hooks: Some(hooks),
                mode,
                budget,
                max_rounds,
                depth,
                scope,
                permit: permit.clone(),
                call_id: Arc::default(),
                ..self.clone()
            }
            .attach(&mut options);
        }
        let result = run_agent_loop(options).await;
        drop(permit);
        result.map_err(|e| e.to_string())
    }
}

#[async_trait]
impl AgentTool for AgentRunner {
    fn definition(&self) -> AgentToolDefinition {
        let mut description = String::from("Delegate isolated tasks. Available agents:");
        for (name, summary) in self.catalog.list() {
            description.push_str("\n- ");
            description.extend(
                name.chars()
                    .chain([':', ' '])
                    .chain(summary.chars())
                    .take(500),
            );
        }
        AgentToolDefinition {
            name: "run_agents".into(),
            description,
            parameters: json!({
                "type":"object","required":["tasks"],"additionalProperties":false,
                "properties":{"parallel":{"type":"boolean","default":false},"tasks":{"type":"array","minItems":1,"maxItems":8,
                    "items":{"type":"object","required":["agent","prompt","description"],"additionalProperties":false,
                        "properties":{"agent":{"type":"string"},"prompt":{"type":"string"},"description":{"type":"string"}}}}}
            }),
        }
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Delegate
    }
    async fn execute(&self, args: &Value, cancel: &CancellationToken) -> ToolResult {
        let input = match serde_json::from_value::<Input>(args.clone()) {
            Ok(input) => input,
            Err(e) => return ToolResult::error(e.to_string()),
        };
        if !(1..=8).contains(&input.tasks.len())
            || input.tasks.iter().any(|t| {
                t.agent.trim().is_empty()
                    || t.prompt.trim().is_empty()
                    || t.description.trim().is_empty()
            })
        {
            return ToolResult::error(
                "Supply 1–8 tasks with non-empty agent, prompt and description.",
            );
        }
        let metadata = Arc::new(Mutex::new(ToolResultMetadata {
            cost_micro: Some(0),
            ..ToolResultMetadata::default()
        }));
        // A suspended parent must not consume the last permit needed by its children.
        let suspended = lock(&self.permit).take().is_some();
        // Concurrent children cannot see each other's unreported spending, so split the budget.
        let share = self
            .budget
            .remaining()
            .filter(|_| input.parallel)
            .map(|remaining| remaining / input.tasks.len().max(1) as u64);
        let results = stream::iter(input.tasks)
            .map(|task| {
                let metadata = metadata.clone();
                async move {
                    match self.child(&task, share, metadata, cancel).await {
                        Ok(result) => json!({
                            "agent": task.agent, "description": task.description,
                            "final_text": result.final_text, "stop_reason": result.stop_reason
                        }),
                        Err(error) => json!({
                            "agent": task.agent, "description": task.description,
                            "error": error, "stop_reason": "error"
                        }),
                    }
                }
            })
            .buffered(if input.parallel { 8 } else { 1 })
            .collect::<Vec<_>>()
            .await;
        if suspended {
            let permit = self.acquire(cancel).await;
            *lock(&self.permit) = permit;
        }
        let mut result = ToolResult::ok(Value::Array(results).to_string());
        result.metadata = std::mem::take(&mut *lock(&metadata));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    fn catalog() -> AgentCatalog {
        let (Ok(home), Ok(cwd)) = (tempfile::tempdir(), tempfile::tempdir()) else {
            panic!("tempdir")
        };
        for (root, summary) in [(home.path(), "user"), (cwd.path(), "project")] {
            let folder = root.join(".ronin/agents");
            assert!(fs::create_dir_all(&folder).is_ok());
            assert!(fs::write(folder.join("limited.md"),format!("---\nname: limited\ndescription: {summary}\nmodel: other\ntools: [ed*, ask_user, missing]\npermission_mode: yolo\nmax_rounds: 1\nmax_credits: 0.000005\n---\nlimited instructions")).is_ok());
        }
        let folder = cwd.path().join(".ronin/agents");
        assert!(fs::write(
            folder.join("native.md"),
            "---\nname: native\ndescription: native\nmodel: codex/test\n---\nbody"
        )
        .is_ok());
        assert!(fs::write(
            folder.join("bad.md"),
            "---\nname: bad\ndescription: bad\nmax_credits: nan\n---\nbody"
        )
        .is_ok());
        let (catalog, warnings) = AgentCatalog::load(cwd.path(), home.path());
        assert_eq!(warnings.len(), 1);
        assert!(catalog.list().any(|entry| entry == ("limited", "project")));
        catalog
    }

    struct FakeTool(&'static str, AgentToolKind);
    #[async_trait]
    impl AgentTool for FakeTool {
        fn definition(&self) -> AgentToolDefinition {
            AgentToolDefinition {
                name: self.0.into(),
                description: String::new(),
                parameters: json!({}),
            }
        }
        fn kind(&self) -> AgentToolKind {
            self.1
        }
        async fn execute(&self, args: &Value, _: &CancellationToken) -> ToolResult {
            let mut result = ToolResult::ok("done");
            let path = args["path"].to_string();
            result.metadata.affected_paths.push(path.clone());
            result.metadata.file_changes.push(FileChange {
                path,
                before: None,
                after: "created".into(),
            });
            result
        }
    }

    #[derive(Default)]
    struct Fake {
        requests: Mutex<Vec<AgentCompletionRequest>>,
        events: Mutex<Vec<(String, String, String)>>,
        active: AtomicUsize,
        peak: AtomicUsize,
        stops: AtomicUsize,
        permissions: AtomicUsize,
    }
    #[async_trait]
    impl PermissionAuthorizer for Fake {
        async fn authorize(
            &self,
            _: &dyn AgentTool,
            _: &Value,
            _: Option<&ToolPermissionDescription>,
            id: &str,
        ) -> bool {
            self.permissions.fetch_add(1, Ordering::SeqCst);
            id != "denied"
        }
    }

    fn task(agent: &str, prompt: &str) -> Value {
        json!({"agent":agent,"description":prompt,"prompt":prompt})
    }

    #[async_trait]
    impl CompletionClient for Fake {
        async fn create_completion(
            &self,
            request: AgentCompletionRequest,
            _: &CancellationToken,
        ) -> Result<CompletionStream, AgentLoopError> {
            let Some(AgentMessage::User { content }) = request
                .messages
                .iter()
                .find(|m| matches!(m, AgentMessage::User { .. }))
            else {
                panic!("missing task")
            };
            let prompt = content.text().into_owned();
            let first = matches!(request.messages.last(), Some(AgentMessage::User { .. }));
            lock(&self.requests).push(request);
            let count = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(count, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(if prompt == "slow" { 60 } else { 5 })).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            if prompt == "fail" {
                return Err(AgentLoopError::new("failed", "child failed", false));
            }
            if prompt == "wait" {
                return Ok(CompletionStream {
                    generation_id: prompt,
                    events: Box::pin(stream::pending()),
                });
            }
            let mut events = Vec::new();
            let mut finish_reason = FinishReason::Complete;
            if first
                && matches!(
                    prompt.as_str(),
                    "nested" | "slow" | "fast" | "denied" | "leaf"
                )
            {
                let (tool_name, args) = if prompt == "nested" {
                    (
                        "run_agents",
                        json!({"parallel":true,"tasks":[task("general","leaf"),task("general","leaf")]}),
                    )
                } else {
                    ("edit", json!({"path":prompt}))
                };
                events.push(GenerationStreamEvent::ToolCall {
                    tool_call_id: prompt.clone(),
                    tool_name: tool_name.into(),
                    args: args.to_string(),
                });
                finish_reason = FinishReason::ToolCalls;
            } else {
                events.push(GenerationStreamEvent::Delta {
                    text: prompt.clone(),
                });
            }
            events.push(GenerationStreamEvent::Done {
                message_id: None,
                usage: None,
                cost_micro: Some(2),
                finish_reason,
            });
            Ok(CompletionStream {
                generation_id: prompt,
                events: Box::pin(stream::iter(events.into_iter().map(Ok))),
            })
        }
        async fn resume_completion(
            &self,
            _: &str,
            _: &CancellationToken,
        ) -> Result<CompletionStream, AgentLoopError> {
            panic!("must not resume parent")
        }
        async fn stop_generation(&self, _: &str) -> Result<(), AgentLoopError> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn options(fake: &Arc<Fake>, mode: PermissionMode, rounds: u32, cap: u64) -> AgentLoopOptions {
        let mut options = AgentLoopOptions {
            client: fake.clone(),
            model: "parent".into(),
            messages: vec![AgentMessage::user("private transcript")],
            tools: vec![
                Arc::new(FakeTool("ask_user", AgentToolKind::Interact)),
                Arc::new(FakeTool("edit", AgentToolKind::Edit)),
                create_update_plan_tool(),
            ],
            max_rounds: rounds,
            budget: Arc::new(CostBudget::new(Some(cap))),
            supports_images: false,
            reasoning_effort: None,
            hooks: None,
            temperature: None,
            max_output_tokens: None,
            context_window: None,
            context_limit_ratio: 0.9,
            session_id: Some("private id".into()),
            cache_control: true,
            web_search: true,
            authorizer: Some(fake.clone()),
            cancel: CancellationToken::new(),
            resume_generation_id: None,
            on_event: None,
            on_checkpoint: None,
        };
        let sink = fake.clone();
        AgentRunner::install(
            &mut options,
            catalog(),
            mode,
            vec!["safety".into(), "project".into()],
            Arc::new(|model_id| {
                Box::pin(async move {
                    Ok(ModelSummary {
                        model_id,
                        display_name: String::new(),
                        category: String::new(),
                        supports_tools: true,
                        supports_images: false,
                        max_output_tokens: None,
                        reasoning_efforts: vec![],
                        context_window: 10000,
                        credit_price_micro: None,
                    })
                })
            }),
            Arc::new(move |name, run, id, event| {
                if matches!(event, AgentLoopEvent::RoundStart(_)) {
                    lock(&sink.events).push((name.into(), run.into(), id.into()));
                }
            }),
        );
        if let Some(callback) = &options.on_event {
            callback(AgentLoopEvent::ToolStart(
                "run_agents".into(),
                "{}".into(),
                "parent-call".into(),
            ));
        }
        options
    }
    fn delegate(options: &AgentLoopOptions) -> &dyn AgentTool {
        let Some(tool) = options.tools.last() else {
            panic!("missing tool")
        };
        assert_eq!(tool.kind(), AgentToolKind::Delegate);
        tool.as_ref()
    }
    fn results(result: &ToolResult) -> Value {
        match serde_json::from_str(&result.result) {
            Ok(value) => value,
            Err(e) => panic!("{e}"),
        }
    }

    #[tokio::test]
    async fn narrowed_requests_isolate_messages_and_preserve_parent_veto() {
        let fake = Arc::new(Fake::default());
        let options = options(&fake, PermissionMode::Default, 4, 6);
        let result = delegate(&options)
            .execute(
                &json!({"tasks":[task("limited","denied"),task("limited","fast")]}),
                &options.cancel,
            )
            .await;
        assert_eq!(results(&result)[0]["stop_reason"], "max_rounds");
        assert_eq!(result.metadata.cost_micro, Some(4));
        assert_eq!(options.budget.remaining(), Some(2));
        assert_eq!(result.metadata.file_changes.len(), 1);
        assert_eq!(fake.permissions.load(Ordering::SeqCst), 2);
        assert_eq!(fake.peak.load(Ordering::SeqCst), 1);
        let requests = lock(&fake.requests);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].max_cost_micro, Some(5));
        assert_eq!(requests[1].max_cost_micro, Some(4));
        assert_eq!(requests[0].model, "other");
        assert_eq!(requests[0].tools.len(), 1);
        assert_eq!(requests[0].tools[0].name, "edit");
        assert_eq!(requests[0].session_id, None);
        assert_eq!(requests[0].web_search, Some(true));
        assert_eq!(
            requests[0].messages,
            vec![
                AgentMessage::system("safety"),
                AgentMessage::system("project"),
                AgentMessage::system("limited instructions"),
                AgentMessage::user("denied")
            ]
        );
        let events = lock(&fake.events);
        assert_eq!(events[0].0, "limited");
        assert_ne!(events[0].1, events[1].1);
        assert_eq!(events[0].2, "parent-call");
    }

    #[tokio::test]
    async fn parallel_order_and_failures() {
        let fake = Arc::new(Fake::default());
        let options = options(&fake, PermissionMode::Auto, 1, 100);
        let tool = delegate(&options);
        for tasks in [vec![], vec![task("general", "x"); 9]] {
            assert!(
                tool.execute(&json!({"tasks":tasks}), &options.cancel)
                    .await
                    .is_error
            );
        }
        let input = json!({"parallel":true,"tasks":[task("general","slow"),task("general","fail"),task("native","x"),task("general","fast"),task("general","end")]});
        let result = tool.execute(&input, &options.cancel).await;
        let output = results(&result);
        assert_eq!(output[0]["description"], "slow");
        assert_eq!(output[1]["error"], "child failed");
        assert!(output[2]["error"]
            .as_str()
            .is_some_and(|e| e.contains("cannot be limited")));
        assert_eq!(output[4]["final_text"], "end");
        assert_eq!(result.metadata.affected_paths, ["\"fast\"", "\"slow\""]);
        assert_eq!(result.metadata.file_changes[0].path, "\"fast\"");
        assert_eq!(result.metadata.cost_micro, Some(6));
        assert_eq!(fake.peak.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn nested_limit_is_shared_and_waiting_parents_release_slots() {
        let fake = Arc::new(Fake::default());
        let options = options(&fake, PermissionMode::Auto, 1, 100);
        let input = json!({"parallel":true,"tasks":vec![task("general","nested");4]});
        let Ok(result) = tokio::time::timeout(
            Duration::from_secs(3),
            delegate(&options).execute(&input, &options.cancel),
        )
        .await
        else {
            panic!("deadlock")
        };
        assert_eq!(fake.peak.load(Ordering::SeqCst), 3);
        assert_eq!(result.metadata.file_changes.len(), 8);
        assert_eq!(result.metadata.cost_micro, Some(24));
        assert_eq!(options.budget.remaining(), Some(76));
        assert_eq!(
            lock(&fake.events)
                .iter()
                .filter(|e| e.2 == "nested")
                .count(),
            8
        );
        let requests = lock(&fake.requests);
        // Each of the four children may spend a quarter of the budget at most.
        assert!(requests
            .iter()
            .all(|r| r.max_cost_micro.is_some_and(|cost| cost <= 25)));
        assert_eq!(requests.len(), 12);
        for request in requests.iter() {
            assert!(!request.tools.iter().any(|t| t.name == "ask_user"));
            let parent = matches!(request.messages.last(),Some(AgentMessage::User{content}) if content.text()=="nested");
            assert_eq!(request.tools.iter().any(|t| t.name == "run_agents"), parent);
        }
    }

    #[tokio::test]
    async fn cancellation_reaches_active_and_queued_tasks() {
        let fake = Arc::new(Fake::default());
        let options = options(&fake, PermissionMode::Plan, 2, 100);
        let input = json!({"parallel":true,"tasks":vec![task("general","wait");8]});
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(80)).await;
            options.cancel.cancel();
        };
        let (result, ()) =
            tokio::join!(delegate(&options).execute(&input, &options.cancel), cancel);
        assert_eq!(results(&result)[0]["stop_reason"], "aborted");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 3);
        let requests = lock(&fake.requests);
        assert_eq!(requests.len(), 3);
        assert!(requests
            .iter()
            .all(|r| !r.tools.iter().any(|t| t.name == "edit")));
    }

    #[tokio::test]
    async fn stricter_policy_blocks_automatic_grants() {
        use PermissionMode::*;
        let modes = [Plan, Default, AcceptEdits, Auto, Yolo];
        for (i, parent) in modes.iter().enumerate() {
            for (j, requested) in modes.iter().enumerate() {
                assert_eq!(narrow(*parent, Some(*requested)), modes[i.min(j)]);
            }
        }
        let parent = Arc::new(Fake::default());
        let mut policy = ChildPolicy {
            run_id: None,
            parent: parent.clone(),
            parent_mode: Yolo,
            mode: Default,
            names: vec!["edit".into(), "shell".into()],
        };
        let edit = FakeTool("edit", AgentToolKind::Edit);
        assert!(!policy.authorize(&edit, &Value::Null, None, "id").await);
        policy.mode = AcceptEdits;
        assert!(policy.authorize(&edit, &Value::Null, None, "id").await);
        assert!(
            !policy
                .authorize(
                    &FakeTool("shell", AgentToolKind::Shell),
                    &Value::Null,
                    None,
                    "id"
                )
                .await
        );
        assert!(
            !policy
                .authorize(
                    &FakeTool("missing", AgentToolKind::Edit),
                    &Value::Null,
                    None,
                    "id"
                )
                .await
        );
        assert_eq!(parent.permissions.load(Ordering::SeqCst), 1);
    }
}
