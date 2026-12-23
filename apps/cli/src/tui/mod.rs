//! Interactive inline terminal UI for `ronin`.
//!
//! The UI keeps the user's terminal scrollback: finished output is inserted
//! above a small inline viewport that hosts the composer, live status, and
//! modals. Submodules split the concerns:
//!
//! - `guard`: raw-mode RAII and panic-safe terminal restoration
//! - `theme`: semantic colors (Auto/Dark/Light, `NO_COLOR`)
//! - `text`: sanitization, display width, wrapping
//! - `markdown`: streaming answer renderer
//! - `composer`: multiline prompt editor and slash autocomplete
//! - `modals`: model/session pickers, permission and question prompts
//! - `render`: scrollback transcript, tool cards, and live-area drawing

mod composer;
mod guard;
mod markdown;
mod modals;
mod render;
mod text;
mod theme;

use self::{
    composer::{read_input, Composer},
    modals::{
        handle_permission_key, handle_question_key, model_picker, prompt_permission,
        session_picker, PermissionDecision, PermissionKey, PermissionRequest, PermissionView,
        QuestionKey, QuestionPrompt, QuestionRequest, TuiAuthorizer, TuiQuestioner,
    },
    render::{
        banner, close_segment, commit_change_diff, commit_help, commit_turn_stats,
        commit_turn_summary, commit_user_prompt, credits, draw_running, git_branch,
        handle_run_event, note, short_id, BannerInfo, Screen, TurnView,
    },
    theme::Tone,
};
use crate::{
    client::RoninApiClient,
    config::{load_config_with_overrides, PermissionMode, RoninConfig, ThemeMode},
    context::init_content,
    extensions::Extensions,
    permissions::{resolve_permission_mode, PermissionController},
    run::{compact_session, is_project_instruction, run_prompt, RunRequest},
    storage::{user_home_dir, LocalSession, SessionStore},
};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use ronin_agent_core::{create_mutation_tools, diff_file_changes, undo_file_changes};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Runs the interactive TUI until the user quits. Returns the process exit
/// code; the terminal is restored on every exit path, including panics.
#[allow(clippy::too_many_arguments)]
pub async fn run_tui(
    client: RoninApiClient,
    config: RoninConfig,
    store: Arc<SessionStore>,
    cwd: &Path,
    model: Option<String>,
    session: Option<LocalSession>,
    max_credits: Option<f64>,
    api_url_override: Option<String>,
    dangerous: bool,
    web_search: bool,
) -> Result<i32, String> {
    let mut screen = match Screen::open(config.theme) {
        Ok(screen) => screen,
        Err(error) => return Err(error),
    };
    let permission_mode = resolve_permission_mode(config.permission_mode, dangerous);
    let startup = CancellationToken::new();
    let mut loading = tokio::spawn({
        let (cwd, config, cancel) = (cwd.to_path_buf(), config.clone(), startup.clone());
        async move { Arc::new(Extensions::load(&cwd, &user_home_dir(), &config, vec![], cancel).await) }
    });
    let mut app = App {
        extensions: None,
        effort: None,
        client,
        config,
        store,
        cwd,
        home: user_home_dir(),
        max_credits,
        api_url_override,
        dangerous,
        web_search,
        model: String::new(),
        session,
        permission_mode,
        branch: git_branch(cwd),
    };
    let result = app.run(&mut screen, model, &mut loading).await;
    // Shut down before cancelling: cancellation kills servers without a graceful exit.
    if let Some(ext) = app.extensions {
        ext.shutdown().await
    } else {
        startup.cancel();
        // A finished handle may already have been consumed; dropping it stops the servers.
        if !loading.is_finished() {
            if let Ok(ext) = loading.await {
                ext.shutdown().await
            }
        }
    }
    screen.close();
    result
}

/// Shows a searchable picker over this workspace's sessions and returns the
/// chosen session ID, or `Ok(None)` when the user cancels.
///
/// # Errors
/// Fails when the workspace has no sessions or the terminal cannot be used.
pub async fn pick_session_interactive(
    store: &SessionStore,
    cwd: &Path,
    theme: ThemeMode,
) -> Result<Option<String>, String> {
    // Summaries skip transcripts; this runs before the picker opens, so the
    // borrowed store need not move onto a blocking worker.
    let sessions = store.list_summaries(Some(cwd));
    if sessions.is_empty() {
        return Err("No local session exists for this workspace.".into());
    }
    let mut screen = match Screen::open(theme) {
        Ok(screen) => screen,
        Err(error) => return Err(error),
    };
    let result = session_picker(&mut screen, &sessions, None).await;
    screen.close();
    result
}

/// Whether the main loop keeps going after a slash command.
enum Flow {
    Continue,
    Exit,
}

/// Mutable state of one interactive session.
struct App<'a> {
    extensions: Option<Arc<Extensions>>,
    effort: Option<String>,
    client: RoninApiClient,
    config: RoninConfig,
    store: Arc<SessionStore>,
    cwd: &'a Path,
    home: PathBuf,
    max_credits: Option<f64>,
    api_url_override: Option<String>,
    dangerous: bool,
    web_search: bool,
    model: String,
    session: Option<LocalSession>,
    permission_mode: PermissionMode,
    branch: Option<String>,
}

impl App<'_> {
    async fn run(
        &mut self,
        screen: &mut Screen,
        model: Option<String>,
        loading: &mut tokio::task::JoinHandle<Arc<Extensions>>,
    ) -> Result<i32, String> {
        self.model = match model {
            Some(model) => model,
            None => match model_picker(screen, &self.client, "").await {
                Ok(Some(model)) => model,
                Ok(None) => return Ok(0),
                Err(error) => return Err(error),
            },
        };
        banner(
            screen,
            &BannerInfo {
                model: &self.model,
                cwd: self.cwd,
                branch: self.branch.as_deref(),
                session: self.session.as_ref(),
                mode: self.permission_mode,
                dangerous: self.dangerous,
            },
        );
        let mut composer = Composer::new();
        loop {
            if let Err(error) = screen.take_failure() {
                return Err(error);
            }
            let status = render::status_line(
                &self.model,
                self.branch.as_deref(),
                self.session.as_ref(),
                &screen.theme,
            );
            let input = tokio::select! {
              result=&mut *loading,if self.extensions.is_none()=>{
                 let ext=match result{Ok(ext)=>ext,Err(e)=>return Err(e.to_string())};
                 for message in &ext.warnings{note(screen,message,Tone::Warning)}
                 self.extensions=Some(ext);
                 continue
              }
              input=read_input(screen,&mut composer,&status,&mut self.permission_mode)=>input
            };
            let input = match input {
                Ok(Some(input)) => input,
                Ok(None) => {
                    if self.session.is_some() {
                        note(
                            screen,
                            "Session saved — run `ronin --continue` to pick it back up.",
                            Tone::Muted,
                        );
                    }
                    return Ok(0);
                }
                Err(error) => return Err(error),
            };
            let value = input.trim();
            if value.is_empty() {
                continue;
            }
            // Leaving must not wait for a slow MCP server to start.
            if matches!(value, "/exit" | "/quit") {
                commit_user_prompt(screen, value);
                return Ok(0);
            }
            if self.extensions.is_none() {
                let ext = match (&mut *loading).await {
                    Ok(ext) => ext,
                    Err(e) => return Err(e.to_string()),
                };
                for message in &ext.warnings {
                    note(screen, message, Tone::Warning)
                }
                self.extensions = Some(ext);
            }
            commit_user_prompt(screen, value);
            if value.starts_with('/') {
                match self.run_command(screen, value).await {
                    Flow::Continue => continue,
                    Flow::Exit => return Ok(0),
                }
            }
            self.submit_prompt(screen, value).await;
        }
    }

    /// Persists `session`, reporting failures as a note. Returns the saved copy.
    fn save(&self, screen: &mut Screen, session: &LocalSession) -> Option<LocalSession> {
        match self.store.save(session) {
            Ok(saved) => Some(saved),
            Err(error) => {
                note(
                    screen,
                    &format!("Could not save the session: {error}"),
                    Tone::Error,
                );
                None
            }
        }
    }

    async fn run_command(&mut self, screen: &mut Screen, value: &str) -> Flow {
        match value {
            "/help" => commit_help(screen),
            "/exit" | "/quit" => return Flow::Exit,
            "/cost" => {
                let spent = match &self.session {
                    Some(session) => session.cost_micro,
                    None => 0,
                };
                note(
                    screen,
                    &format!("{} credits spent in this session.", credits(spent)),
                    Tone::Muted,
                );
            }
            "/clear" => self.clear_conversation(screen),
            "/diff" => self.show_diff(screen),
            "/undo" => self.undo(screen),
            "/compact" => self.compact(screen).await,
            "/web" => note(
                screen,
                &format!(
                    "Web search is {}. Use /web on or /web off.",
                    if self.web_search { "on" } else { "off" }
                ),
                Tone::Muted,
            ),
            "/web on" => {
                self.web_search = true;
                note(
                    screen,
                    "Web search enabled for this CLI session.",
                    Tone::Success,
                );
            }
            "/web off" => {
                self.web_search = false;
                note(
                    screen,
                    "Web search disabled for this CLI session.",
                    Tone::Muted,
                );
            }
            "/model" | "/models" => self.pick_model(screen).await,
            "/mcp" | "/skills" | "/agents" => {
                if let Some(ext) = &self.extensions {
                    let lines: Vec<String> = match value {
                        "/mcp" => ext
                            .mcp
                            .status()
                            .into_iter()
                            .map(|s| {
                                format!(
                                    "{}  {}  {} tools",
                                    s.name,
                                    serde_json::json!(s.state),
                                    s.tool_count
                                )
                            })
                            .collect(),
                        "/skills" => ext
                            .skills
                            .list()
                            .map(|(name, desc)| format!("/{name}  {desc}"))
                            .collect(),
                        _ => ext
                            .agents
                            .list()
                            .map(|(name, desc)| format!("{name}  {desc}"))
                            .collect(),
                    };
                    if lines.is_empty() {
                        note(screen, "None configured.", Tone::Muted)
                    }
                    for line in lines {
                        note(screen, &line, Tone::Muted)
                    }
                }
            }
            "/sessions" => self.switch_session(screen).await,
            _ => {
                if let Some(rest) = value.strip_prefix("/model ") {
                    self.set_model(screen, rest.trim()).await;
                } else if value == "/effort" || value.starts_with("/effort ") {
                    let level = value.trim_start_matches("/effort").trim();
                    match self.client.resolve_model(&self.model).await {
                        Ok(Some(m)) if !m.reasoning_efforts.is_empty() => {
                            if m.reasoning_efforts.iter().any(|v| v == level) {
                                self.effort = Some(level.to_owned());
                                note(screen, &format!("Effort set to {level}."), Tone::Success)
                            } else {
                                note(
                                    screen,
                                    &format!(
                                        "Available effort levels are {}.",
                                        m.reasoning_efforts.join(", ")
                                    ),
                                    Tone::Muted,
                                )
                            }
                        }
                        _ => note(
                            screen,
                            "This model has no available effort levels.",
                            Tone::Warning,
                        ),
                    }
                } else if is_init_command(value) {
                    let force = value.split_whitespace().any(|part| part == "--force");
                    match self.init(screen, force).await {
                        Ok(()) => note(screen, "Created RONIN.md.", Tone::Success),
                        Err(error) => note(screen, &error, Tone::Error),
                    }
                } else if let Some(ext) = &self.extensions {
                    let command = value.trim_start_matches('/');
                    let (name, args) = command
                        .split_once(char::is_whitespace)
                        .map_or((command, ""), |v| v);
                    if ext.skills.list().any(|(id, _)| id == name) {
                        if crate::harness::HarnessRegistry::handles_model(&self.model) {
                            note(
                                screen,
                                "Skills are unavailable with native harness models.",
                                Tone::Warning,
                            );
                            return Flow::Continue;
                        }
                        match ext.skills.expand(name, args.trim()) {
                            Ok(prompt) => self.submit_prompt(screen, &prompt).await,
                            Err(e) => note(screen, &e, Tone::Error),
                        }
                        return Flow::Continue;
                    }
                    note(
                        screen,
                        &format!("Unknown command {value}. Type / to browse commands or /help."),
                        Tone::Warning,
                    );
                }
            }
        }
        Flow::Continue
    }

    fn clear_conversation(&mut self, screen: &mut Screen) {
        let Some(mut session) = self.session.take() else {
            note(screen, "Conversation history cleared.", Tone::Muted);
            return;
        };
        session.messages.retain(is_project_instruction);
        session.context_percent = None;
        session.last_usage = None;
        session.active_generation_id = None;
        session.pending_turn_base = None;
        session.last_turn_changes.clear();
        session.last_turn_affected_paths.clear();
        session.last_turn_commands.clear();
        // Native harnesses keep their own transcript; forget it too.
        self.client
            .clear_native_sessions(&session.provider_session_id);
        let saved = self.save(screen, &session);
        self.session = Some(match saved {
            Some(saved) => saved,
            None => session,
        });
        note(
            screen,
            "Conversation history cleared (project instructions kept).",
            Tone::Muted,
        );
    }

    fn show_diff(&self, screen: &mut Screen) {
        match self.session.as_ref() {
            Some(current) if !current.last_turn_changes.is_empty() => {
                commit_change_diff(screen, &diff_file_changes(&current.last_turn_changes));
            }
            Some(current) if !current.last_turn_affected_paths.is_empty() => note(
                screen,
                "A detailed diff was not retained for the latest native edit.",
                Tone::Warning,
            ),
            _ => note(screen, "No file changes to show.", Tone::Muted),
        }
    }

    fn undo(&mut self, screen: &mut Screen) {
        let Some(mut current) = self.session.take() else {
            note(screen, "No file changes to undo.", Tone::Muted);
            return;
        };
        if current.last_turn_changes.is_empty() {
            note(
                screen,
                if current.last_turn_affected_paths.is_empty() {
                    "No file changes to undo."
                } else {
                    "The latest native edit is not undoable because its before-image was not retained."
                },
                Tone::Warning,
            );
            self.session = Some(current);
            return;
        }
        match undo_file_changes(self.cwd, &current.last_turn_changes) {
            Ok(paths) => {
                current.last_turn_changes.clear();
                current.last_turn_affected_paths.clear();
                current.last_turn_commands.clear();
                if let Some(saved) = self.save(screen, &current) {
                    current = saved;
                }
                note(
                    screen,
                    &format!("Undid the latest turn's changes to {}.", paths.join(", ")),
                    Tone::Success,
                );
            }
            Err(error) => {
                if !error.restored_paths.is_empty() {
                    current
                        .last_turn_changes
                        .retain(|change| !error.restored_paths.contains(&change.path));
                    current
                        .last_turn_affected_paths
                        .retain(|path| !error.restored_paths.contains(path));
                    if let Some(saved) = self.save(screen, &current) {
                        current = saved;
                    }
                }
                note(screen, &error.to_string(), Tone::Error);
            }
        }
        self.session = Some(current);
    }

    async fn compact(&mut self, screen: &mut Screen) {
        let Some(current) = self.session.take() else {
            note(screen, "Nothing to compact yet.", Tone::Warning);
            return;
        };
        let internal = match self.config.internal_model.as_deref() {
            Some(model) => model.to_string(),
            None => self.model.clone(),
        };
        note(screen, "Compacting context…", Tone::Muted);
        // Draw once so the user sees the request is in flight.
        let _ = screen.draw(|_| {});
        let budget = ronin_agent_core::CostBudget::new(
            self.max_credits
                .or(self.config.max_credits)
                .map(|n| (n * 1e6).round() as u64),
        );
        let cancel = CancellationToken::new();
        let operation = compact_session(
            &self.client,
            &self.store,
            current.clone(),
            &internal,
            &budget,
            &cancel,
        );
        tokio::pin!(operation);
        let result = loop {
            tokio::select! {
              result=&mut operation=>break result,
              event=next_input(&mut screen.events)=>match event{
                Ok(Event::Key(key)) if key.code==KeyCode::Esc || (key.code==KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))=>cancel.cancel(),
                Err(_)=>cancel.cancel(),_=>{}
              }
            }
        };
        match result {
            Ok(next) => {
                self.session = Some(next);
                note(screen, "Context compacted.", Tone::Success);
            }
            Err(error) => {
                self.session = Some(current);
                note(screen, &error, Tone::Error);
            }
        }
    }

    async fn pick_model(&mut self, screen: &mut Screen) {
        match model_picker(screen, &self.client, &self.model).await {
            Ok(Some(next)) => {
                self.effort = None;
                self.model = next;
                note(
                    screen,
                    &format!("Model set to {}.", self.model),
                    Tone::Muted,
                );
            }
            Ok(None) => note(screen, &format!("Keeping {}.", self.model), Tone::Muted),
            Err(error) => note(screen, &error, Tone::Error),
        }
    }

    /// Switches to `model_id` after checking it exists and supports tools.
    async fn set_model(&mut self, screen: &mut Screen, model_id: &str) {
        let models = match self.client.models().await {
            Ok(models) => models,
            Err(error) => {
                note(
                    screen,
                    &format!("Could not verify model {model_id}: {error}"),
                    Tone::Error,
                );
                return;
            }
        };
        match models.iter().find(|model| model.model_id == model_id) {
            Some(model) if model.supports_tools => {
                self.effort = None;
                self.model = model.model_id.clone();
                note(screen, &format!("Model set to {}.", self.model), Tone::Muted);
            }
            Some(_) => note(
                screen,
                &format!(
                    "{model_id} does not support tool use, which Ronin needs. Run /model to browse tool-capable models."
                ),
                Tone::Warning,
            ),
            None => note(
                screen,
                &format!("Unknown model {model_id}. Run /model to browse available models."),
                Tone::Warning,
            ),
        }
    }

    async fn switch_session(&mut self, screen: &mut Screen) {
        // Disk reads run on a blocking worker so the UI loop stays live; only
        // metadata is read for the listing, and only the chosen transcript.
        let store = self.store.clone();
        let cwd = self.cwd.to_path_buf();
        let sessions =
            match tokio::task::spawn_blocking(move || store.list_summaries(Some(&cwd))).await {
                Ok(sessions) => sessions,
                Err(error) => {
                    note(
                        screen,
                        &format!("Could not list sessions: {error}"),
                        Tone::Error,
                    );
                    return;
                }
            };
        if sessions.is_empty() {
            note(
                screen,
                "No saved sessions for this workspace yet.",
                Tone::Muted,
            );
            return;
        }
        let current = self.session.as_ref().map(|session| session.id.clone());
        let chosen = match session_picker(screen, &sessions, current.as_deref()).await {
            Ok(Some(id)) => id,
            Ok(None) => return,
            Err(error) => {
                note(screen, &error, Tone::Error);
                return;
            }
        };
        if current.as_deref() == Some(chosen.as_str()) {
            note(screen, "Already in that session.", Tone::Muted);
            return;
        }
        let store = self.store.clone();
        let loaded = match tokio::task::spawn_blocking(move || store.load(&chosen)).await {
            Ok(loaded) => loaded,
            Err(error) => {
                note(
                    screen,
                    &format!("Could not load session: {error}"),
                    Tone::Error,
                );
                return;
            }
        };
        match loaded {
            Ok(next) => {
                let title = match &next.title {
                    Some(title) => title.clone(),
                    None => "Untitled session".into(),
                };
                self.effort = None;
                self.model = next.model.clone();
                note(
                    screen,
                    &format!(
                        "Resumed {} · {} · {} turn(s) · model {}",
                        short_id(&next.id),
                        title,
                        render::user_turns(&next.messages),
                        self.model
                    ),
                    Tone::Success,
                );
                self.session = Some(next);
            }
            Err(error) => note(
                screen,
                &format!("Could not load session: {error}"),
                Tone::Error,
            ),
        }
    }

    fn policy(&self) -> Result<PermissionController, String> {
        PermissionController::new(
            self.cwd,
            &self.home,
            RoninConfig {
                permission_mode: self.permission_mode,
                ..self.config.clone()
            },
            self.bypass(),
            false,
        )
    }

    fn bypass(&self) -> bool {
        self.dangerous && self.permission_mode == PermissionMode::Yolo
    }

    async fn init(&mut self, screen: &mut Screen, force: bool) -> Result<(), String> {
        let content = match init_content(self.cwd, force) {
            Ok(content) => content,
            Err(error) => return Err(error),
        };
        let mut tools = match create_mutation_tools(self.cwd) {
            Ok(tools) => tools,
            Err(error) => return Err(error),
        };
        if tools.is_empty() {
            return Err("No file-writing tool is available for /init.".into());
        }
        let tool = tools.remove(0);
        let args = serde_json::json!({"path": "RONIN.md", "content": content});
        let description = match tool.describe_permission(&args).await {
            Ok(description) => description,
            Err(error) => return Err(error),
        };
        let policy = match self.policy() {
            Ok(policy) => policy,
            Err(error) => return Err(error),
        };
        let allowed = match policy.preauthorize(tool.as_ref(), description.as_ref()) {
            Some(decision) => decision,
            None => {
                let Some(description) = description else {
                    return Err("Permission denied for /init.".into());
                };
                match prompt_permission(screen, description.clone()).await {
                    Ok(PermissionDecision::No) => false,
                    Ok(PermissionDecision::Yes) => true,
                    Ok(PermissionDecision::Always) => {
                        let _ = policy.persist_grant(tool.as_ref(), &description);
                        true
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        if !allowed {
            return Err("Permission denied for /init.".into());
        }
        let result = tool.execute(&args, &CancellationToken::new()).await;
        if result.is_error {
            Err(result.result)
        } else {
            Ok(())
        }
    }

    async fn submit_prompt(&mut self, screen: &mut Screen, prompt: &str) {
        if self.max_credits.is_none() {
            match reload_credit_limit(
                &mut self.config,
                self.cwd,
                &self.home,
                self.api_url_override.as_deref(),
            ) {
                Ok(true) => note(
                    screen,
                    &format_credit_limit(self.config.max_credits),
                    Tone::Muted,
                ),
                Ok(false) => {}
                Err(error) => {
                    note(screen, &error, Tone::Error);
                    return;
                }
            }
        }
        let before = self.session.clone();
        let session = self.session.take();
        match self.run_turn(screen, prompt, session).await {
            Ok((code, next)) => {
                self.session = Some(next);
                if code != 0 && code != 7 {
                    note(screen, "Turn stopped before completion.", Tone::Warning);
                }
            }
            Err(failure) => {
                let recovered = failure.session.is_some();
                self.session = match failure.session {
                    Some(session) => Some(session),
                    None => before,
                };
                note(screen, &failure.message, Tone::Error);
                if recovered {
                    note(
                        screen,
                        "Progress checkpoint preserved; update max_credits if needed, then submit a continuation prompt.",
                        Tone::Warning,
                    );
                }
            }
        }
    }

    async fn run_turn(
        &self,
        screen: &mut Screen,
        prompt: &str,
        session: Option<LocalSession>,
    ) -> Result<(i32, LocalSession), TurnFailure> {
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (permission_tx, mut permission_rx) = mpsc::unbounded_channel::<PermissionRequest>();
        let (question_tx, mut question_rx) = mpsc::unbounded_channel::<QuestionRequest>();
        let policy = match self.policy() {
            Ok(policy) => Arc::new(policy),
            Err(error) => return Err(error.into()),
        };
        let cancel = CancellationToken::new();
        let authorizer = Arc::new(TuiAuthorizer {
            tx: permission_tx,
            policy,
            cancel: cancel.clone(),
        });
        let questioner = Arc::new(TuiQuestioner { tx: question_tx });
        // Run the agent loop on its own task so tool execution can never starve
        // the UI loop: streaming, tool cards, and the spinner stay live.
        let mut task = {
            let client = self.client.clone();
            let config = RoninConfig {
                permission_mode: self.permission_mode,
                ..self.config.clone()
            };
            let store = self.store.clone();
            let prompt = prompt.to_string();
            let model = self.model.clone();
            let cwd = self.cwd.to_path_buf();
            let cancel = cancel.clone();
            let max_credits = self.max_credits;
            let dangerous = self.bypass();
            let web_search = self.web_search;
            let extensions = self.extensions.clone();
            let reasoning_effort = self.effort.clone();
            tokio::spawn(async move {
                run_prompt(
                    client,
                    &config,
                    store,
                    RunRequest {
                        limits: Default::default(),
                        extensions,
                        content: prompt.into(),
                        reasoning_effort,
                        model: &model,
                        max_credits,
                        dangerous,
                        cwd: &cwd,
                        session,
                        cancel: Some(cancel),
                        event_tx: Some(event_tx),
                        authorizer: Some(authorizer),
                        web_search,
                        questioner: Some(questioner),
                        source: "cli",
                    },
                )
                .await
            })
        };
        let mut view = TurnView::new();
        let mut permission: Option<(
            PermissionView,
            tokio::sync::oneshot::Sender<PermissionDecision>,
        )> = None;
        let mut question: Option<QuestionPrompt> = None;
        let mut input_open = true;
        let mut ticker = tokio::time::interval(Duration::from_millis(80));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dirty = true;
        let result = loop {
            if dirty {
                let theme = screen.theme;
                let tick = screen.tick;
                if let Err(error) = screen.draw(|frame| {
                    draw_running(
                        frame,
                        &theme,
                        tick,
                        &mut view,
                        permission.as_mut().map(|(panel, _)| panel),
                        question.as_ref(),
                    );
                }) {
                    cancel.cancel();
                    task.abort();
                    return Err(error.into());
                }
                dirty = false;
            }
            tokio::select! {
                value = &mut task => match value {
                    Ok(result) => break result,
                    Err(error) => {
                        if error.is_panic() {
                            screen.resume_input();
                        }
                        break Err(format!("The agent task stopped unexpectedly: {error}"));
                    }
                },
                _ = ticker.tick(), if permission.is_none() && question.is_none() => {
                    screen.tick += 1;
                    dirty = true;
                }
                Some(event) = event_rx.recv() => {
                    handle_run_event(screen, &mut view, event);
                    // Drain a snapshot so a continuous producer cannot starve input.
                    let mut queued = event_rx.len();
                    while let Ok(next) = event_rx.try_recv() {
                        handle_run_event(screen, &mut view, next);
                        queued = queued.saturating_sub(1);
                        if queued == 0 || task.is_finished() ||
                            !permission_rx.is_empty() || !question_rx.is_empty() {
                            break;
                        }
                    }
                    dirty = true;
                }
                Some(request) = permission_rx.recv(), if permission.is_none() || view.stopping => {
                    if view.stopping {
                        let _ = request.response.send(PermissionDecision::No);
                    } else {
                        close_segment(screen, &mut view);
                        permission = Some((PermissionView::new(request.description), request.response));
                        dirty = true;
                    }
                }
                Some(request) = question_rx.recv(), if question.is_none() || view.stopping => {
                    if view.stopping {
                        let _ = request.response.send(Err("The user cancelled the question.".into()));
                    } else if let Some(prompt) = QuestionPrompt::open(request) {
                        close_segment(screen, &mut view);
                        question = Some(prompt);
                        dirty = true;
                    }
                }
                input = next_input(&mut screen.events), if input_open => {
                    let interrupt = match input {
                        Err(_) => {
                            input_open = false;
                            true
                        }
                        Ok(Event::Resize(..)) => false,
                        Ok(Event::Paste(text)) => {
                            dirty = question.as_mut().is_some_and(|prompt| prompt.paste(&text));
                            continue;
                        }
                        Ok(Event::Key(key)) => match (&mut question, &mut permission) {
                            (Some(prompt), _) => match handle_question_key(prompt, key) {
                                QuestionKey::Ignored => continue,
                                QuestionKey::Pending => false,
                                QuestionKey::Complete => {
                                    if let Some(prompt) = question.take() {
                                        prompt.complete();
                                    }
                                    false
                                }
                                QuestionKey::Cancel => true,
                            },
                            (_, Some((panel, _))) => match handle_permission_key(panel, key) {
                                PermissionKey::Ignored => continue,
                                PermissionKey::Scrolled => false,
                                PermissionKey::Decide(decision) => {
                                    if let Some((_, response)) = permission.take() {
                                        let _ = response.send(decision);
                                    }
                                    false
                                }
                                PermissionKey::Cancel => true,
                            },
                            _ if key.code == KeyCode::Esc || (key.code == KeyCode::Char('c')
                                && key.modifiers.contains(KeyModifiers::CONTROL)) => true,
                            _ => continue,
                        },
                        _ => continue,
                    };
                    if interrupt {
                        stop_turn(&cancel, &mut view, &mut permission, &mut question,
                            &mut permission_rx, &mut question_rx);
                    }
                    dirty = true;
                }
            }
        };
        while let Ok(event) = event_rx.try_recv() {
            handle_run_event(screen, &mut view, event);
        }
        close_segment(screen, &mut view);
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(message) => {
                let session = recover_checkpointed_session(
                    &self.store,
                    view.checkpoint_session_id.as_deref(),
                );
                return Err(TurnFailure { message, session });
            }
        };
        commit_turn_stats(screen, &view, &outcome.session);
        commit_turn_summary(screen, &outcome.affected_paths, &outcome.commands);
        Ok((outcome.code, outcome.session))
    }
}

/// Keep the cursor visible without scrolling beyond the last page.
fn scroll_offset(offset: usize, cursor: usize, len: usize, page: usize) -> usize {
    offset
        .clamp((cursor + 1).saturating_sub(page), cursor)
        .min(len.saturating_sub(page))
}

fn is_press(key: &KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

/// Waits for actionable input, reporting EOF and read errors to the active loop.
async fn next_input(events: &mut EventStream) -> Result<Event, String> {
    loop {
        match events.next().await {
            Some(Ok(event @ (Event::Resize(..) | Event::Paste(_)))) => return Ok(event),
            Some(Ok(Event::Key(key))) if is_press(&key) => return Ok(Event::Key(key)),
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(error.to_string()),
            None => return Err("Terminal input closed".into()),
        }
    }
}

/// Interrupts the turn: denies the open prompt and everything already
/// queued, cancels the question, and signals the agent task to stop.
fn stop_turn(
    cancel: &CancellationToken,
    view: &mut TurnView,
    permission: &mut Option<(
        PermissionView,
        tokio::sync::oneshot::Sender<PermissionDecision>,
    )>,
    question: &mut Option<QuestionPrompt>,
    permission_rx: &mut mpsc::UnboundedReceiver<PermissionRequest>,
    question_rx: &mut mpsc::UnboundedReceiver<QuestionRequest>,
) {
    if let Some((_, response)) = permission.take() {
        let _ = response.send(PermissionDecision::No);
    }
    if let Some(prompt) = question.take() {
        prompt.cancel();
    }
    while let Ok(request) = permission_rx.try_recv() {
        let _ = request.response.send(PermissionDecision::No);
    }
    while let Ok(request) = question_rx.try_recv() {
        let _ = request
            .response
            .send(Err("The user cancelled the question.".into()));
    }
    cancel.cancel();
    view.stopping = true;
}

/// `/init` and `/init --force`, but not commands that merely start with it.
fn is_init_command(value: &str) -> bool {
    value == "/init" || value.starts_with("/init ")
}

fn reload_credit_limit(
    config: &mut RoninConfig,
    cwd: &Path,
    home: &Path,
    api_url_override: Option<&str>,
) -> Result<bool, String> {
    let latest = match load_config_with_overrides(cwd, home, api_url_override) {
        Ok(latest) => latest,
        Err(error) => return Err(format!("Could not reload max_credits: {error}")),
    };
    let changed = latest.max_credits != config.max_credits;
    config.max_credits = latest.max_credits;
    Ok(changed)
}

fn format_credit_limit(limit: Option<f64>) -> String {
    match limit {
        Some(limit) => format!("Reloaded invocation limit: {limit} credits."),
        None => "Reloaded invocation limit: no configured cap.".into(),
    }
}

#[derive(Debug)]
struct TurnFailure {
    message: String,
    session: Option<LocalSession>,
}

impl From<String> for TurnFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            session: None,
        }
    }
}

fn recover_checkpointed_session(
    store: &SessionStore,
    session_id: Option<&str>,
) -> Option<LocalSession> {
    if let Some(id) = session_id {
        if let Ok(session) = store.load(id) {
            return Some(session);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_agent_core::AgentMessage;

    fn tempdir() -> tempfile::TempDir {
        match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        }
    }

    #[test]
    fn clear_keeps_only_project_instructions() {
        let mut messages = vec![
            AgentMessage::system("project instructions"),
            AgentMessage::system("[RONIN_COMPACTED_CONTEXT]\nprevious task"),
            AgentMessage::user("previous prompt"),
        ];
        messages.retain(is_project_instruction);
        assert_eq!(messages, [AgentMessage::system("project instructions")]);
    }

    #[test]
    fn credit_limit_reloads_from_config_between_turns() {
        let home = tempdir();
        let cwd = tempdir();
        assert!(std::fs::create_dir_all(home.path().join(".ronin")).is_ok());
        assert!(std::fs::write(
            home.path().join(".ronin/config.toml"),
            "max_credits = 100\napi_url = 'invalid'\n"
        )
        .is_ok());
        let mut config = RoninConfig {
            max_credits: Some(1.0),
            ..RoninConfig::default()
        };
        assert!(matches!(
            reload_credit_limit(
                &mut config,
                cwd.path(),
                home.path(),
                Some("https://override.example")
            ),
            Ok(true)
        ));
        assert_eq!(config.max_credits, Some(100.0));
        assert!(matches!(
            reload_credit_limit(
                &mut config,
                cwd.path(),
                home.path(),
                Some("https://override.example")
            ),
            Ok(false)
        ));
        assert_eq!(
            format_credit_limit(Some(100.0)),
            "Reloaded invocation limit: 100 credits."
        );
    }

    #[test]
    fn failed_turn_recovers_only_the_checkpointed_session() {
        let home = tempdir();
        let cwd = tempdir();
        let store = SessionStore::new(home.path());
        let mut checkpoint = match store.create(
            cwd.path(),
            "provider/model",
            vec![AgentMessage::system("instructions")],
        ) {
            Ok(session) => session,
            Err(error) => panic!("create: {error}"),
        };
        checkpoint
            .messages
            .push(AgentMessage::user("original task"));
        checkpoint = match store.save(&checkpoint) {
            Ok(session) => session,
            Err(error) => panic!("save: {error}"),
        };

        assert!(store.create(cwd.path(), "other/model", vec![]).is_ok());
        match recover_checkpointed_session(&store, Some(&checkpoint.id)) {
            Some(recovered) => assert_eq!(recovered.messages, checkpoint.messages),
            None => panic!("checkpoint by id"),
        }
        assert!(recover_checkpointed_session(&store, None).is_none());
        assert!(recover_checkpointed_session(&store, Some("missing")).is_none());
    }

    #[test]
    fn stop_turn_denies_open_and_queued_requests() {
        let cancel = CancellationToken::new();
        let mut view = TurnView::new();
        let (permission_tx, mut permission_rx) = mpsc::unbounded_channel();
        let (question_tx, mut question_rx) = mpsc::unbounded_channel::<QuestionRequest>();
        let (open_tx, mut open_rx) = tokio::sync::oneshot::channel();
        let mut permission = Some((
            PermissionView::new(ronin_agent_core::ToolPermissionDescription {
                summary: "Run".into(),
                preview: None,
                persistence_key: "bash".into(),
                warning: None,
            }),
            open_tx,
        ));
        let (queued_tx, mut queued_rx) = tokio::sync::oneshot::channel();
        assert!(permission_tx
            .send(PermissionRequest {
                description: ronin_agent_core::ToolPermissionDescription {
                    summary: "Run again".into(),
                    preview: None,
                    persistence_key: "bash".into(),
                    warning: None,
                },
                response: queued_tx,
            })
            .is_ok());
        let (question_response, mut question_answer) = tokio::sync::oneshot::channel();
        assert!(question_tx
            .send(QuestionRequest {
                questions: Vec::new(),
                response: question_response,
            })
            .is_ok());
        let mut question = None;
        stop_turn(
            &cancel,
            &mut view,
            &mut permission,
            &mut question,
            &mut permission_rx,
            &mut question_rx,
        );
        assert!(cancel.is_cancelled());
        assert!(view.stopping);
        assert!(permission.is_none());
        assert!(matches!(open_rx.try_recv(), Ok(PermissionDecision::No)));
        assert!(matches!(queued_rx.try_recv(), Ok(PermissionDecision::No)));
        assert!(matches!(question_answer.try_recv(), Ok(Err(_))));
    }

    #[test]
    fn init_command_matching_is_exact() {
        assert!(is_init_command("/init"));
        assert!(is_init_command("/init --force"));
        assert!(!is_init_command("/initialize"));
    }
}
