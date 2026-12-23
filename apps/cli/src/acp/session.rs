use super::*;
use PermissionMode::{AcceptEdits, Auto, Default as Manual, Plan};

const MODES: [(&str, &str, PermissionMode); 4] = [
    ("default", "Manual", Manual),
    ("accept-edits", "Accept edits", AcceptEdits),
    ("plan", "Plan", Plan),
    ("auto", "Auto", Auto),
];

pub(super) struct Settings {
    models: Vec<ModelSummary>,
    pub model: ModelSummary,
    pub mode: PermissionMode,
    pub effort: Option<String>,
}

impl Settings {
    fn mode_id(&self) -> &'static str {
        MODES
            .iter()
            .find(|m| m.2 == self.mode)
            .map_or("default", |m| m.0)
    }
    fn modes(&self) -> Value {
        json!({"currentModeId":self.mode_id(),"availableModes":MODES.map(|(id,name,_)|json!({"id":id,"name":name}))})
    }
    fn options(&self) -> Value {
        let mut options = vec![
            json!({"id":"model","type":"select","category":"model","name":"Model","currentValue":self.model.model_id,"options":self.models.iter().map(|m|json!({"value":m.model_id,"name":m.display_name})).collect::<Vec<_>>()}),
            json!({"id":"mode","type":"select","category":"mode","name":"Mode","currentValue":self.mode_id(),"options":MODES.map(|(id,name,_)|json!({"value":id,"name":name}))}),
        ];
        if let Some(current) = &self.effort {
            options.push(json!({"id":"effort","type":"select","category":"thought_level","name":"Reasoning effort","currentValue":current,"options":self.model.reasoning_efforts.iter().map(|e|json!({"value":e,"name":e})).collect::<Vec<_>>() }));
        }
        Value::Array(options)
    }
    fn change(&mut self, key: &str, value: &str) -> Result<(), Error> {
        match key {
            "mode" => match MODES.iter().find(|m| m.0 == value) {
                Some(m) => self.mode = m.2,
                None => return Err(invalid("Unknown mode")),
            },
            "model" => match self.models.iter().find(|m| m.model_id == value) {
                Some(m) => {
                    self.model = m.clone();
                    self.effort = m.reasoning_efforts.first().cloned()
                }
                None => return Err(invalid("Unknown model")),
            },
            "effort" if self.model.reasoning_efforts.iter().any(|e| e == value) => {
                self.effort = Some(value.to_owned())
            }
            _ => return Err(invalid("Unsupported configuration option or value")),
        }
        Ok(())
    }
}

impl Session {
    pub(super) fn set(&self, key: &str, value: &str) -> Reply {
        let mut settings = lock(&self.settings);
        let previous = settings.mode;
        if let Err(e) = settings.change(key, value) {
            return Err(e);
        }
        // A native process receives its policy in argv. Stop it before
        // acknowledging a mode change so it cannot retain broader access.
        if previous != settings.mode {
            if let Some(turn) = lock(&self.active).as_ref().filter(|t| t.native) {
                turn.cancel.cancel()
            }
        }
        if key == "mode" {
            self.update(
                json!({"sessionUpdate":"current_mode_update","currentModeId":settings.mode_id()}),
            )
        }
        let options = settings.options();
        self.update(json!({"sessionUpdate":"config_option_update","configOptions":options}));
        Ok(json!({"configOptions":options}))
    }
    pub(super) fn cancel(&self) {
        if let Some(turn) = lock(&self.active).as_ref() {
            turn.cancel.cancel()
        }
    }
    pub(super) async fn close(self: Arc<Self>) {
        self.closing.cancel();
        self.cancel();
        let mut jobs = std::mem::take(&mut *lock(&self.jobs));
        let _ = timeout(Duration::from_secs(3), async {
            while jobs.join_next().await.is_some() {}
        })
        .await;
        self.extensions.shutdown().await;
        self.lifetime.cancel();
        jobs.shutdown().await;
    }
}

impl Session {
    /// Hooks for work done outside the shared prompt runner, with warnings sent to the client.
    pub(super) fn bound_hooks(self: &Arc<Self>) -> Arc<BoundHooks> {
        let weak = Arc::downgrade(self);
        self.extensions
            .hooks
            .clone()
            .with_warning_handler(move |warning| {
                if let Some(session) = weak.upgrade() {
                    session.note(&warning)
                }
            })
            .bind(&self.id)
    }
}

fn spec(server: wire::McpServer) -> Result<McpServerSpec, Error> {
    match server {
        wire::McpServer::Stdio(s) => Ok(McpServerSpec::client(
            s.name,
            McpTransport::Stdio {
                command: s.command.to_string_lossy().into_owned(),
                args: s.args,
                env: s.env.into_iter().map(|v| (v.name, v.value)).collect(),
                cwd: None,
            },
        )),
        wire::McpServer::Http(s) => Ok(McpServerSpec::client(
            s.name,
            McpTransport::Http {
                url: s.url,
                headers: s.headers.into_iter().map(|h| (h.name, h.value)).collect(),
            },
        )),
        _ => Err(invalid("SSE is unsupported. Use stdio or HTTP for MCP.")),
    }
}

impl Server {
    pub(super) fn client(&self, config: &RoninConfig, cwd: &Path) -> RoninApiClient {
        let home = user_home_dir();
        let enabled = hosted(config);
        let mut catalogs = lock(&self.catalogs);
        let entry = catalogs.entry(config.api_url.clone()).or_insert_with(|| {
            let manager = Arc::new(CredentialManager::new(&config.api_url, &home));
            let client = RoninApiClient::new(&config.api_url, manager.clone())
                .with_harnesses(Arc::new(HarnessRegistry::new(&home, cwd, Manual)))
                .with_endpoints(config.endpoints.clone())
                .with_hosted_enabled(enabled);
            Catalog {
                client,
                manager,
                hosted: enabled,
            }
        });
        // Terminal login happens in another process, possibly between two
        // session/new attempts on the same connection.
        if enabled != entry.hosted {
            entry.client = entry.client.clone().with_hosted_enabled(enabled);
            entry.hosted = enabled;
        }
        // Endpoints may have been added since this client was cached.
        entry
            .client
            .clone()
            .with_endpoints(config.endpoints.clone())
    }

    pub(super) async fn open(
        &self,
        peer: Peer,
        cwd: PathBuf,
        id: Option<wire::SessionId>,
        replay: bool,
        servers: Vec<wire::McpServer>,
        initial: Vec<wire::InitialSessionConfigOption>,
    ) -> Reply {
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(invalid("cwd must be an existing absolute directory"));
        }
        let servers = match servers.into_iter().map(spec).collect::<Result<Vec<_>, _>>() {
            Ok(v) => v,
            Err(e) => return Err(e),
        };
        let home = user_home_dir();
        let store = Arc::new(SessionStore::new(&home));
        let mut config = match load_config(&cwd, &home) {
            Ok(c) => c,
            Err(e) => return Err(failure(e)),
        };
        if config.permission_mode == PermissionMode::Yolo
            || config.permission_mode == Auto && !crate::config::user_enabled_auto(&home)
        {
            config.permission_mode = Manual;
        }
        let saved = if let Some(id) = id {
            let Ok(session) = store.load(&id.0) else {
                return Err(missing(&id.0));
            };
            if Path::new(&session.cwd).canonicalize().ok() != cwd.canonicalize().ok() {
                return Err(invalid("Session belongs to a different workspace"));
            }
            Some(session)
        } else {
            None
        };
        let client = self.client(&config, &cwd);
        let fetch = client.clone();
        let mut catalog = Box::pin(async move { fetch.models().await });
        let (mut models, refresh) = match timeout(Duration::from_secs(3), &mut catalog).await {
            Ok(Ok(models)) => (models, false),
            Ok(Err(e)) if e.code != "credentials_missing" && !matches!(e.status, 401 | 403) => {
                return Err(failure(e))
            }
            Ok(Err(_)) => return Err(Error::auth_required()),
            Err(_) => {
                let fallback = client.without_harnesses();
                let models = match timeout(Duration::from_secs(2), fallback.models()).await {
                    Ok(Ok(v)) => v,
                    _ => vec![],
                };
                (models, true)
            }
        };
        models.retain(|m| m.supports_tools);
        let preferred = saved
            .as_ref()
            .map(|s| &s.model)
            .or(config.default_model.as_ref());
        if let Some(id) = preferred
            .filter(|id| id.starts_with("custom/") && !models.iter().any(|m| &m.model_id == *id))
        {
            if let Ok(Some(m)) = timeout(Duration::from_secs(1), config.endpoints.resolve(id)).await
            {
                if m.supports_tools {
                    models.push(m)
                }
            }
        }
        let Some(model) = models
            .iter()
            .find(|m| Some(&m.model_id) == preferred)
            .or(models.first())
            .cloned()
        else {
            return Err(Error::auth_required());
        };
        let mut settings = Settings {
            models,
            effort: model.reasoning_efforts.first().cloned(),
            model,
            mode: config.permission_mode,
        };
        for r in initial {
            let wire::SessionConfigOptionValue::ValueId { value } = r.value else {
                return Err(invalid("Expected a select option"));
            };
            if let Err(e) = settings.change(&r.config_id.0, &value.0) {
                return Err(e);
            }
        }
        let policy = match PermissionController::new(&cwd, &home, config.clone(), false, true) {
            Ok(p) => p,
            Err(e) => return Err(failure(e)),
        };
        let fresh = saved.is_none();
        let id = match saved {
            Some(s) => s.id,
            None => {
                let (messages, warning) = crate::context::initial_messages(&cwd);
                config.warnings.extend(warning);
                match store.create(&cwd, &settings.model.model_id, messages) {
                    Ok(s) => s.id,
                    Err(e) => return Err(failure(e)),
                }
            }
        };
        let Ok(lease) = store.acquire_lease(&id, "cli", env!("CARGO_PKG_VERSION"), true) else {
            return Err(failure("Session already open in another client"));
        };
        let mut local = match store.load(&id) {
            Ok(s) => s,
            Err(_) => return Err(missing(&id)),
        };
        let lifetime = CancellationToken::new();
        let extensions =
            Arc::new(Extensions::load(&cwd, &home, &config, servers, lifetime.clone()).await);
        let mut reply = json!({"configOptions":settings.options(),"modes":settings.modes()});
        if fresh {
            reply["sessionId"] = json!(id)
        }
        let session = Arc::new(Session {
            id: id.clone(),
            peer,
            cwd,
            config,
            client,
            settings: Mutex::new(settings),
            policy,
            store,
            lease,
            extensions,
            lifetime,
            closing: CancellationToken::new(),
            forms: *lock(&self.forms),
            active: Mutex::new(None),
            jobs: Mutex::new(JoinSet::new()),
        });
        if fresh && !HarnessRegistry::handles_model(&local.model) {
            if let Some(context) = session.bound_hooks().session_start().await {
                local.messages.push(AgentMessage::system(context))
            }
        }
        if repair(&mut local) || fresh {
            if let Err(e) = session.store.save(&local) {
                session.close().await;
                return Err(failure(e));
            }
        }
        if replay {
            session.replay(&local)
        }
        for warning in session
            .config
            .warnings
            .iter()
            .chain(&session.extensions.warnings)
            .chain(&session.policy.take_warnings())
        {
            session.note(warning)
        }
        lock(&self.sessions).insert(id, session.clone());
        if refresh {
            let worker = session.clone();
            spawn(&session.jobs, async move {
                if let Ok(models) =
                    tokio::select! {result=catalog=>result,_=worker.closing.cancelled()=>return}
                {
                    let mut settings = lock(&worker.settings);
                    for m in models.into_iter().filter(|m| m.supports_tools) {
                        if !settings.models.iter().any(|old| old.model_id == m.model_id) {
                            settings.models.push(m)
                        }
                    }
                    worker.update(json!({"sessionUpdate":"config_option_update","configOptions":settings.options()}))
                }
            });
        }
        Ok(reply)
    }
}

pub(super) const INTERRUPTED: &str = "Interrupted before a result was recorded.";

// A crash can leave the assistant's tool batch only partially answered.
pub(super) fn repair(local: &mut LocalSession) -> bool {
    let stale_generation = local.active_generation_id.take().is_some();
    let mut pending = Vec::new();
    for message in local.messages.iter().rev() {
        match message {
            AgentMessage::Tool { tool_call_id, .. } => pending.push(tool_call_id.clone()),
            AgentMessage::Assistant {
                tool_calls: Some(calls),
                ..
            } => {
                let missing: Vec<_> = calls
                    .iter()
                    .filter(|c| !pending.contains(&c.id))
                    .map(|c| AgentMessage::Tool {
                        tool_call_id: c.id.clone(),
                        content: INTERRUPTED.into(),
                    })
                    .collect();
                if !missing.is_empty() {
                    local.messages.extend(missing);
                    return true;
                }
                break;
            }
            _ => break,
        }
    }
    stale_generation
}
