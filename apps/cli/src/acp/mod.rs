//! Stable ACP v1 over standard input and output.
use crate::{
    auth::CredentialManager,
    client::RoninApiClient,
    config::{load_config, PermissionMode, RoninConfig},
    extensions::Extensions,
    harness::HarnessRegistry,
    hooks::BoundHooks,
    mcp::{McpServerSpec, McpTransport},
    permissions::PermissionController,
    storage::{user_home_dir, LocalSession, SessionLease, SessionStore},
};
use agent_client_protocol::{
    v1::{schema as wire, ConnectionTo, Responder},
    Agent, Client, Error, Stdio,
};
use ronin_agent_core::*;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{task::JoinSet, time::timeout};
use tokio_util::sync::CancellationToken;

mod session;
mod turn;
mod updates;
use session::Settings;

type Peer = ConnectionTo<Client>;
type Reply = Result<Value, Error>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}
fn invalid(s: impl ToString) -> Error {
    Error::new(-32602, s.to_string())
}
fn failure(s: impl ToString) -> Error {
    Error::new(-32603, s.to_string())
}
fn missing(id: &str) -> Error {
    wire::Error::resource_not_found(Some(id.to_owned())).into()
}

struct Catalog {
    client: RoninApiClient,
    manager: Arc<CredentialManager>,
    hosted: bool,
}

#[derive(Default)]
struct Server {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    catalogs: Mutex<HashMap<String, Catalog>>,
    forms: Mutex<bool>,
    jobs: Mutex<JoinSet<()>>,
    stopping: CancellationToken,
}

struct ActiveTurn {
    cancel: CancellationToken,
    native: bool,
}

struct Session {
    id: String,
    cwd: PathBuf,
    peer: Peer,
    config: RoninConfig,
    client: RoninApiClient,
    settings: Mutex<Settings>,
    policy: PermissionController,
    store: Arc<SessionStore>,
    lease: SessionLease,
    extensions: Arc<Extensions>,
    lifetime: CancellationToken,
    closing: CancellationToken,
    forms: bool,
    active: Mutex<Option<ActiveTurn>>,
    jobs: Mutex<JoinSet<()>>,
}

fn spawn(jobs: &Mutex<JoinSet<()>>, task: impl std::future::Future<Output = ()> + Send + 'static) {
    let mut jobs = lock(jobs);
    while jobs.try_join_next().is_some() {}
    jobs.spawn(task);
}

impl Server {
    fn initialize(&self, req: wire::InitializeRequest) -> Value {
        let caps = json!(req.client_capabilities);
        *lock(&self.forms) = caps["elicitation"]["form"].is_object();
        let mut methods = vec![];
        if caps["auth"]["terminal"] == true || caps["_meta"]["terminal-auth"] == true {
            if let Ok(exe) = std::env::current_exe() {
                methods.push(json!({"type":"terminal","id":"ronin-login","name":"Sign in to Ronin","args":["--login"],"_meta":{"terminal-auth":{"command":exe,"args":["login"],"label":"Sign in to Ronin"}}}));
            }
        }
        // v1 is our only supported version. Clients proposing a different
        // version can continue if they support the returned version.
        json!({
            "protocolVersion": agent_client_protocol::schema::ProtocolVersion::V1,
            "agentInfo": {"name":"ronin","title":"Ronin","version":env!("CARGO_PKG_VERSION")},
            "authMethods": methods,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image":true,"embeddedContext":true},
                "mcpCapabilities": {"http":true,"sse":false},
                "sessionCapabilities": {"resume":{},"list":{},"close":{},"delete":{}},
                "auth": {"status":{},"logout":{}}
            }
        })
    }

    fn session(&self, id: &wire::SessionId) -> Result<Arc<Session>, Error> {
        lock(&self.sessions)
            .get(id.0.as_ref())
            .cloned()
            .ok_or_else(|| missing(&id.0))
    }

    // Reserve a turn before returning to dispatch. In particular, an immediately
    // following cancel must see the new token even if the worker hasn't run yet.
    fn dispatch(
        self: &Arc<Self>,
        req: wire::ClientRequest,
        response: Responder,
        peer: Peer,
    ) -> agent_client_protocol::Result<()> {
        use wire::ClientRequest::*;
        let result = match req {
            InitializeRequest(r) => Ok(self.initialize(r)),
            SetSessionModeRequest(r) => self
                .session(&r.session_id)
                .and_then(|s| s.set("mode", &r.mode_id.0))
                .map(|_| json!({})),
            SetSessionConfigOptionRequest(r) => {
                self.session(&r.session_id).and_then(|s| match r.value {
                    wire::SessionConfigOptionValue::ValueId { value } => {
                        s.set(&r.config_id.0, &value.0)
                    }
                    _ => Err(invalid("Expected a select value")),
                })
            }
            PromptRequest(r) => {
                let s = match self.session(&r.session_id) {
                    Ok(s) => s,
                    Err(e) => return response.respond_with_error(e),
                };
                let (model, effort, mode) = {
                    let settings = lock(&s.settings);
                    (
                        settings.model.clone(),
                        settings.effort.clone(),
                        settings.mode,
                    )
                };
                let mut active = lock(&s.active);
                if active.is_some() {
                    return response.respond_with_error(Error::new(
                        -32600,
                        "Session already has an active prompt",
                    ));
                }
                let token = CancellationToken::new();
                *active = Some(ActiveTurn {
                    cancel: token.clone(),
                    native: HarnessRegistry::handles_model(&model.model_id),
                });
                drop(active);
                let worker = s.clone();
                spawn(&s.jobs, async move {
                    let result = worker
                        .prompt(r.prompt, token.clone(), model, effort, mode)
                        .await;
                    let mut active = lock(&worker.active);
                    let result = if token.is_cancelled() {
                        Ok(json!({"stopReason":"cancelled"}))
                    } else {
                        result
                    };
                    *active = None;
                    let _ = response.respond_with_result(result);
                });
                return Ok(());
            }
            CloseSessionRequest(r) => {
                let Some(s) = lock(&self.sessions).remove(r.session_id.0.as_ref()) else {
                    return response.respond_with_error(missing(&r.session_id.0));
                };
                spawn(&self.jobs, async move {
                    s.close().await;
                    let _ = response.respond(json!({}));
                });
                return Ok(());
            }
            other => {
                let server = self.clone();
                spawn(&self.jobs, async move {
                    let opened = match &other {
                        LoadSessionRequest(r) => Some(r.session_id.to_string()),
                        ResumeSessionRequest(r) => Some(r.session_id.to_string()),
                        _ => None,
                    };
                    let result = tokio::select! {
                        _=server.stopping.cancelled()=>return,
                        result=server.request(other,peer)=>result
                    };
                    let session = result.as_ref().ok().and_then(|reply| {
                        reply["sessionId"]
                            .as_str()
                            .or(opened.as_deref())
                            .and_then(|id| lock(&server.sessions).get(id).cloned())
                    });
                    let _ = response.respond_with_result(result);
                    if let Some(session) = session {
                        session.commands();
                    }
                });
                return Ok(());
            }
        };
        response.respond_with_result(result)
    }

    async fn request(&self, req: wire::ClientRequest, peer: Peer) -> Reply {
        use wire::ClientRequest::*;
        let home = user_home_dir();
        let store = SessionStore::new(&home);
        match req {
            NewSessionRequest(r) => {
                self.open(peer, r.cwd, None, false, r.mcp_servers, r.config_options)
                    .await
            }
            LoadSessionRequest(r) => {
                self.open(
                    peer,
                    r.cwd,
                    Some(r.session_id),
                    true,
                    r.mcp_servers,
                    r.config_options,
                )
                .await
            }
            ResumeSessionRequest(r) => {
                self.open(
                    peer,
                    r.cwd,
                    Some(r.session_id),
                    false,
                    r.mcp_servers,
                    r.config_options,
                )
                .await
            }
            ListSessionsRequest(r) => {
                if r.cwd
                    .as_ref()
                    .is_some_and(|p| !p.is_absolute() || !p.is_dir())
                {
                    return Err(invalid("Expected an existing absolute directory"));
                }
                let sessions:Vec<_>=store.list_summaries(r.cwd.as_deref()).into_iter().filter(|s|!s.is_unused()).map(|s|{
                    json!({"sessionId":s.id,"cwd":s.cwd,"title":s.title,"updatedAt":s.updated_at})
                }).collect();
                Ok(json!({"sessions":sessions}))
            }
            DeleteSessionRequest(r) => {
                let id = &r.session_id.0;
                if store.load(id).is_err() {
                    return Err(missing(id));
                }
                let Ok(_lease) = store.acquire_lease(id, "cli", env!("CARGO_PKG_VERSION"), true)
                else {
                    return Err(failure("Close the session before deleting it"));
                };
                store.trash(id).map(|_| json!({})).map_err(failure)
            }
            LogoutRequest(_) | AuthenticateRequest(_) | AuthStatusRequest(_) => {
                let Ok(cwd) = std::env::current_dir() else {
                    return Err(failure("Working directory unavailable"));
                };
                let config = match load_config(&cwd, &home) {
                    Ok(c) => c,
                    Err(e) => return Err(failure(e)),
                };
                if matches!(req, LogoutRequest(_)) {
                    let manager = lock(&self.catalogs).remove(&config.api_url).map_or_else(
                        || Arc::new(CredentialManager::new(config.api_url, home)),
                        |entry| entry.manager,
                    );
                    return match manager.logout().await {
                        Ok(()) => Ok(json!({})),
                        Err(e) if e.code == "remote_logout_failed" => Ok(json!({})),
                        Err(_) => Err(failure("Logout failed")),
                    };
                }
                if matches!(req, AuthenticateRequest(_)) {
                    if let Some(entry) = lock(&self.catalogs).get_mut(&config.api_url) {
                        entry.client = entry.client.clone().with_hosted_enabled(entry.hosted);
                    }
                }
                let available = hosted(&config)
                    || !config.endpoints.is_empty()
                    || matches!(timeout(Duration::from_secs(3),self.client(&config,&cwd).models()).await,Ok(Ok(models)) if !models.is_empty());
                if matches!(req, AuthStatusRequest(_)) {
                    Ok(if available {
                        json!({"state":"authenticated","accounts":[{"label":"Ronin","active":true}]})
                    } else {
                        json!({"state":"unauthenticated"})
                    })
                } else if available {
                    Ok(json!({}))
                } else {
                    Err(Error::auth_required())
                }
            }
            _ => Err(Error::method_not_found()),
        }
    }
}

fn hosted(config: &RoninConfig) -> bool {
    // Integration binaries run outside cfg(test). Never query a developer's vault there.
    if std::env::var_os("RONIN_TEST_NO_VAULT").is_some() {
        return false;
    }
    let c = crate::storage::load_credentials_for(&user_home_dir(), &config.api_url);
    c.dev_user_id.is_some()
        || c.refresh_token.is_some()
        || c.access_token.is_some()
            && c.expires_at
                .is_none_or(|t| t > chrono::Utc::now().timestamp())
}

async fn signal() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Serve one ACP connection until transport shutdown or a termination signal.
pub async fn run() -> Result<(), String> {
    let server = Arc::new(Server::default());
    let requests = server.clone();
    let notifications = server.clone();
    let connection = Agent
        .v1()
        .name("ronin")
        .on_receive_request(
            async move |req: wire::ClientRequest, responder, peer| {
                requests.dispatch(req, responder, peer)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |cancel: wire::CancelNotification, _| {
                if let Ok(session) = notifications.session(&cancel.session_id) {
                    session.cancel()
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new());
    tokio::select! {_=signal()=>{},_=connection=>{}}
    server.stopping.cancel();
    let mut jobs = std::mem::take(&mut *lock(&server.jobs));
    let _ = timeout(Duration::from_secs(5), async {
        let sessions = std::mem::take(&mut *lock(&server.sessions));
        tokio::join!(
            async { while jobs.join_next().await.is_some() {} },
            futures::future::join_all(sessions.into_values().map(Session::close))
        );
        // An open request may have completed during shutdown.
        let remaining = std::mem::take(&mut *lock(&server.sessions));
        futures::future::join_all(remaining.into_values().map(Session::close)).await;
    })
    .await;
    Ok(())
}
