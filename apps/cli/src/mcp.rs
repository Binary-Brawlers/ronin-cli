//! Model Context Protocol tools.
use crate::trust::{TrustKind, TrustStore};
use async_trait::async_trait;
use futures::future::join_all;
use rmcp::{
    model::{
        CallToolRequestParams, CallToolResult, ClientConfig, ClientResult, ContentBlock, ErrorCode,
        ResourceContents, ServerNotification, ServerRequest, Tool,
    },
    service::{NotificationContext, Peer, RequestContext, RunningService},
    transport::{
        streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
    },
    RoleClient, ServiceExt,
};
use ronin_agent_core::{
    AgentTool, AgentToolDefinition, AgentToolKind, DynTool, ToolImage, ToolPermissionDescription,
    ToolResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, Once, Weak},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::Notify,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// Only project entries need a local approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum McpSource {
    User,
    Project,
    Client,
}

/// Unexpanded connection settings. Deliberately omit Debug to protect credentials.
#[derive(Clone)]
pub enum McpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

/// A server definition, including its original configuration for trust checks.
#[derive(Clone)]
pub struct McpServerSpec {
    pub name: String,
    pub source: McpSource,
    pub transport: McpTransport,
    pub enabled: bool,
    pub startup_timeout_seconds: u64,
    pub tool_timeout_seconds: u64,
    definition: Value,
}

impl McpServerSpec {
    /// Build a client-authorized ACP server with the standard timeouts.
    pub fn client(name: String, transport: McpTransport) -> Self {
        Self {
            name,
            source: McpSource::Client,
            transport,
            enabled: true,
            startup_timeout_seconds: 20,
            tool_timeout_seconds: 120,
            definition: Value::Null,
        }
    }

    /// Original named entry, without substituting environment variables.
    pub fn definition(&self) -> &Value {
        &self.definition
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Entry {
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
    cwd: Option<PathBuf>,
    url: Option<String>,
    headers: Option<BTreeMap<String, String>>,
    enabled: Option<bool>,
    startup_timeout_seconds: Option<u64>,
    tool_timeout_seconds: Option<u64>,
}

pub(crate) fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(crate) fn valid_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none()
    })
}

fn parse_spec(name: &str, source: McpSource, value: &toml::Value) -> Option<McpServerSpec> {
    let Ok(entry) = value.clone().try_into::<Entry>() else {
        return None;
    };
    let transport = match (entry.command, entry.url) {
        (Some(command), None) if !command.trim().is_empty() && entry.headers.is_none() => {
            McpTransport::Stdio {
                command,
                args: entry.args.map_or_else(Vec::new, |args| args),
                env: entry.env.map_or_else(BTreeMap::new, |env| env),
                cwd: entry.cwd,
            }
        }
        (None, Some(url))
            if valid_url(&url)
                && entry.args.is_none()
                && entry.env.is_none()
                && entry.cwd.is_none() =>
        {
            McpTransport::Http {
                url,
                headers: entry.headers.map_or_else(BTreeMap::new, |headers| headers),
            }
        }
        _ => return None,
    };
    Some(McpServerSpec {
        name: name.into(),
        source,
        transport,
        enabled: entry.enabled != Some(false),
        startup_timeout_seconds: entry.startup_timeout_seconds.map_or(20, |n| n),
        tool_timeout_seconds: entry.tool_timeout_seconds.map_or(120, |n| n),
        definition: json!({"name":name,"entry":value}),
    })
}

/// Load both scopes without resolving secrets or contacting servers.
pub fn load_server_specs(cwd: &Path, home: &Path) -> (Vec<McpServerSpec>, Vec<String>) {
    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    let mut names = BTreeSet::new();
    for (path, source) in [
        (home.join(".ronin/config.toml"), McpSource::User),
        (cwd.join("ronin.toml"), McpSource::Project),
    ] {
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                warnings.push(format!("Cannot read {}: {error}", path.display()));
                continue;
            }
        };
        let Ok(document) = toml::from_str::<toml::Table>(&raw) else {
            warnings.push(format!("Invalid TOML in {}", path.display()));
            continue;
        };
        let Some(servers) = document.get("mcp_servers") else {
            continue;
        };
        let Some(servers) = servers.as_table() else {
            warnings.push("mcp_servers must be a table".into());
            continue;
        };
        for (name, value) in servers {
            if !valid_name(name) {
                warnings.push("Invalid MCP server name (use 1–32 letters, digits, _ or -)".into());
                continue;
            }
            if !names.insert(name.clone()) {
                warnings.push(format!("User MCP server {name} overrides project server"));
                continue;
            }
            if let Some(spec) = parse_spec(name, source, value) {
                specs.push(spec)
            } else {
                warnings.push(format!("Invalid MCP server {name} in {}", path.display()))
            }
        }
    }
    (specs, warnings)
}

fn expand(mut input: &str, secrets: &mut Vec<String>) -> Result<String, String> {
    let mut output = String::new();
    while let Some((prefix, rest)) = input.split_once("${") {
        output.push_str(prefix);
        let Some((key, suffix)) = rest.split_once('}') else {
            return Err("Unclosed environment reference".into());
        };
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err("Invalid environment reference".into());
        }
        let Ok(value) = std::env::var(key) else {
            return Err(format!("Missing environment variable {key}"));
        };
        output.push_str(&value);
        secrets.push(value);
        input = suffix;
    }
    output.push_str(input);
    Ok(output)
}

struct Handler {
    root: String,
    changed: Arc<Notify>,
}

impl rmcp::Service<RoleClient> for Handler {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.capabilities.roots = Some(Default::default());
        info
    }

    async fn handle_request(
        &self,
        request: ServerRequest,
        _: RequestContext<RoleClient>,
    ) -> Result<ClientResult, rmcp::ErrorData> {
        match request.method() {
            "ping" => Ok(ClientResult::empty(())),
            // Keep legacy roots/list on the wire without depending on deprecated root types.
            "roots/list" => serde_json::from_value(json!({"roots":[{"uri":self.root}]}))
                .map_err(|_| rmcp::ErrorData::internal_error("Invalid workspace root", None)),
            _ => Err(rmcp::ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "Unsupported MCP client request",
                None,
            )),
        }
    }

    async fn handle_notification(
        &self,
        notification: ServerNotification,
        _: NotificationContext<RoleClient>,
    ) -> Result<(), rmcp::ErrorData> {
        if matches!(
            notification,
            ServerNotification::ToolListChangedNotification(_)
        ) {
            self.changed.notify_one();
        }
        Ok(())
    }
}

type Service = RunningService<RoleClient, Handler>;

struct Process {
    child: Child,
    #[cfg(unix)]
    group: libc::pid_t,
    #[cfg(windows)]
    _job: windows::Job,
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: the child was made leader of its own process group at spawn.
        unsafe {
            libc::killpg(self.group, libc::SIGKILL);
        }
        let _ = self.child.start_kill();
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        ffi::c_void,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
    }
    pub(super) struct Job(OwnedHandle);
    impl Job {
        pub(super) fn assign(child: &tokio::process::Child) -> Result<Self, String> {
            let Some(process) = child.raw_handle() else {
                return Err("Missing MCP process handle".into());
            };
            // SAFETY: use an unnamed job with default security and retain its unique handle.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                let job = Self(OwnedHandle::from_raw_handle(handle));
                if AssignProcessToJobObject(handle, process) == 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                Ok(job)
            }
        }
    }
    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the job remains open until the owned handle drops.
            unsafe {
                TerminateJobObject(self.0.as_raw_handle(), 1);
            }
        }
    }
}

#[derive(Default)]
struct Diagnostics {
    tail: Mutex<Vec<u8>>,
    secrets: Vec<String>,
}

impl Diagnostics {
    fn redact(&self, mut text: String) -> String {
        for secret in self.secrets.iter().filter(|s| !s.is_empty()) {
            text = text.replace(secret, "[redacted]");
        }
        text
    }

    fn error(&self, message: &str) -> String {
        let Ok(bytes) = self.tail.lock() else {
            return message.into();
        };
        let tail = self.redact(String::from_utf8_lossy(&bytes).into_owned());
        if tail.is_empty() {
            message.into()
        } else {
            format!("{message}: {}", tail.escape_default())
        }
    }
}

struct Connection {
    service: Service,
    process: Option<Process>,
    diagnostics: Arc<Diagnostics>,
}

async fn connect(
    spec: &McpServerSpec,
    workspace: &Path,
    changed: Arc<Notify>,
) -> Result<Connection, String> {
    let Ok(root) = reqwest::Url::from_directory_path(workspace) else {
        return Err("Invalid workspace path".into());
    };
    let handler = Handler {
        root: root.into(),
        changed,
    };
    let mut diagnostics = Diagnostics::default();
    let mut process = None;
    let diagnostics_ref;
    let service = match &spec.transport {
        McpTransport::Http { url, headers } => {
            if !valid_url(url) {
                return Err("Expected an HTTP(S) URL without credentials".into());
            }
            if !headers.is_empty()
                && reqwest::Url::parse(url).is_ok_and(|url| crate::endpoints::sends_in_clear(&url))
            {
                return Err(
                    "Refusing to send MCP headers over non-loopback HTTP. Use HTTPS.".into(),
                );
            }
            static TLS: Once = Once::new();
            TLS.call_once(|| {
                let _ = rustls::crypto::ring::default_provider().install_default();
            });
            // rmcp's default client restricts redirects to the same origin.
            let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone())
                .reinit_on_expired_session(false)
                .max_sse_event_size(16 * 1024 * 1024);
            for (name, value) in headers {
                let value = match expand(value, &mut diagnostics.secrets) {
                    Ok(value) => value,
                    Err(error) => return Err(error),
                };
                let (Ok(key), Ok(header)) = (name.parse(), value.parse()) else {
                    return Err("Invalid HTTP header".into());
                };
                config.custom_headers.insert(key, header);
                diagnostics.secrets.push(value);
            }
            diagnostics
                .secrets
                .sort_by_key(|s| std::cmp::Reverse(s.len()));
            diagnostics.secrets.dedup();
            diagnostics_ref = Arc::new(diagnostics);
            handler
                .serve(StreamableHttpClientTransport::from_config(config))
                .await
        }
        McpTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let mut cmd = Command::new(command);
            cmd.current_dir(
                cwd.as_ref()
                    .map_or_else(|| workspace.to_owned(), |dir| workspace.join(dir)),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
            for arg in args {
                match expand(arg, &mut diagnostics.secrets) {
                    Ok(value) => {
                        cmd.arg(value);
                    }
                    Err(error) => return Err(error),
                }
            }
            for (name, value) in env {
                if name.is_empty() || name.contains(['=', '\0']) {
                    return Err("Invalid environment key".into());
                }
                let value = match expand(value, &mut diagnostics.secrets) {
                    Ok(value) => value,
                    Err(error) => return Err(error),
                };
                cmd.env(name, &value);
                diagnostics.secrets.push(value);
            }
            #[cfg(unix)]
            cmd.process_group(0);
            let child = match cmd.spawn() {
                Ok(child) => child,
                Err(error) => return Err(format!("Cannot start MCP process: {error}")),
            };
            #[cfg(unix)]
            let Some(id) = child.id() else {
                return Err("Missing MCP process ID".into());
            };
            #[cfg(windows)]
            let job = match windows::Job::assign(&child) {
                Ok(job) => job,
                Err(error) => return Err(error),
            };
            let mut guard = Process {
                child,
                #[cfg(unix)]
                group: id as libc::pid_t,
                #[cfg(windows)]
                _job: job,
            };
            let (Some(stdout), Some(stdin), Some(mut stderr)) = (
                guard.child.stdout.take(),
                guard.child.stdin.take(),
                guard.child.stderr.take(),
            ) else {
                return Err("Missing MCP process pipes".into());
            };
            process = Some(guard);
            diagnostics
                .secrets
                .sort_by_key(|s| std::cmp::Reverse(s.len()));
            diagnostics.secrets.dedup();
            diagnostics_ref = Arc::new(diagnostics);
            let log = diagnostics_ref.clone();
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                while let Ok(count) = stderr.read(&mut buf).await {
                    if count == 0 {
                        break;
                    }
                    let Ok(mut tail) = log.tail.lock() else { break };
                    tail.extend_from_slice(&buf[..count]);
                    let excess = tail.len().saturating_sub(8192);
                    tail.drain(..excess);
                }
            });
            handler.serve((stdout, stdin)).await
        }
    };
    match service {
        Ok(service) => Ok(Connection {
            service,
            process,
            diagnostics: diagnostics_ref,
        }),
        Err(_) => Err(diagnostics_ref.error("MCP initialization failed")),
    }
}

/// Discovery outcome for a configured server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum McpServerState {
    Ready,
    Disabled,
    Untrusted,
    Failed(String),
    Stopped,
}

/// Secret-free server summary.
#[derive(Clone, Debug, Serialize)]
pub struct McpServerStatus {
    pub name: String,
    pub source: McpSource,
    pub state: McpServerState,
    pub tool_count: usize,
}

struct Server {
    spec: McpServerSpec,
    workspace: PathBuf,
    connection: Mutex<Option<Connection>>,
    tools: Mutex<Vec<Tool>>,
    reconnect: tokio::sync::Mutex<()>,
    changed: Arc<Notify>,
    cancel: CancellationToken,
}

impl Server {
    fn stop(&self) -> Option<Connection> {
        self.connection
            .lock()
            .ok()
            .and_then(|mut connection| connection.take())
    }

    fn current(&self) -> Option<(Peer<RoleClient>, Arc<Diagnostics>)> {
        let Ok(connection) = self.connection.lock() else {
            return None;
        };
        connection
            .as_ref()
            .filter(|c| !c.service.is_transport_closed() && !c.service.is_closed())
            .map(|c| (c.service.peer().clone(), c.diagnostics.clone()))
    }

    async fn open(&self) -> Result<(), String> {
        let connection = match connect(&self.spec, &self.workspace, self.changed.clone()).await {
            Ok(connection) => connection,
            Err(error) => return Err(error),
        };
        let tools = match connection.service.list_all_tools().await {
            Ok(tools) => tools,
            Err(_) => return Err(connection.diagnostics.error("MCP tools/list failed")),
        };
        let Ok(mut slot) = self.connection.lock() else {
            return Err("MCP connection unavailable".into());
        };
        if self.cancel.is_cancelled() {
            return Err("MCP stopped".into());
        }
        *slot = Some(connection);
        self.replace_tools(tools);
        Ok(())
    }

    fn replace_tools(&self, mut tools: Vec<Tool>) {
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools.dedup_by(|a, b| a.name == b.name);
        if let Ok(mut catalog) = self.tools.lock() {
            *catalog = tools
        }
    }

    async fn start(&self) -> Result<(), String> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err("MCP cancelled".into()),
            result = timeout(Duration::from_secs(self.spec.startup_timeout_seconds), self.open()) => match result {
                Ok(result) => result,
                Err(_) => Err("MCP startup timed out".into()),
            }
        }
    }

    fn watch(self: &Arc<Self>) {
        let server = self.clone();
        tokio::spawn(async move {
            let refresh = async {
                loop {
                    server.changed.notified().await;
                    if let Some((peer, _)) = server.current() {
                        if let Ok(Ok(tools)) = timeout(
                            Duration::from_secs(server.spec.startup_timeout_seconds),
                            peer.list_all_tools(),
                        )
                        .await
                        {
                            server.replace_tools(tools);
                        }
                    }
                }
            };
            tokio::select! { _ = server.cancel.cancelled() => {}, _ = refresh => {} }
            server.stop();
        });
    }

    async fn call(&self, name: &str, args: &serde_json::Map<String, Value>) -> ToolResult {
        let (peer, diagnostics) = if let Some(current) = self.current() {
            current
        } else {
            // Only reconnect before submitting a request. A lost reply is ambiguous.
            let _guard = self.reconnect.lock().await;
            if self.current().is_none() {
                self.stop();
                if let Err(error) = self.start().await {
                    return ToolResult::error(format!("MCP reconnect failed: {error}"));
                }
            }
            let Some(current) = self.current() else {
                return ToolResult::error("MCP server disconnected");
            };
            current
        };
        let params = CallToolRequestParams::new(name.to_owned()).with_arguments(args.clone());
        // Peer::call_tool cancels the pending request on drop, including on timeout.
        match peer.call_tool(params).await {
            Ok(response) => convert_result(response, &diagnostics),
            Err(rmcp::service::ServiceError::McpError(error)) => {
                let message = diagnostics.redact(error.message.to_string());
                ToolResult::error(message.chars().take(4096).collect::<String>())
            }
            Err(_) => ToolResult::error(diagnostics.error(&format!(
                "MCP call to {} failed or disconnected",
                self.spec.name
            ))),
        }
    }
}

/// Owns the live connections. Tool snapshots do not keep child processes alive.
pub struct McpManager {
    servers: Vec<Arc<Server>>,
    inactive: Vec<McpServerStatus>,
    warnings: Vec<String>,
    cancel: CancellationToken,
}

impl McpManager {
    /// Start enabled, approved servers concurrently; isolate discovery failures.
    pub async fn start(
        specs: Vec<McpServerSpec>,
        trust: &TrustStore,
        workspace: &Path,
        cancel: CancellationToken,
    ) -> Self {
        let mut manager = Self {
            servers: Vec::new(),
            inactive: Vec::new(),
            warnings: Vec::new(),
            cancel: cancel.child_token(),
        };
        let mut pending = Vec::new();
        let mut names = BTreeSet::new();
        for spec in specs {
            if !valid_name(&spec.name) || !names.insert(spec.name.clone()) {
                manager
                    .warnings
                    .push("Skipped invalid or duplicate MCP server name".into());
                continue;
            }
            let state = if !spec.enabled {
                Some(McpServerState::Disabled)
            } else if spec.source == McpSource::Project
                && !trust.is_trusted(workspace, TrustKind::McpServer, spec.definition())
            {
                Some(McpServerState::Untrusted)
            } else {
                None
            };
            if let Some(state) = state {
                if state == McpServerState::Untrusted {
                    manager.warnings.push(format!(
                        "MCP server {} needs approval with ronin mcp trust",
                        spec.name
                    ))
                }
                manager.inactive.push(McpServerStatus {
                    name: spec.name,
                    source: spec.source,
                    state,
                    tool_count: 0,
                });
                continue;
            }
            let server = Arc::new(Server {
                spec,
                workspace: workspace.to_owned(),
                connection: Mutex::new(None),
                tools: Mutex::new(Vec::new()),
                reconnect: tokio::sync::Mutex::new(()),
                changed: Arc::new(Notify::new()),
                cancel: manager.cancel.clone(),
            });
            pending.push(async move {
                let result = server.start().await;
                if result.is_ok() {
                    server.watch()
                }
                (server, result)
            });
        }
        for (server, result) in join_all(pending).await {
            match result {
                Ok(()) => manager.servers.push(server),
                Err(error) => {
                    manager
                        .warnings
                        .push(format!("MCP server {}: {error}", server.spec.name));
                    manager.inactive.push(McpServerStatus {
                        name: server.spec.name.clone(),
                        source: server.spec.source,
                        state: McpServerState::Failed(error),
                        tool_count: 0,
                    });
                }
            }
        }
        manager
            .servers
            .sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        manager
    }

    /// Snapshot the latest catalog for one run. Existing snapshots stay unchanged.
    pub fn tools(&self) -> Vec<DynTool> {
        let mut tools: Vec<DynTool> = Vec::new();
        if self.cancel.is_cancelled() {
            return tools;
        }
        let mut used = BTreeSet::new();
        for server in &self.servers {
            let Ok(catalog) = server.tools.lock() else {
                continue;
            };
            for tool in catalog.iter() {
                let name = tool_name(&server.spec.name, &tool.name, &mut used);
                let description = tool
                    .description
                    .as_deref()
                    .map_or_else(String::new, |s| s.chars().take(4000).collect());
                tools.push(Arc::new(ExternalTool {
                    server: Arc::downgrade(server),
                    server_name: server.spec.name.clone(),
                    original: tool.name.to_string(),
                    definition: AgentToolDefinition {
                        name,
                        description,
                        parameters: Value::Object((*tool.input_schema).clone()),
                    },
                }));
            }
        }
        tools
    }

    /// Return current discovery and connection states, sorted by server name.
    pub fn status(&self) -> Vec<McpServerStatus> {
        let mut status = self.inactive.clone();
        for server in &self.servers {
            let state = if self.cancel.is_cancelled() {
                McpServerState::Stopped
            } else if server.current().is_none() {
                McpServerState::Failed("MCP server disconnected".into())
            } else {
                McpServerState::Ready
            };
            status.push(McpServerStatus {
                name: server.spec.name.clone(),
                source: server.spec.source,
                state,
                tool_count: server.tools.lock().map_or(0, |tools| tools.len()),
            });
        }
        status.sort_by(|a, b| a.name.cmp(&b.name));
        status
    }

    /// Startup diagnostics for skipped or failed servers.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Stop processes and give HTTP sessions a bounded opportunity to close.
    pub async fn shutdown(&self) {
        // Take the connections before cancellation wakes the watchers.
        let connections = self
            .servers
            .iter()
            .filter_map(|server| server.stop())
            .collect::<Vec<_>>();
        self.cancel.cancel();
        join_all(connections.into_iter().map(|connection| async move {
            if let Some(mut process) = connection.process {
                let _ = timeout(Duration::from_secs(1), async {
                    // The service owns stdin. Process drop kills any remaining descendants.
                    let _ = connection.service.cancel().await;
                    let _ = process.child.wait().await;
                })
                .await;
            } else {
                let _ = timeout(Duration::from_secs(2), connection.service.cancel()).await;
            }
        }))
        .await;
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.cancel.cancel();
        for server in &self.servers {
            server.stop();
        }
    }
}

fn tool_name(server: &str, tool: &str, used: &mut BTreeSet<String>) -> String {
    let raw = format!("mcp__{server}__{tool}");
    let mut name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name == raw
        && name.len() <= 64
        && !server.contains("__")
        && !server.ends_with('_')
        && used.insert(name.clone())
    {
        return name;
    }
    name.truncate(51);
    for salt in 0u64.. {
        let hash = format!("{:x}", Sha256::digest(format!("{server}\0{tool}\0{salt}")));
        let candidate = format!("{name}_{}", &hash[..12]);
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

struct ExternalTool {
    server: Weak<Server>,
    server_name: String,
    original: String,
    definition: AgentToolDefinition,
}

#[async_trait]
impl AgentTool for ExternalTool {
    fn definition(&self) -> AgentToolDefinition {
        self.definition.clone()
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::External
    }
    async fn describe_permission(
        &self,
        args: &Value,
    ) -> Result<Option<ToolPermissionDescription>, String> {
        Ok(Some(ToolPermissionDescription {
            summary: format!(
                "Call MCP server {} tool {}",
                self.server_name,
                self.original.escape_default()
            ),
            preview: Some(format!("{args:#}").chars().take(4000).collect()),
            persistence_key: self.definition.name.clone(),
            warning: None,
        }))
    }
    async fn execute(&self, args: &Value, cancel: &CancellationToken) -> ToolResult {
        let Some(server) = self.server.upgrade() else {
            return ToolResult::error("MCP server stopped");
        };
        let Some(args) = args.as_object() else {
            return ToolResult::error("MCP arguments must be an object");
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => ToolResult::error("MCP call cancelled"),
            _ = server.cancel.cancelled() => ToolResult::error("MCP server stopped"),
            result = timeout(Duration::from_secs(server.spec.tool_timeout_seconds), server.call(&self.original, args)) => match result {
                Ok(result) => result,
                Err(_) => ToolResult::error("MCP call timed out"),
            }
        }
    }
}

fn convert_result(response: CallToolResult, diagnostics: &Diagnostics) -> ToolResult {
    let mut result = ToolResult::ok("");
    result.is_error = response.is_error == Some(true);
    let mut remaining = 10 * 1024 * 1024;
    let mut lines = Vec::new();
    let mut has_text = false;
    for block in response.content {
        match block {
            ContentBlock::Text(text) => {
                has_text |= !text.text.is_empty();
                lines.push(text.text)
            }
            ContentBlock::Resource(resource) => match resource.resource {
                ResourceContents::TextResourceContents { text, .. } => {
                    has_text |= !text.is_empty();
                    lines.push(text)
                }
                ResourceContents::BlobResourceContents { uri, .. } => {
                    lines.push(format!("[Binary resource: {uri}]"))
                }
                _ => lines.push("[Unsupported resource]".into()),
            },
            ContentBlock::Audio(audio) => lines.push(format!("[Audio: {}]", audio.mime_type)),
            ContentBlock::ResourceLink(link) => {
                lines.push(format!("Resource: {} ({})", link.name, link.uri))
            }
            ContentBlock::Image(image) => {
                if !matches!(
                    image.mime_type.as_str(),
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                ) {
                    lines.push(format!("[Unsupported image: {}]", image.mime_type));
                } else if image.data.len() > remaining {
                    result.metadata.truncated = true;
                    lines.push("[Image omitted: 10 MB limit]".into());
                } else {
                    remaining -= image.data.len();
                    result.images.push(ToolImage {
                        mime_type: image.mime_type,
                        data: image.data,
                    });
                }
            }
            _ => lines.push("[Unsupported content]".into()),
        }
    }
    if !has_text {
        if let Some(value) = response.structured_content {
            lines.push(value.to_string())
        }
    }
    let mut text = lines.join("\n");
    if result.is_error {
        text = diagnostics.redact(text);
    }
    const NOTE: &str = "\n[truncated]";
    if text.chars().nth(30_000).is_some() {
        text = text.chars().take(30_000 - NOTE.len()).collect();
        text.push_str(NOTE);
        result.metadata.truncated = true;
    }
    result.result = text;
    result
}

#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;
