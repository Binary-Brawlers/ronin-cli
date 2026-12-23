//! Trusted lifecycle commands. Only preflight events can veto an operation.
use crate::{
    frontmatter::{matches_tool, valid_pattern},
    trust::{TrustKind, TrustStore},
};
use async_trait::async_trait;
use ronin_agent_core::{AgentTool, ToolHooks, ToolResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
};
use tokio_util::sync::CancellationToken;

const LIMIT: usize = 10_000;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hook {
    event: String,
    command: String,
    matcher: Option<String>,
    #[serde(default = "default_timeout")]
    timeout_seconds: u64,
}
fn default_timeout() -> u64 {
    30
}

fn entries(path: &Path, warnings: &mut Vec<String>) -> Vec<(Hook, Value)> {
    let input = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return vec![],
        Err(e) => {
            warnings.push(format!("{}: {e}", path.display()));
            return vec![];
        }
    };
    let config = match toml::from_str::<toml::Table>(&input) {
        Ok(config) => config,
        Err(_) => {
            warnings.push(format!("{}: invalid TOML, hooks skipped", path.display()));
            return vec![];
        }
    };
    let Some(value) = config.get("hooks") else {
        return vec![];
    };
    let Some(items) = value.as_array() else {
        warnings.push(format!("{}: expected [[hooks]]", path.display()));
        return vec![];
    };
    let mut hooks = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let location = format!("{} hook {}", path.display(), index + 1);
        let definition = match serde_json::to_value(item) {
            Ok(value) => value,
            Err(_) => {
                warnings.push(format!("{location}: invalid definition"));
                continue;
            }
        };
        let hook = match serde_json::from_value::<Hook>(definition.clone()) {
            Ok(hook) => hook,
            Err(e) => {
                warnings.push(format!("{location}: {e}"));
                continue;
            }
        };
        let tool_event = matches!(
            hook.event.as_str(),
            "before_tool" | "after_tool" | "after_edit"
        );
        if !tool_event
            && !matches!(
                hook.event.as_str(),
                "session_start" | "prompt_submit" | "stop" | "error"
            )
        {
            warnings.push(format!("{location}: unknown event {}", hook.event));
        } else if hook.command.trim().is_empty()
            || hook.command.contains('\0')
            || !(1..=300).contains(&hook.timeout_seconds)
        {
            warnings.push(format!(
                "{location}: expected a command and timeout_seconds in 1..=300"
            ));
        } else if hook
            .matcher
            .as_deref()
            .is_some_and(|pattern| !tool_event || !valid_pattern(pattern))
        {
            warnings.push(format!("{location}: invalid tool matcher"));
        } else {
            hooks.push((hook, definition));
        }
    }
    hooks
}

/// Validated user commands and approved project commands.
#[derive(Clone)]
pub struct HookRunner {
    cwd: PathBuf,
    hooks: Vec<Hook>,
    hidden_environment: Vec<String>,
    warn: Arc<dyn Fn(String) + Send + Sync>,
}
impl HookRunner {
    /// Check each complete project entry against workspace trust before enabling it.
    pub fn load(
        cwd: &Path,
        home: &Path,
        trust: &TrustStore,
        hidden_environment: Vec<String>,
    ) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let mut hooks: Vec<_> = entries(&home.join(".ronin/config.toml"), &mut warnings)
            .into_iter()
            .map(|(hook, _)| hook)
            .collect();
        let project = cwd.join("ronin.toml");
        let mut skipped = false;
        for (hook, definition) in entries(&project, &mut warnings) {
            if trust.is_trusted(cwd, TrustKind::Hook, &definition) {
                hooks.push(hook);
            } else {
                skipped = true;
            }
        }
        if skipped {
            warnings.push(format!("{}: skipped untrusted hooks. Review with ronin hooks list and approve with ronin hooks trust.",project.display()));
        }
        (
            Self {
                cwd: cwd.into(),
                hooks,
                hidden_environment,
                warn: Arc::new(|_| {}),
            },
            warnings,
        )
    }

    /// Redirect execution warnings to the caller's event sink.
    pub fn with_warning_handler(mut self, warn: impl Fn(String) + Send + Sync + 'static) -> Self {
        self.warn = Arc::new(warn);
        self
    }

    /// Allows callers to omit all lifecycle work when no hooks are enabled.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// Native harnesses cannot enforce preflight checks.
    pub fn has_before_tool(&self) -> bool {
        self.hooks.iter().any(|hook| hook.event == "before_tool")
    }

    /// Attach session identity to all subsequent inputs.
    pub fn bind(self, session_id: impl Into<String>) -> Arc<BoundHooks> {
        Arc::new(BoundHooks {
            runner: self,
            session_id: session_id.into(),
        })
    }
}

/// Per-session lifecycle and tool callbacks.
pub struct BoundHooks {
    runner: HookRunner,
    session_id: String,
}

impl BoundHooks {
    fn listens(&self, event: &str) -> bool {
        self.runner.hooks.iter().any(|hook| hook.event == event)
    }

    async fn dispatch(
        &self,
        event: &str,
        mut input: Value,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, String> {
        input["version"] = json!(1);
        input["event"] = json!(event);
        input["session_id"] = json!(self.session_id);
        input["cwd"] = json!(self.runner.cwd.to_string_lossy());
        let payload = format!("{input}\n");
        let veto = matches!(event, "before_tool" | "prompt_submit");
        let mut context = String::new();
        for hook in &self.runner.hooks {
            if hook.event != event
                || hook.matcher.as_deref().is_some_and(|pattern| {
                    !input["tool_name"]
                        .as_str()
                        .is_some_and(|name| matches_tool(pattern, name))
                })
            {
                continue;
            }
            if cancel.is_cancelled() {
                return Err("Hook cancelled".into());
            }
            match run(&self.runner, hook, payload.as_bytes(), cancel).await {
                Ok((status, out, _)) if status.success() => {
                    if matches!(event, "session_start" | "prompt_submit") && !out.trim().is_empty()
                    {
                        let remaining = LIMIT.saturating_sub(context.chars().count());
                        let separator = (!context.is_empty()).then_some('\n');
                        context.extend(
                            separator
                                .into_iter()
                                .chain(out.trim().chars())
                                .take(remaining),
                        );
                    }
                }
                Ok((status, _, err)) => {
                    let message = format!("{event} hook {status}: {}", err.trim());
                    if veto && status.code() == Some(2) {
                        return Err(message);
                    }
                    (self.runner.warn)(message);
                }
                Err(e) => {
                    let message = format!("{event} hook: {e}");
                    if veto {
                        return Err(message);
                    }
                    (self.runner.warn)(message);
                }
            }
        }
        Ok((!context.is_empty()).then(|| context.trim_end().into()))
    }

    /// Collect startup context, reporting command failures through the warning handler.
    pub async fn session_start(&self) -> Option<String> {
        if !self.listens("session_start") {
            return None;
        }
        self.dispatch("session_start", json!({}), &CancellationToken::new())
            .await
            .ok()
            .flatten()
    }

    /// Collect extra context or return a blocking preflight error.
    pub async fn prompt_submit(&self, prompt: &str) -> Result<Option<String>, String> {
        if !self.listens("prompt_submit") {
            return Ok(None);
        }
        self.dispatch(
            "prompt_submit",
            json!({"prompt":prompt}),
            &CancellationToken::new(),
        )
        .await
    }

    /// Notify observers of a terminal stop reason.
    pub async fn stop(&self, reason: &str) {
        if self.listens("stop") {
            let _ = self
                .dispatch(
                    "stop",
                    json!({"stop_reason":reason}),
                    &CancellationToken::new(),
                )
                .await;
        }
    }

    /// Notify observers of a run failure.
    pub async fn error(&self, message: &str) {
        if self.listens("error") {
            let _ = self
                .dispatch("error", json!({"error":message}), &CancellationToken::new())
                .await;
        }
    }
}

#[async_trait]
impl ToolHooks for BoundHooks {
    async fn before_tool(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        call_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        if !self.listens("before_tool") {
            return Ok(());
        }
        self.dispatch(
            "before_tool",
            json!({"tool_name":tool.name(),"tool_input":args,"call_id":call_id}),
            cancel,
        )
        .await
        .map(|_| ())
    }
    async fn after_tool(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        call_id: &str,
        result: &ToolResult,
        cancel: &CancellationToken,
    ) {
        if !self.listens("after_tool") && !self.listens("after_edit") {
            return;
        }
        let mut paths = result.metadata.affected_paths.clone();
        for change in &result.metadata.file_changes {
            if !paths.contains(&change.path) {
                paths.push(change.path.clone());
            }
        }
        for event in ["after_tool", "after_edit"] {
            if self.listens(event) && (event != "after_edit" || !paths.is_empty()) {
                let _=self.dispatch(event,json!({"tool_name":tool.name(),"tool_input":args,"call_id":call_id,"result":result.result,"is_error":result.is_error,"changed_files":paths}),cancel).await;
            }
        }
    }
}

// Core may drop before_tool mid-await. A timeout branch alone cannot clean up then.
pub(crate) struct ProcessGroup(pub(crate) Option<u32>);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            #[cfg(unix)]
            // SAFETY: process_group(0) made the hook leader of its own group.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
            #[cfg(windows)]
            let _ = std::process::Command::new("taskkill.exe")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .output();
        }
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buffer[..n.min(4 * LIMIT - bytes.len())]),
            Err(e) => return Err(e),
        }
    }
    Ok(String::from_utf8_lossy(&bytes)
        .chars()
        .take(LIMIT)
        .collect())
}

async fn run(
    runner: &HookRunner,
    hook: &Hook,
    input: &[u8],
    cancel: &CancellationToken,
) -> Result<(ExitStatus, String, String), String> {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("powershell.exe");
        command.creation_flags(0x200).args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
        ]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").process_group(0);
        command
    };
    command
        .arg(&hook.command)
        .current_dir(&runner.cwd)
        .env("RONIN_HOOK_EVENT", &hook.event)
        .env_remove("RONIN_ENDPOINT_API_KEY");
    for key in &runner.hidden_environment {
        command.env_remove(key);
    }
    let mut child = match command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return Err(format!("could not start: {e}")),
    };
    let mut group = ProcessGroup(child.id());
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("missing hook pipe".into());
    };
    let communicate = async {
        let write = async move {
            match stdin.write_all(input).await {
                Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e),
                _ => Ok(()),
            }
        };
        // Keep the group leader unreaped until both output pipes reach EOF.
        let (_, out, err) = match tokio::try_join!(write, drain(stdout), drain(stderr)) {
            Ok(values) => values,
            Err(e) => return Err(e.to_string()),
        };
        match child.wait().await {
            Ok(status) => Ok((status, out, err)),
            Err(e) => Err(e.to_string()),
        }
    };
    let result = tokio::select! {
        biased;
        _=cancel.cancelled()=>Err("cancelled".into()),
        _=tokio::time::sleep(Duration::from_secs(hook.timeout_seconds))=>Err("timed out".into()),
        result=communicate=>result,
    };
    if result.is_ok() {
        group.0 = None;
    } else {
        drop(group);
        let _ = child.kill().await;
    }
    result
}

/// Manage workspace hook approvals.
#[cfg_attr(feature = "cli-ui", derive(clap::Subcommand))]
pub enum HookCommands {
    /// Show configured hooks and approval status.
    List,
    /// Review and approve the current project hook definitions.
    Trust {
        /// Approve without prompting.
        #[cfg_attr(feature = "cli-ui", arg(long))]
        yes: bool,
    },
    /// Revoke all workspace approvals, including MCP servers.
    Untrust,
}

/// Run a local command without executing any hooks. Trust store errors are returned.
pub fn run_hook_command(cwd: &Path, home: &Path, command: HookCommands) -> Result<(), String> {
    let store = TrustStore::new(home);
    if matches!(command, HookCommands::Untrust) {
        return store
            .revoke_workspace(cwd)
            .map(|count| println!("Revoked {count} workspace approvals (hooks and MCP servers)."));
    }
    let mut warnings = Vec::new();
    if matches!(command, HookCommands::List) {
        for (_, definition) in entries(&home.join(".ronin/config.toml"), &mut warnings) {
            println!("user {definition}");
        }
    }
    let project = entries(&cwd.join("ronin.toml"), &mut warnings);
    for warning in warnings {
        eprintln!("{warning}");
    }
    for (_, definition) in &project {
        let status = if store.is_trusted(cwd, TrustKind::Hook, definition) {
            "trusted"
        } else {
            "untrusted"
        };
        println!("project ({status}) {definition}");
    }
    if let HookCommands::Trust { yes } = command {
        if project.is_empty() {
            return Err("No valid project hooks to trust.".into());
        }
        if !yes {
            if !io::stdin().is_terminal() {
                return Err("Review with ronin hooks list, then pass --yes to trust.".into());
            }
            eprintln!("Approve these project hooks for {} [y/N]", cwd.display());
            let mut answer = String::new();
            if let Err(e) = io::stdin().read_line(&mut answer) {
                return Err(e.to_string());
            }
            if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                return Err("Hooks were not approved.".into());
            }
        }
        for (_, definition) in project {
            if let Err(e) = store.trust(cwd, TrustKind::Hook, &definition) {
                return Err(e);
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ronin_agent_core::create_update_plan_tool;
    use std::sync::Mutex;

    fn directories() -> (tempfile::TempDir, tempfile::TempDir) {
        let (Ok(home), Ok(cwd)) = (tempfile::tempdir(), tempfile::tempdir()) else {
            panic!("tempdir")
        };
        assert!(fs::create_dir(home.path().join(".ronin")).is_ok());
        (home, cwd)
    }
    fn user_hooks(config: &str) -> (tempfile::TempDir, HookRunner) {
        let (home, cwd) = directories();
        assert!(fs::write(home.path().join(".ronin/config.toml"), config).is_ok());
        let (runner, warnings) = HookRunner::load(
            cwd.path(),
            home.path(),
            &TrustStore::new(home.path()),
            vec!["HOME".into()],
        );
        assert!(warnings.is_empty(), "{}", warnings.join("\n"));
        (cwd, runner)
    }

    #[tokio::test]
    async fn trust_is_per_definition() {
        let (home, cwd) = directories();
        let (home, cwd) = (home.path(), cwd.path());
        let config="[[hooks]]\nevent='stop'\ncommand='touch marker'\n[[hooks]]\nevent='stop'\ncommand='touch another'\n";
        assert!(fs::write(cwd.join("ronin.toml"), config).is_ok());
        let load = || HookRunner::load(cwd, home, &TrustStore::new(home), vec![]);
        let (runner, warnings) = load();
        assert!(runner.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("ronin hooks trust"));
        runner.bind("id").stop("complete").await;
        assert!(!cwd.join("marker").exists());
        assert!(run_hook_command(cwd, home, HookCommands::Trust { yes: true }).is_ok());
        load().0.bind("id").stop("complete").await;
        assert!(cwd.join("marker").exists());
        assert!(fs::write(cwd.join("ronin.toml"), config.replace("marker", "changed")).is_ok());
        load().0.bind("id").stop("complete").await;
        assert!(!cwd.join("changed").exists());
        assert!(run_hook_command(cwd, home, HookCommands::Untrust).is_ok());
        assert!(load().0.is_empty());
    }

    #[test]
    fn invalid_entries_warn_individually() {
        let (home, cwd) = directories();
        let mut config = String::new();
        for fields in [
            "event='bad'",
            "event='stop'\nmatcher='*'",
            "event='after_tool'\nmatcher='a*b'",
            "event='stop'\ntimeout_seconds=301",
            "event='stop'\ntimeout_seconds=0",
            "event='error'\nextra=1",
        ] {
            config.push_str(&format!("[[hooks]]\ncommand='true'\n{fields}\n"));
        }
        assert!(fs::write(cwd.path().join("ronin.toml"), config).is_ok());
        let (runner, warnings) = HookRunner::load(
            cwd.path(),
            home.path(),
            &TrustStore::new(home.path()),
            vec![],
        );
        assert!(runner.is_empty());
        assert_eq!(warnings.len(), 6);
        assert!(warnings.iter().all(|s| s.contains("ronin.toml")));
    }

    #[tokio::test]
    async fn lifecycle_payloads_and_veto() {
        let (cwd, runner) = user_hooks(
            r#"
[[hooks]]
event='session_start'
command='echo "$RONIN_HOOK_EVENT$HOME"; cat > start'
[[hooks]]
event='prompt_submit'
command='cat > prompt; echo context'
[[hooks]]
event='before_tool'
matcher='other'
command='touch wrong'
[[hooks]]
event='before_tool'
matcher='update_*'
command='echo blocked >&2; exit 2'
[[hooks]]
event='after_edit'
matcher='update_plan'
command='cat > edit'
[[hooks]]
event='error'
command='echo warning >&2; exit 2'
"#,
        );
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let sink = warnings.clone();
        let hooks = runner
            .with_warning_handler(move |s| {
                if let Ok(mut w) = sink.lock() {
                    w.push(s);
                }
            })
            .bind("session");
        assert_eq!(
            hooks.session_start().await.as_deref(),
            Some("session_start")
        );
        assert_eq!(
            hooks.prompt_submit("hello").await,
            Ok(Some("context".into()))
        );
        let read = |file: &str| -> Value {
            let Ok(bytes) = fs::read(cwd.path().join(file)) else {
                panic!("missing payload")
            };
            match serde_json::from_slice(&bytes) {
                Ok(value) => value,
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(read("start")["version"], 1);
        assert_eq!(read("start")["session_id"], "session");
        assert_eq!(read("prompt")["prompt"], "hello");
        let tool = create_update_plan_tool();
        let cancel = CancellationToken::new();
        assert!(hooks
            .before_tool(tool.as_ref(), &json!({}), "id", &cancel)
            .await
            .is_err_and(|e| e.contains("blocked")));
        assert!(!cwd.path().join("wrong").exists());
        let mut result = ToolResult::ok("done");
        hooks
            .after_tool(tool.as_ref(), &json!({}), "id", &result, &cancel)
            .await;
        assert!(!cwd.path().join("edit").exists());
        result.metadata.affected_paths.push("file".into());
        hooks
            .after_tool(tool.as_ref(), &json!({}), "id", &result, &cancel)
            .await;
        assert_eq!(read("edit")["changed_files"], json!(["file"]));
        hooks.error("failure").await;
        assert!(warnings
            .lock()
            .is_ok_and(|w| w.len() == 1 && w[0].contains("warning")));
    }

    #[tokio::test]
    async fn prompt_veto_survives_a_closed_input_pipe() {
        let (_cwd, runner) =
            user_hooks("[[hooks]]\nevent='prompt_submit'\ncommand='echo rejected >&2; exit 2'");
        let result = runner.bind("id").prompt_submit(&"x".repeat(200_000)).await;
        assert!(result.is_err_and(|reason| reason.contains("rejected")));
    }

    #[tokio::test]
    async fn drains_pipes_and_blocks_on_spawn_failure() {
        let (cwd,runner)=user_hooks("[[hooks]]\nevent='prompt_submit'\ncommand='yes x | head -c 200000; yes y | head -c 200000 >&2; cat >/dev/null'");
        let hooks = runner.bind("id");
        assert!(hooks
            .prompt_submit(&"x".repeat(200000))
            .await
            .is_ok_and(|s| s.is_some_and(|s| s.len() == LIMIT - 1)));
        drop(cwd);
        assert!(hooks
            .prompt_submit("x")
            .await
            .is_err_and(|s| s.contains("could not start")));
    }

    #[tokio::test]
    async fn timeout_and_drop_kill_descendants() {
        let (cwd,runner)=user_hooks("[[hooks]]\nevent='prompt_submit'\ntimeout_seconds=1\ncommand='(sleep 1.25; touch leaked) & wait'\n[[hooks]]\nevent='session_start'\ncommand='(touch started; sleep 0.3; touch escaped) & wait'");
        let hooks = runner.bind("id");
        {
            let future = hooks.session_start();
            tokio::pin!(future);
            tokio::select! {
                _=&mut future=>panic!("hook finished early"),
                _=tokio::time::sleep(Duration::from_millis(150))=>{}
            }
            assert!(cwd.path().join("started").exists());
        }
        assert!(hooks
            .prompt_submit("x")
            .await
            .is_err_and(|e| e.contains("timed out")));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!cwd.path().join("leaked").exists() && !cwd.path().join("escaped").exists());
    }
}
