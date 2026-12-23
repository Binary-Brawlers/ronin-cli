//! `ronin` command-line entry point: argument parsing, subcommands, and
//! plain-terminal presentation over the `ronin_runtime` library.

// Project rule: every `Option`/`Result` is handled with explicit `match` /
// `if let`; the `?` operator and `unwrap*`/`expect*` helpers are not used.
// These lints only ever suggest those forbidden forms.
#![allow(
    clippy::question_mark,
    clippy::manual_unwrap_or,
    clippy::manual_unwrap_or_default
)]

use clap::{Parser, Subcommand};
use ronin_runtime::{
    auth::{begin_device_login, CredentialManager},
    client::RoninApiClient,
    config::PermissionMode,
    config::{load_config_with_overrides, RoninConfig, ThemeMode},
    extensions::Extensions,
    harness::{HarnessKind, HarnessRegistry, HarnessStatus},
    headless,
    permissions::{resolve_permission_mode, PermissionController},
    run::RunLimits,
    run::{run_prompt, RunEvent, RunOutcome, RunRequest},
    storage::{
        load_credentials_for, save_credentials_for, user_home_dir, Credentials, LocalSession,
        SessionScanEntry, SessionState, SessionStore, SessionSummary,
    },
    terminal::TerminalPermissionAuthorizer,
    tui,
    update::{self, UpdateCheck, UpdateOutcome},
};
use std::{
    env,
    io::{self, IsTerminal, Read, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthStr;

fn parse_max_credits(input: &str) -> Result<f64, String> {
    match input.parse::<f64>() {
        Ok(value) if value.is_finite() && value > 0.0 => Ok(value),
        _ => Err("--max-credits must be a finite number greater than zero".into()),
    }
}

#[derive(Parser)]
#[command(
    name = "ronin",
    version,
    after_help = "Headless exit codes\n0 complete, 1 error, 2 usage error, 3 max rounds, 4 budget exhausted, 5 context limit, 6 authentication or model unavailable, 7 completed with denied tools, 130 cancelled.",
    about = "Ronin coding agent — hosted models and official local provider harnesses"
)]
struct Cli {
    #[arg(short = 'p', long = "print")]
    prompt: Option<String>,
    #[arg(short, long)]
    model: Option<String>,
    /// Maximum generation rounds.
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..),requires="prompt")]
    max_rounds: Option<u32>,
    /// Limit and pre-approve comma-separated tool names or prefixes ending in *.
    #[arg(long, requires = "prompt")]
    allowed_tools: Option<String>,
    #[arg(long,value_parser=["manual","accept-edits","plan","auto"],conflicts_with="dangerously_skip_permissions")]
    permission_mode: Option<String>,
    #[arg(long, requires = "prompt")]
    effort: Option<String>,
    /// Attach a PNG, JPEG, GIF or WebP file up to 10 MB. Repeat to attach more.
    #[arg(long, requires = "prompt")]
    image: Vec<std::path::PathBuf>,
    /// Invocation budget in credits. Custom endpoints use USD as reported or priced.
    #[arg(long, value_parser = parse_max_credits, allow_negative_numbers = true)]
    max_credits: Option<f64>,
    #[arg(long)]
    api_url: Option<String>,
    #[arg(long)]
    dangerously_skip_permissions: bool,
    #[arg(long)]
    no_web_search: bool,
    #[arg(long,default_value="text",value_parser=["text","json","stream-json"])]
    output_format: String,
    #[arg(long = "continue")]
    continue_session: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    #[command(subcommand)]
    command: Option<Commands>,
}
#[derive(Subcommand)]
enum Commands {
    Doctor,
    Acp {
        #[arg(long)]
        login: bool,
    },
    Mcp {
        #[command(subcommand)]
        command: ronin_runtime::mcp_commands::McpCommands,
    },
    Hooks {
        #[command(subcommand)]
        command: ronin_runtime::hooks::HookCommands,
    },
    Skills {
        #[command(subcommand)]
        command: CatalogCommand,
    },
    Agents {
        #[command(subcommand)]
        command: CatalogCommand,
    },
    /// Manage OpenAI-compatible endpoints
    Endpoints {
        #[command(subcommand)]
        command: EndpointCommands,
    },
    /// Update Ronin to the latest published version
    Update,
    Models {
        #[arg(long)]
        tools_only: bool,
    },
    /// Inspect or authenticate official local agent harnesses
    Providers {
        #[command(subcommand)]
        command: Option<ProviderCommands>,
    },
    Sessions {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        command: Option<SessionCommands>,
    },
    Permissions {
        #[command(subcommand)]
        command: PermissionCommands,
    },
    Login {
        #[arg(long)]
        dev_user: Option<String>,
    },
    Logout,
}

#[derive(Subcommand)]
enum CatalogCommand {
    List,
}

#[derive(Subcommand)]
enum EndpointCommands {
    List,
    /// Read a key from the terminal or piped stdin and save it in the OS credential store
    Login {
        name: String,
    },
    /// Remove a stored key for this endpoint URL
    Logout {
        name: String,
    },
}

#[derive(Subcommand)]
enum ProviderCommands {
    /// Run the official provider's login flow
    Setup { provider: String },
}

#[derive(Subcommand)]
enum SessionCommands {
    Rename {
        id: String,
        title: String,
    },
    Fork {
        id: String,
    },
    Archive {
        id: String,
    },
    Unarchive {
        id: String,
    },
    Delete {
        id: String,
    },
    Restore {
        id: String,
    },
    Trash {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    EmptyTrash {
        #[arg(long)]
        yes: bool,
    },
    Doctor {
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum PermissionCommands {
    List {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    Revoke {
        id: String,
    },
    Reset {
        #[arg(long)]
        workspace: bool,
    },
}

const SETUP_HINT: &str = "run `ronin login`, or `ronin providers setup codex|claude|opencode`";

/// Matches the usual main-thread stack on macOS and Linux.
const CLI_STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() {
    // Windows gives the main thread only 1 MB, which a prompt run can overflow.
    let cli_thread = std::thread::Builder::new()
        .name("ronin".into())
        .stack_size(CLI_STACK_BYTES)
        .spawn(run_cli);
    match cli_thread {
        Ok(handle) => {
            if handle.join().is_err() {
                // The panic was already reported; keep Rust's usual panic exit code.
                std::process::exit(101);
            }
        }
        Err(error) => {
            eprintln!("could not start Ronin: {error}");
            std::process::exit(1);
        }
    }
}

#[tokio::main]
async fn run_cli() {
    let cancel = CancellationToken::new();
    let mut stream = headless::Stream::default();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let args: Vec<_> = env::args_os().collect();
            if error.exit_code() != 0
                && (args
                    .windows(2)
                    .any(|a| a[0] == "--output-format" && a[1] == "stream-json")
                    || args.iter().any(|a| a == "--output-format=stream-json"))
            {
                stream.failure(&error.to_string(), 2, &cancel);
            }
            error.exit()
        }
    };
    let streaming = cli.output_format == "stream-json";
    let printing = cli.prompt.is_some();
    if printing {
        let token = cancel.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            if let Ok(mut term) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                tokio::select! {
                    _ = term.recv() => {
                        token.cancel();
                        return;
                    }
                    _ = tokio::signal::ctrl_c() => {}
                }
            } else if tokio::signal::ctrl_c().await.is_err() {
                return;
            }
            #[cfg(not(unix))]
            if tokio::signal::ctrl_c().await.is_err() {
                return;
            }
            eprintln!("\nInterrupting… press Ctrl+C again to force quit.");
            token.cancel();
            if tokio::signal::ctrl_c().await.is_ok() {
                std::process::exit(130);
            }
        });
    }
    if let Err(e) = run(cli, &mut stream, &cancel).await {
        let code = if cancel.is_cancelled() {
            130
        } else if printing || streaming {
            headless::error_code(&e)
        } else {
            1
        };
        if streaming {
            stream.failure(&e, code, &cancel);
        }
        eprintln!("{e}");
        if e.contains("insufficient_credits") {
            eprintln!("Top up at the Ronin web app.");
        }
        if e.contains("cli_upgrade_required") {
            eprintln!("Upgrade the Ronin CLI before running another agent task.");
        }
        std::process::exit(code)
    }
}

/// ANSI styling for stdout, enabled only on a TTY without `NO_COLOR`.
#[derive(Clone, Copy)]
struct Paint {
    color: bool,
    /// Whether stdout is a terminal; next-step hints are only for humans.
    tty: bool,
}

impl Paint {
    fn stdout() -> Self {
        let tty = io::stdout().is_terminal();
        let no_color = match env::var_os("NO_COLOR") {
            Some(value) => !value.is_empty(),
            None => false,
        };
        Self {
            color: tty && !no_color,
            tty,
        }
    }

    fn wrap(self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(self, text: &str) -> String {
        self.wrap("1", text)
    }

    fn dim(self, text: &str) -> String {
        self.wrap("2", text)
    }

    fn green(self, text: &str) -> String {
        self.wrap("32", text)
    }

    fn yellow(self, text: &str) -> String {
        self.wrap("33", text)
    }

    fn red(self, text: &str) -> String {
        self.wrap("31", text)
    }

    fn cyan(self, text: &str) -> String {
        self.wrap("36", text)
    }

    fn hint(self, text: &str) {
        if self.tty {
            println!("{} {}", self.cyan("→"), self.dim(text));
        }
    }
}

/// Pads `text` with spaces to `width` terminal cells.
fn pad(text: &str, width: usize) -> String {
    let used = UnicodeWidthStr::width(text);
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    Ok,
    Warn,
    Fail,
    Skip,
}

fn check_row(paint: Paint, check: Check, label: &str, value: &str) {
    let mark = match check {
        Check::Ok => paint.green("✓"),
        Check::Warn => paint.yellow("!"),
        Check::Fail => paint.red("✗"),
        Check::Skip => paint.dim("·"),
    };
    println!("  {mark} {} {value}", paint.bold(&pad(label, 15)));
}

fn provider_state(status: &HarnessStatus) -> (Check, &'static str) {
    if status.authenticated {
        (Check::Ok, "ready")
    } else if status.installed {
        (Check::Warn, "login required")
    } else {
        (Check::Skip, "not installed")
    }
}

/// Suppress terminal echo, including on cancellation and input errors.
fn read_endpoint_key() -> Result<String, String> {
    use crossterm::{
        event::{read, Event, KeyCode, KeyEventKind, KeyModifiers},
        terminal,
    };
    let mut key = String::new();
    if !io::stdin().is_terminal() {
        return io::stdin()
            .read_line(&mut key)
            .map(|_| key)
            .map_err(|_| "Cannot read endpoint key".into());
    }
    struct RestoreTerminal;
    impl Drop for RestoreTerminal {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
            eprintln!();
        }
    }
    if terminal::enable_raw_mode().is_err() {
        return Err("Cannot disable terminal echo. Pipe the key on stdin.".into());
    }
    let _restore = RestoreTerminal;
    eprint!("Endpoint API key: ");
    loop {
        match read() {
            Ok(Event::Key(event)) if event.kind != KeyEventKind::Release => match event.code {
                KeyCode::Enter => return Ok(key),
                KeyCode::Esc => return Err("Login cancelled".into()),
                KeyCode::Char('c' | 'd') if event.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err("Login cancelled".into())
                }
                KeyCode::Char(character) => key.push(character),
                KeyCode::Backspace => {
                    key.pop();
                }
                _ => {}
            },
            Ok(_) => {}
            Err(_) => return Err("Cannot read endpoint key".into()),
        }
    }
}

async fn run(
    cli: Cli,
    stream: &mut headless::Stream,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let streaming = cli.output_format == "stream-json";
    let interactive =
        cli.output_format == "text" && io::stdin().is_terminal() && io::stderr().is_terminal();
    let allowed_tools = match cli
        .allowed_tools
        .as_deref()
        .map(headless::allowed_tools)
        .transpose()
    {
        Ok(list) => list,
        Err(e) => return Err(format!("--allowed-tools: {e}")),
    };
    if cli.command.is_none() && cli.prompt.is_none() && cli.output_format != "text" {
        return Err("--output-format requires --print".into());
    }
    let paint = Paint::stdout();
    if matches!(&cli.command, Some(Commands::Update)) {
        return run_update().await;
    }
    if matches!(cli.command, Some(Commands::Acp { login: false })) {
        return ronin_runtime::acp::run().await;
    }
    let home = user_home_dir();
    if cli.command.is_none()
        && cli.prompt.is_none()
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal()
    {
        match offer_startup_update(&home).await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => return Err(error),
        }
    }
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => return Err(error.to_string()),
    };
    if cli.continue_session && cli.resume.is_some() {
        return Err("Use either --continue or --resume, not both.".into());
    }
    let mut config = match load_config_with_overrides(&cwd, &home, cli.api_url.as_deref()) {
        Ok(config) => config,
        Err(error) => return Err(error.to_string()),
    };
    config.permission_mode = match cli.permission_mode.as_deref() {
        Some("manual") => PermissionMode::Default,
        Some("accept-edits") => PermissionMode::AcceptEdits,
        Some("auto") => PermissionMode::Auto,
        Some("plan") => PermissionMode::Plan,
        _ => config.permission_mode,
    };
    for warning in &config.warnings {
        if streaming {
            stream.warning("configuration", warning, cancel)
        } else {
            eprintln!("Warning: {warning}");
        }
    }
    let permission_mode =
        resolve_permission_mode(config.permission_mode, cli.dangerously_skip_permissions);
    match cli.command {
        Some(Commands::Mcp { command }) => {
            return ronin_runtime::mcp_commands::run_mcp_command(command, &cwd, &home).await
        }
        Some(Commands::Hooks { command }) => {
            return ronin_runtime::hooks::run_hook_command(&cwd, &home, command)
        }
        Some(Commands::Acp { .. }) => return login(&home, &config, None, paint).await,
        Some(Commands::Skills { .. }) => {
            let (catalog, warnings) = ronin_runtime::skills::SkillCatalog::load(&cwd, &home);
            for warning in warnings {
                eprintln!("{warning}");
            }
            for (name, description) in catalog.list() {
                println!("{name}  {description}");
            }
            return Ok(());
        }
        Some(Commands::Agents { .. }) => {
            let (catalog, warnings) = ronin_runtime::agents::AgentCatalog::load(&cwd, &home);
            for warning in warnings {
                eprintln!("{warning}");
            }
            for (name, description) in catalog.list() {
                println!("{name}  {description}");
            }
            return Ok(());
        }
        Some(Commands::Endpoints { command }) => {
            match command {
                EndpointCommands::List => {
                    for (name, url) in config.endpoints.list() {
                        println!("{name}  {url}");
                    }
                }
                EndpointCommands::Login { name } => {
                    if !config.endpoints.list().any(|(id, _)| id == name) {
                        return Err("Unknown endpoint".into());
                    }
                    let key = match read_endpoint_key() {
                        Ok(key) => key,
                        Err(error) => return Err(error),
                    };
                    if let Err(error) = config.endpoints.login(&name, key.trim()) {
                        return Err(error);
                    }
                    println!("Stored credential for {name}.");
                }
                EndpointCommands::Logout { name } => {
                    if let Err(error) = config.endpoints.logout(&name) {
                        return Err(error);
                    }
                    println!(
                        "Removed stored credential for {name}. Environment keys are unchanged."
                    );
                }
            }
            return Ok(());
        }
        Some(Commands::Login { dev_user }) => {
            return login(&home, &config, dev_user, paint).await;
        }
        Some(Commands::Logout) => {
            let manager = CredentialManager::new(&config.api_url, &home);
            return match manager.logout().await {
                Ok(()) => {
                    println!("{}", paint.green("Logged out."));
                    Ok(())
                }
                Err(error) if error.code == "remote_logout_failed" => {
                    println!("{}", paint.green("Logged out locally."));
                    eprintln!(
                        "Note: local credentials were cleared, but the Ronin server could not be reached to revoke the session ({}).",
                        error.message
                    );
                    Ok(())
                }
                Err(error) => Err(error.to_string()),
            };
        }
        Some(Commands::Sessions { all, json, command }) => {
            let store = SessionStore::new(&home);
            if let Some(command) = command {
                return handle_session_command(&store, &cwd, command, paint);
            }
            return list_sessions(&store, &cwd, all, json, paint);
        }
        Some(Commands::Permissions { command }) => {
            return permissions(&cwd, &home, &config, command, paint);
        }
        Some(Commands::Update) => return run_update().await,
        Some(Commands::Providers { .. } | Commands::Doctor | Commands::Models { .. }) | None => {}
    }
    let harnesses = Arc::new(HarnessRegistry::new(&home, &cwd, permission_mode));
    if let Some(Commands::Providers { command }) = cli.command {
        return providers(&harnesses, command, paint).await;
    }
    let web_search = config.web_search && !cli.no_web_search;
    // In print mode hosted credentials are resolved lazily by the header provider.
    let ronin_authenticated = cli.prompt.is_some() || {
        let credentials = load_credentials_for(&home, &config.api_url);
        credentials.access_token.is_some()
            || credentials.refresh_token.is_some()
            || credentials.dev_user_id.is_some()
    };
    let manager = Arc::new(CredentialManager::new(&config.api_url, &home));
    let client = RoninApiClient::new(&config.api_url, manager)
        .with_endpoints(config.endpoints.clone())
        .with_harnesses(harnesses.clone())
        .with_hosted_enabled(ronin_authenticated);
    if let Some(Commands::Doctor) = cli.command {
        return doctor(&client, &harnesses, &config, ronin_authenticated, paint).await;
    }
    if let Some(Commands::Models { tools_only }) = cli.command {
        return list_models(&client, &config, tools_only, paint).await;
    }
    let store = Arc::new(SessionStore::new(&home));
    let session = match resolve_session(
        &store,
        &cwd,
        cli.continue_session,
        cli.resume.as_deref(),
        config.theme,
        interactive,
    )
    .await
    {
        Ok(session) => session,
        Err(error) => return Err(error),
    };
    let mut prompt = match cli.prompt {
        Some(prompt) => prompt,
        None => {
            if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                return Err(
                    "Interactive mode requires a TTY. Use ronin -p \"...\" for scripts and pipes."
                        .into(),
                );
            }
            let model = match cli.model {
                Some(model) => Some(model),
                None => match session.as_ref() {
                    Some(session) => Some(session.model.clone()),
                    None => config.default_model.clone(),
                },
            };
            let code = match tui::run_tui(
                client,
                config,
                store,
                &cwd,
                model,
                session,
                cli.max_credits,
                cli.api_url,
                cli.dangerously_skip_permissions,
                web_search,
            )
            .await
            {
                Ok(code) => code,
                Err(error) => return Err(error),
            };
            if code != 0 {
                std::process::exit(code)
            }
            return Ok(());
        }
    };
    let model = match cli.model {
        Some(model) => model,
        None => match session.as_ref() {
            Some(session) => session.model.clone(),
            None => match config.default_model.clone() {
                Some(model) => model,
                None => {
                    return Err(
                        "No model selected. Pass --model <id> or set default_model in ronin.toml; run `ronin models` to list options."
                            .into(),
                    )
                }
            },
        },
    };
    if !io::stdin().is_terminal() {
        // A pipe can stay open indefinitely. A detached reader lets signals
        // interrupt this wait without tying up runtime shutdown.
        let (send, receive) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let mut input = String::new();
            let _ = send.send(io::stdin().read_to_string(&mut input).map(|_| input));
        });
        let piped = tokio::select! {
            _=cancel.cancelled()=>return Err("Cancelled".into()),
            result=receive=>match result{
                Ok(Ok(input))=>input,
                Ok(Err(error))=>return Err(error.to_string()),
                Err(error)=>return Err(error.to_string())
            }
        };
        if !piped.trim().is_empty() {
            prompt.push_str("\n\n<stdin>\n");
            prompt.push_str(piped.trim());
            prompt.push_str("\n</stdin>")
        }
    }
    let content = match headless::content(prompt, &cli.image) {
        Ok(c) => c,
        Err(e) => return Err(e),
    };
    let policy = match PermissionController::new(
        &cwd,
        &home,
        RoninConfig {
            // Only the filtered tools will exist. Auto still enforces deny rules.
            permission_mode: if allowed_tools.is_some() && permission_mode != PermissionMode::Plan {
                PermissionMode::Auto
            } else {
                permission_mode
            },
            ..config.clone()
        },
        cli.dangerously_skip_permissions,
        interactive,
    ) {
        Ok(policy) => Arc::new(policy),
        Err(e) => return Err(e),
    };
    let extensions = Arc::new(Extensions::load(&cwd, &home, &config, vec![], cancel.clone()).await);
    for warning in policy.take_warnings().iter().chain(&extensions.warnings) {
        if streaming {
            stream.warning("extension", warning, cancel)
        } else {
            eprintln!("Warning: {warning}");
        }
    }
    let authorizer = Arc::new(TerminalPermissionAuthorizer::new(policy, interactive));
    let json_output = cli.output_format == "json";
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let render = async {
        if streaming {
            while let Some(event) = rx.recv().await {
                stream.event(event, cancel);
            }
        } else if json_output {
            while let Some(event) = rx.recv().await {
                if let RunEvent::Warning(w) = event {
                    eprintln!("Warning: {}", w.message)
                }
            }
        } else {
            render_print_events(rx, cancel).await
        }
    };
    let result = run_prompt(
        client,
        &config,
        store,
        RunRequest {
            limits: RunLimits {
                max_rounds: cli.max_rounds,
                allowed_tools,
            },
            extensions: Some(extensions.clone()),
            content,
            reasoning_effort: cli.effort,
            model: &model,
            max_credits: cli.max_credits,
            dangerous: cli.dangerously_skip_permissions,
            cwd: &cwd,
            session,
            cancel: Some(cancel.clone()),
            event_tx: Some(tx),
            authorizer: Some(authorizer),
            web_search,
            questioner: None,
            source: "cli",
        },
    );
    let (result, ()) = tokio::join!(result, render);
    extensions.shutdown().await;
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => return Err(error),
    };
    if streaming {
        stream.result(&outcome, cancel)
    } else {
        print_outcome(&outcome, json_output, !json_output)
    }
    if outcome.code != 0 {
        std::process::exit(outcome.code)
    }
    Ok(())
}

/// Streams answer text to stdout and tool activity to stderr in `-p` mode.
async fn render_print_events(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<RunEvent>,
    cancel: &CancellationToken,
) {
    use ronin_agent_core::AgentLoopEvent;
    while let Some(event) = rx.recv().await {
        match event {
            RunEvent::Agent(AgentLoopEvent::Delta(text)) => {
                if write!(io::stdout(), "{text}")
                    .and_then(|_| io::stdout().flush())
                    .is_err()
                {
                    cancel.cancel();
                }
            }
            RunEvent::Agent(AgentLoopEvent::ToolStart(name, _, _)) => eprintln!("\n→ {name}"),
            RunEvent::Agent(AgentLoopEvent::ToolEnd(name, _, error, ..)) => {
                eprintln!("{} {name}", if error { "✗" } else { "✓" })
            }
            RunEvent::Warning(w) if w.code == "hook_warning" || w.code == "compaction_failed" => {
                eprintln!("Warning: {}", w.message)
            }
            RunEvent::CompactionStarted { model } => {
                eprintln!("\n↻ Compacting context with {model}…")
            }
            _ => {}
        }
    }
}

async fn run_update() -> Result<(), String> {
    match update::update().await {
        Ok(UpdateOutcome::Updated { from, to }) => {
            println!("Updated Ronin from v{from} to v{to}.");
            Ok(())
        }
        Ok(UpdateOutcome::Current { version }) => {
            println!("Ronin v{version} is already up to date.");
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn login(
    home: &Path,
    config: &RoninConfig,
    dev_user: Option<String>,
    paint: Paint,
) -> Result<(), String> {
    if let Some(id) = dev_user {
        // Saving per API URL also removes a stale keychain login that would
        // otherwise shadow the development identity.
        let credentials = Credentials {
            dev_user_id: Some(id.clone()),
            ..Default::default()
        };
        if let Err(error) = save_credentials_for(home, &config.api_url, &credentials) {
            return Err(error.to_string());
        }
        println!("Stored dev user {}.", paint.bold(&id));
        return Ok(());
    }
    let login = match begin_device_login(
        &config.api_url,
        home,
        ronin_runtime::client::ClientIdentity::cli(),
    )
    .await
    {
        Ok(login) => login,
        Err(error) => return Err(error.to_string()),
    };
    let info = login.info();
    let url = match info.verification_uri_complete.as_deref() {
        Some(url) => url,
        None => &info.verification_uri,
    };
    println!("Open {}", paint.cyan(url));
    println!("Confirm code: {}", paint.bold(&info.user_code));
    eprintln!("Waiting for authorization…");
    if let Err(error) = login.complete(CancellationToken::new()).await {
        return Err(error.to_string());
    }
    println!("{}", paint.green("Logged in successfully."));
    Ok(())
}

async fn doctor(
    client: &RoninApiClient,
    harnesses: &HarnessRegistry,
    config: &RoninConfig,
    ronin_authenticated: bool,
    paint: Paint,
) -> Result<(), String> {
    let mut failed = false;
    let mut next_steps: Vec<String> = Vec::new();
    println!("{}", paint.bold("Ronin doctor"));
    println!();
    check_row(
        paint,
        Check::Ok,
        "CLI",
        &format!("v{}", env!("CARGO_PKG_VERSION")),
    );
    let provider_statuses = harnesses.statuses().await;
    let external_authenticated = provider_statuses.iter().any(|status| status.authenticated);
    if ronin_authenticated {
        check_row(paint, Check::Ok, "Credentials", "Ronin account");
    } else if !config.endpoints.is_empty() {
        check_row(
            paint,
            Check::Ok,
            "Credentials",
            "using configured endpoints",
        );
    } else if external_authenticated {
        check_row(
            paint,
            Check::Warn,
            "Credentials",
            "no Ronin login (using local harnesses)",
        );
    } else {
        check_row(paint, Check::Fail, "Credentials", "missing");
        next_steps.push(format!("To get started, {SETUP_HINT}."));
        failed = true;
    }
    if ronin_authenticated {
        if client.health().await {
            check_row(
                paint,
                Check::Ok,
                "API",
                &format!("reachable ({})", config.api_url),
            );
        } else {
            check_row(
                paint,
                Check::Fail,
                "API",
                &format!("unreachable ({})", config.api_url),
            );
            next_steps.push("Check your network or the api_url setting.".into());
            failed = true;
        }
        match client.balance().await {
            Ok(balance) => check_row(paint, Check::Ok, "Balance", &balance.display),
            Err(error) => {
                check_row(paint, Check::Fail, "Balance", &error.to_string());
                failed = true;
            }
        }
    } else {
        check_row(paint, Check::Skip, "API", "skipped (not logged in)");
    }
    for (name, url) in config.endpoints.list() {
        check_row(paint, Check::Ok, &format!("Endpoint {name}"), url);
    }
    for status in &provider_statuses {
        let (check, state) = provider_state(status);
        check_row(
            paint,
            check,
            &format!("Provider {}", status.kind.id()),
            &format!("{state} {}", paint.dim(&format!("({})", status.detail))),
        );
        if check == Check::Warn {
            next_steps.push(format!(
                "Authenticate {0} with `ronin providers setup {0}`.",
                status.kind.id()
            ));
        }
    }
    match client.models().await {
        Ok(models) => {
            let tool_capable = models.iter().filter(|model| model.supports_tools).count();
            check_row(
                paint,
                if tool_capable > 0 {
                    Check::Ok
                } else {
                    Check::Warn
                },
                "Models",
                &format!("{} available ({tool_capable} tool-capable)", models.len()),
            );
        }
        Err(error) => {
            check_row(paint, Check::Fail, "Models", &error.to_string());
            failed = true;
        }
    }
    match &config.default_model {
        Some(model) => check_row(paint, Check::Ok, "Default model", model),
        None => {
            check_row(
                paint,
                Check::Warn,
                "Default model",
                "not set (you'll pick one at startup)",
            );
            next_steps.push(
                "Set default_model in ~/.ronin/config.toml or ronin.toml, or pass --model <id>."
                    .into(),
            );
        }
    }
    check_row(paint, Check::Ok, "Search", "native Rust engine");
    if !next_steps.is_empty() {
        println!();
        println!("{}", paint.bold("Next steps"));
        for step in &next_steps {
            println!("  {} {step}", paint.cyan("→"));
        }
    }
    if failed {
        return Err("Doctor found one or more problems.".into());
    }
    Ok(())
}

async fn providers(
    harnesses: &HarnessRegistry,
    command: Option<ProviderCommands>,
    paint: Paint,
) -> Result<(), String> {
    if let Some(ProviderCommands::Setup { provider }) = command {
        let Some(kind) = HarnessKind::parse(&provider) else {
            return Err("Unknown provider. Expected codex, claude, or opencode.".into());
        };
        if let Err(error) = harnesses.setup(kind).await {
            return Err(error);
        }
        println!("{} {} is authenticated.", paint.green("✓"), kind.id());
        return Ok(());
    }
    let statuses = harnesses.statuses().await;
    for status in &statuses {
        let (check, state) = provider_state(status);
        let state_text = pad(state, 15);
        let styled_state = match check {
            Check::Ok => paint.green(&state_text),
            Check::Warn => paint.yellow(&state_text),
            Check::Fail | Check::Skip => paint.dim(&state_text),
        };
        println!(
            "{} {styled_state} {}",
            paint.bold(&pad(status.kind.id(), 9)),
            paint.dim(&status.detail)
        );
    }
    if !statuses.iter().any(|status| status.authenticated) {
        paint.hint("Set one up with `ronin providers setup codex|claude|opencode`.");
    }
    Ok(())
}

async fn list_models(
    client: &RoninApiClient,
    config: &RoninConfig,
    tools_only: bool,
    paint: Paint,
) -> Result<(), String> {
    let models = match client.models().await {
        Ok(models) => models,
        Err(error) => return Err(error.to_string()),
    };
    let shown: Vec<_> = models
        .iter()
        .filter(|model| !tools_only || model.supports_tools)
        .collect();
    if shown.is_empty() {
        println!("No models available.");
        paint.hint(&format!("To add models, {SETUP_HINT}."));
        return Ok(());
    }
    let id_width = shown
        .iter()
        .map(|model| UnicodeWidthStr::width(model.model_id.as_str()))
        .fold(0, usize::max)
        .min(48);
    let name_width = shown
        .iter()
        .map(|model| UnicodeWidthStr::width(model.display_name.as_str()))
        .fold(0, usize::max)
        .min(28);
    for model in &shown {
        let is_default = config.default_model.as_deref() == Some(model.model_id.as_str());
        let id = pad(&model.model_id, id_width);
        let tools = if model.supports_tools {
            paint.green("tools   ")
        } else {
            paint.dim("no-tools")
        };
        let price = match model.credit_price_micro {
            Some(price) => format!(" · {price} µc/token"),
            None => String::new(),
        };
        println!(
            "{} {} {tools} {}{}",
            if is_default { paint.bold(&id) } else { id },
            pad(&model.display_name, name_width),
            paint.dim(&format!("{}k ctx{price}", model.context_window / 1000)),
            if is_default {
                paint.cyan(" (default)")
            } else {
                String::new()
            }
        )
    }
    if config.default_model.is_none() {
        paint.hint("Set default_model in ~/.ronin/config.toml, or pass --model <id>.");
    }
    Ok(())
}

fn list_sessions(
    store: &SessionStore,
    cwd: &Path,
    all: bool,
    json: bool,
    paint: Paint,
) -> Result<(), String> {
    let list = store.list_summaries((!all).then_some(cwd));
    if json {
        return print_sessions_json(&list);
    }
    if list.is_empty() {
        println!(
            "{}",
            if all {
                "No local sessions."
            } else {
                "No local sessions for this workspace."
            }
        );
        paint.hint("Start one with `ronin`, or list every workspace with `ronin sessions --all`.");
        return Ok(());
    }
    for session in &list {
        let state = pad(state_name(&session.state), 11);
        let state = match session.state {
            SessionState::Active => paint.green(&state),
            SessionState::Completed => paint.dim(&state),
            SessionState::Interrupted => paint.yellow(&state),
        };
        println!(
            "{}  {state} {}",
            paint.cyan(&session.id),
            paint.bold(title_or_untitled(&session.title))
        );
        println!(
            "  {}",
            paint.dim(&format!(
                "{} · {} · {} rounds · {} compactions · {:.4} credits",
                session.updated_at,
                session.model,
                session.rounds,
                session.compaction_count,
                session.cost_micro as f64 / 1_000_000.0
            ))
        );
        println!("  {}", paint.dim(&session.cwd));
    }
    paint.hint("Resume with `ronin --resume <id>`, or `ronin --resume` to pick interactively.");
    Ok(())
}

fn permissions(
    cwd: &Path,
    home: &Path,
    config: &RoninConfig,
    command: PermissionCommands,
    paint: Paint,
) -> Result<(), String> {
    let policy = match PermissionController::new(
        cwd,
        home,
        config.clone(),
        false,
        io::stdin().is_terminal() && io::stderr().is_terminal(),
    ) {
        Ok(policy) => policy,
        Err(error) => return Err(error),
    };
    for warning in policy.take_warnings() {
        eprintln!("Warning: {warning}");
    }
    match command {
        PermissionCommands::List { all, json } => {
            let workspace = match fs_canonical_string(cwd) {
                Ok(workspace) => workspace,
                Err(error) => return Err(error),
            };
            let grants = policy
                .grants()
                .into_iter()
                .filter(|grant| all || grant.workspace_path == workspace)
                .collect::<Vec<_>>();
            if json {
                match serde_json::to_string(&grants) {
                    Ok(text) => println!("{text}"),
                    Err(error) => return Err(error.to_string()),
                }
            } else if grants.is_empty() {
                println!(
                    "No stored permission grants{}.",
                    if all { "" } else { " for this workspace" }
                );
                paint.hint("Grants are added when you answer \"always\" to a permission prompt.");
            } else {
                for grant in &grants {
                    println!(
                        "{}  {} {}",
                        paint.cyan(&grant.id),
                        paint.bold(&pad(&grant.kind.to_string(), 7)),
                        grant.value
                    );
                    println!("  {}", paint.dim(&grant.workspace_path));
                }
                paint.hint("Revoke one with `ronin permissions revoke <id>`.");
            }
        }
        PermissionCommands::Revoke { id } => match policy.revoke_grant(&id) {
            Ok(true) => println!("Revoked permission grant {id}."),
            Ok(false) => return Err(format!("Permission grant {id} was not found.")),
            Err(error) => return Err(error),
        },
        PermissionCommands::Reset { workspace } => {
            if !workspace {
                return Err("Pass --workspace to reset grants for the current workspace.".into());
            }
            match policy.reset_workspace() {
                Ok(removed) => {
                    println!("Removed {removed} permission grant(s) for this workspace.")
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

async fn offer_startup_update(home: &Path) -> Result<bool, String> {
    let cached = update::check_cached(home, Duration::from_secs(24 * 60 * 60));
    let check = match tokio::time::timeout(Duration::from_secs(3), cached).await {
        Ok(Ok(check)) => check,
        // Startup checks are best-effort. Offline and rate-limited users should
        // still reach Ronin without an update warning or delay beyond the cap.
        Ok(Err(_)) | Err(_) => return Ok(false),
    };
    let UpdateCheck::Available { current, latest } = check else {
        return Ok(false);
    };

    eprintln!();
    eprintln!("A new Ronin version is available: v{current} → v{latest}");
    eprint!("Install it now? [y/N] ");
    if let Err(error) = io::stderr().flush() {
        return Err(error.to_string());
    }
    let mut answer = String::new();
    if let Err(error) = io::stdin().read_line(&mut answer) {
        return Err(error.to_string());
    }
    if !accepts_update(&answer) {
        eprintln!("Skipped. Run `ronin update` whenever you're ready.");
        return Ok(false);
    }

    eprintln!("Downloading and verifying Ronin v{latest}…");
    match update::update().await {
        Ok(UpdateOutcome::Updated { from, to }) => {
            println!("Updated Ronin from v{from} to v{to}. Restarting…");
            restart_updated_cli()
        }
        Ok(UpdateOutcome::Current { version }) => {
            eprintln!("Ronin v{version} is already up to date. Continuing startup.");
            Ok(false)
        }
        Err(error) => {
            eprintln!("Could not install the update: {error}");
            eprintln!("Continuing with Ronin v{current}.");
            Ok(false)
        }
    }
}

fn accepts_update(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn restart_updated_cli() -> Result<bool, String> {
    let executable = match env::current_exe() {
        Ok(executable) => executable,
        Err(error) => return Err(error.to_string()),
    };
    let arguments = env::args_os().skip(1).collect::<Vec<_>>();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(executable)
            .args(arguments)
            .exec();
        Err(format!("Ronin was updated but could not restart: {error}"))
    }
    #[cfg(windows)]
    {
        match std::process::Command::new(executable)
            .args(arguments)
            .spawn()
        {
            Ok(_) => Ok(true),
            Err(error) => Err(format!("Ronin was updated but could not restart: {error}")),
        }
    }
}

fn print_outcome(outcome: &RunOutcome, json: bool, streamed: bool) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "result": outcome.result.final_text,
                "stopReason": outcome.result.stop_reason,
                "rounds": outcome.result.rounds,
                "costCredits": outcome.invocation_cost_micro as f64 / 1_000_000.0,
                "usage": outcome.result.last_usage,
                "contextPercent": outcome.result.context_percent,
                "sources": outcome.result.sources,
                "changedFiles": outcome.affected_paths,
                "commands": outcome.commands,
            })
        );
        return;
    }
    if !streamed {
        print!("{}", outcome.result.final_text);
        let _ = io::stdout().flush();
    }
    println!();
    if !outcome.result.sources.is_empty() {
        println!("Sources:");
        for source in &outcome.result.sources {
            if source.title.is_empty() {
                println!("- {}", source.url);
            } else {
                println!("- {} — {}", source.title, source.url);
            }
        }
        println!();
    }
    for warning in &outcome.warnings {
        eprintln!("Warning: {}", warning.message);
    }
    if !outcome.affected_paths.is_empty() {
        eprintln!("Native file changes: {}", outcome.affected_paths.join(", "));
    }
    if !outcome.commands.is_empty() {
        eprintln!(
            "Executed {} command{}.",
            outcome.commands.len(),
            if outcome.commands.len() == 1 { "" } else { "s" }
        );
    }
    let context = match outcome.result.context_percent {
        Some(percent) => format!(" · {:.1}% context", percent * 100.0),
        None => String::new(),
    };
    eprintln!(
        "\n{} round(s) · {:.4} credits{context} · {}",
        outcome.result.rounds,
        outcome.invocation_cost_micro as f64 / 1_000_000.0,
        stop_reason_name(&outcome.result.stop_reason)
    );
}

fn stop_reason_name(reason: &ronin_agent_core::AgentStopReason) -> &'static str {
    use ronin_agent_core::AgentStopReason;
    match reason {
        AgentStopReason::Complete => "complete",
        AgentStopReason::MaxRounds => "max_rounds",
        AgentStopReason::BudgetExhausted => "budget_exhausted",
        AgentStopReason::ContextLimit => "context_limit",
        AgentStopReason::Aborted => "aborted",
        AgentStopReason::Stopped => "stopped",
    }
}

async fn resolve_session(
    store: &SessionStore,
    cwd: &Path,
    cont: bool,
    resume: Option<&str>,
    theme: ThemeMode,
    interactive: bool,
) -> Result<Option<LocalSession>, String> {
    let session = if let Some(id) = resume {
        let id = if id.is_empty() {
            if !interactive {
                return Err("--resume requires an ID in non-interactive mode".into());
            }
            match pick_session(store, cwd, theme).await {
                Ok(id) => id,
                Err(error) => return Err(error),
            }
        } else {
            id.to_string()
        };
        match store.load(&id) {
            Ok(session) => Some(session),
            Err(error) => return Err(error.to_string()),
        }
    } else if cont {
        store.latest(cwd)
    } else {
        None
    };
    if cont && session.is_none() {
        return Err("No local session exists for this workspace.".into());
    }
    if let Some(s) = &session {
        if s.cwd != cwd.to_string_lossy() {
            if !interactive || !io::stdout().is_terminal() {
                return Err(format!("Session {} belongs to {}; resume it from that workspace or use an interactive terminal.",s.id,s.cwd));
            }
            eprint!(
                "Session {} belongs to {}. Resume in {}? [y/N] ",
                s.id,
                s.cwd,
                cwd.display()
            );
            let _ = io::stderr().flush();
            let mut line = String::new();
            if let Err(error) = io::stdin().read_line(&mut line) {
                return Err(error.to_string());
            }
            if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                return Err("Session resume cancelled.".into());
            }
        }
    }
    Ok(session)
}

/// Opens the interactive session picker for `--resume` without an ID.
async fn pick_session(
    store: &SessionStore,
    cwd: &Path,
    theme: ThemeMode,
) -> Result<String, String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "--resume without a session ID requires an interactive terminal. Run `ronin sessions` to list IDs."
                .into(),
        );
    }
    match tui::pick_session_interactive(store, cwd, theme).await {
        Ok(Some(id)) => Ok(id),
        Ok(None) => Err("Session selection cancelled.".into()),
        Err(error) => Err(error),
    }
}

fn handle_session_command(
    store: &SessionStore,
    cwd: &Path,
    command: SessionCommands,
    paint: Paint,
) -> Result<(), String> {
    match command {
        SessionCommands::Rename { id, title } => match store.rename(&id, &title) {
            Ok(session) => println!(
                "Renamed session {} to {}.",
                session.id,
                title_or_untitled(&session.title)
            ),
            Err(error) => return Err(error.to_string()),
        },
        SessionCommands::Fork { id } => match store.fork(&id) {
            Ok(session) => println!("Forked session {id} as {}.", paint.cyan(&session.id)),
            Err(error) => return Err(error.to_string()),
        },
        SessionCommands::Archive { id } => match store.set_archived(&id, true) {
            Ok(_) => println!("Archived session {id}."),
            Err(error) => return Err(error.to_string()),
        },
        SessionCommands::Unarchive { id } => match store.set_archived(&id, false) {
            Ok(_) => println!("Unarchived session {id}."),
            Err(error) => return Err(error.to_string()),
        },
        SessionCommands::Delete { id } => match store.trash(&id) {
            Ok(_) => println!("Moved session {id} to trash. It can be restored."),
            Err(error) => return Err(error.to_string()),
        },
        SessionCommands::Restore { id } => match store.restore(&id) {
            Ok(_) => println!("Restored session {id}."),
            Err(error) => return Err(error.to_string()),
        },
        SessionCommands::Trash { all, json } => {
            let sessions = store.list_trash_summaries((!all).then_some(cwd));
            if json {
                return print_sessions_json(&sessions);
            } else if sessions.is_empty() {
                println!(
                    "Session trash is empty{}.",
                    if all { "" } else { " for this workspace" }
                );
            } else {
                for session in sessions {
                    println!(
                        "{}  {}  {}",
                        paint.cyan(&session.id),
                        title_or_untitled(&session.title),
                        paint.dim(&session.updated_at.to_string())
                    );
                    println!("  {}", paint.dim(&session.cwd));
                }
            }
        }
        SessionCommands::EmptyTrash { yes } => {
            if !yes {
                return Err("Emptying session trash is permanent. Pass --yes to continue.".into());
            }
            match store.empty_trash() {
                Ok(removed) => println!("Permanently removed {removed} session(s) from trash."),
                Err(error) => return Err(error.to_string()),
            }
        }
        SessionCommands::Doctor { all } => {
            let entries = store.scan((!all).then_some(cwd));
            let mut healthy = 0;
            let mut failed = 0;
            for entry in entries {
                match entry {
                    SessionScanEntry::Session(_) => healthy += 1,
                    SessionScanEntry::Unsupported { id, version } => {
                        failed += 1;
                        println!(
                            "{} {id} uses schema version {version}.",
                            paint.yellow("Unsupported:")
                        );
                    }
                    SessionScanEntry::Quarantined { id, reason, path } => {
                        failed += 1;
                        println!("{} {id}: {reason}", paint.red("Quarantined:"));
                        println!("  {}", paint.dim(&path));
                    }
                }
            }
            println!("Session store: {healthy} healthy, {failed} problem(s).");
            if failed > 0 {
                return Err("Session doctor found one or more problems.".into());
            }
        }
    }
    Ok(())
}

fn print_sessions_json(sessions: &[SessionSummary]) -> Result<(), String> {
    let summaries = sessions.iter().map(session_json).collect::<Vec<_>>();
    match serde_json::to_string(&summaries) {
        Ok(text) => {
            println!("{text}");
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn session_json(session: &SessionSummary) -> serde_json::Value {
    serde_json::json!({
        "id": session.id,
        "title": session.title,
        "workspace": session.cwd,
        "model": session.model,
        "state": session.state,
        "updatedAt": session.updated_at,
        "rounds": session.rounds,
        "compactionCount": session.compaction_count,
        "costCredits": session.cost_micro as f64 / 1_000_000.0,
    })
}

fn fs_canonical_string(path: &Path) -> Result<String, String> {
    match std::fs::canonicalize(path) {
        Ok(path) => Ok(path.to_string_lossy().into_owned()),
        Err(error) => Err(error.to_string()),
    }
}

fn title_or_untitled(title: &Option<String>) -> &str {
    match title {
        Some(title) => title,
        None => "Untitled session",
    }
}

fn state_name(state: &SessionState) -> &'static str {
    match state {
        SessionState::Active => "active",
        SessionState::Completed => "completed",
        SessionState::Interrupted => "interrupted",
    }
}

#[cfg(test)]
mod tests {
    use super::{accepts_update, pad, Cli, Commands, Paint, PermissionCommands, SessionCommands};
    use clap::{CommandFactory, Parser};

    fn parse(arguments: &[&str]) -> Cli {
        match Cli::try_parse_from(arguments) {
            Ok(cli) => cli,
            Err(error) => panic!("parse {arguments:?}: {error}"),
        }
    }

    #[test]
    fn max_credits_requires_a_positive_finite_number() {
        for value in ["0", "-1", "NaN", "inf", "-inf"] {
            assert!(Cli::try_parse_from(["ronin", "--max-credits", value]).is_err());
        }
        assert_eq!(
            parse(&["ronin", "--max-credits", "0.5"]).max_credits,
            Some(0.5)
        );
    }

    #[test]
    fn startup_update_prompt_requires_explicit_confirmation() {
        assert!(accepts_update("y"));
        assert!(accepts_update(" YES \n"));
        assert!(!accepts_update(""));
        assert!(!accepts_update("n"));
        assert!(!accepts_update("later"));
    }

    #[test]
    fn resume_accepts_an_optional_session_id() {
        assert_eq!(parse(&["ronin", "--resume"]).resume.as_deref(), Some(""));
        assert_eq!(
            parse(&["ronin", "--resume", "session-1"]).resume.as_deref(),
            Some("session-1")
        );
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn workflow_management_subcommands_parse() {
        assert!(matches!(
            parse(&["ronin", "sessions", "fork", "session-1"]).command,
            Some(Commands::Sessions {
                command: Some(SessionCommands::Fork { .. }),
                ..
            })
        ));
        assert!(matches!(
            parse(&["ronin", "permissions", "reset", "--workspace"]).command,
            Some(Commands::Permissions {
                command: PermissionCommands::Reset { workspace: true }
            })
        ));
    }

    #[test]
    fn padding_uses_display_width_and_plain_paint_adds_no_escapes() {
        assert_eq!(pad("ab", 4), "ab  ");
        assert_eq!(pad("日本", 6), "日本  ");
        assert_eq!(pad("toolong", 3), "toolong");
        let plain = Paint {
            color: false,
            tty: false,
        };
        assert_eq!(plain.green("ok"), "ok");
        let colored = Paint {
            color: true,
            tty: true,
        };
        assert_eq!(colored.bold("ok"), "\x1b[1mok\x1b[0m");
    }
}
