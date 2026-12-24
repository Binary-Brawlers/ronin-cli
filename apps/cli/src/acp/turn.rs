use super::*;
use crate::run::{run_prompt_inner, RunRequest};
use tokio::sync::{mpsc, oneshot};

fn reference(cwd: &Path, link: wire::ResourceLink) -> String {
    if let (Ok(url), Ok(root)) = (reqwest::Url::parse(&link.uri), cwd.canonicalize()) {
        if let Ok(path) = url.to_file_path() {
            if let Ok(path) = path.canonicalize() {
                if path.starts_with(root) {
                    return path.display().to_string();
                }
            }
        }
    }
    format!("[{}] {}", link.name, link.uri)
}

fn parts(cwd: &Path, blocks: Vec<wire::ContentBlock>) -> Result<Vec<ContentPart>, Error> {
    use wire::{ContentBlock::*, EmbeddedResourceResource::*};
    let mut parts = vec![];
    for block in blocks {
        let part = match block {
            Text(t) => ContentPart::Text { text: t.text },
            ResourceLink(r) => ContentPart::Text {
                text: reference(cwd, r),
            },
            Image(i) if i.mime_type.starts_with("image/") => ContentPart::Image {
                mime_type: i.mime_type,
                data: i.data,
            },
            Resource(r) => match r.resource {
                TextResourceContents(t) => ContentPart::Text {
                    text: format!("\n[{}]\n{}", t.uri, t.text),
                },
                BlobResourceContents(b) => match b.mime_type {
                    Some(mime_type) if mime_type.starts_with("image/") => ContentPart::Image {
                        mime_type,
                        data: b.blob,
                    },
                    _ => return Err(invalid("Only image blobs are supported")),
                },
                _ => return Err(invalid("Unsupported resource")),
            },
            _ => {
                return Err(invalid(
                    "Expected text, image or resource. Audio is unsupported.",
                ))
            }
        };
        parts.push(part)
    }
    Ok(parts)
}

impl Session {
    pub(super) async fn prompt(
        self: &Arc<Self>,
        blocks: Vec<wire::ContentBlock>,
        cancel: CancellationToken,
        model: ModelSummary,
        effort: Option<String>,
        mode: PermissionMode,
    ) -> Reply {
        let mut local = match self.store.load(&self.id) {
            Ok(s) => s,
            Err(e) => return Err(failure(e)),
        };
        session::repair(&mut local);
        let starts_with_text = matches!(blocks.first(), Some(wire::ContentBlock::Text(_)));
        let mut parts = match parts(&self.cwd, blocks) {
            Ok(v) => v,
            Err(e) => return Err(e),
        };
        if starts_with_text {
            if let Some(ContentPart::Text { text }) = parts.first_mut() {
                if let Some(command) = text.strip_prefix('/') {
                    let (name, args) = command
                        .split_once(char::is_whitespace)
                        .map_or((command, ""), |(n, a)| (n, a.trim()));
                    if self.extensions.skills.list().any(|(n, _)| n == name)
                        && !matches!(name, "compact" | "cost" | "init" | "diff" | "undo")
                    {
                        *text = match self.extensions.skills.expand(name, args) {
                            Ok(s) => s,
                            Err(e) => return Err(invalid(e)),
                        };
                    } else if matches!(name, "compact" | "cost" | "init" | "diff" | "undo") {
                        return self.command(name, args, local, &model, &cancel).await;
                    }
                }
            }
        }
        let content = MessageContent::Parts(parts);
        let content = if content.has_images() {
            if !model.supports_images {
                return Err(invalid("This model does not support images"));
            }
            content
        } else {
            if content.text().trim().is_empty() {
                return Err(invalid("Empty prompt"));
            }
            MessageContent::Text(content.text().into_owned())
        };
        // Older session totals have no currency breakdown. Never convert
        // hosted credits into USD by switching models.
        let base = if local
            .model_history
            .iter()
            .all(|id| id.starts_with("custom/") == model.model_id.starts_with("custom/"))
        {
            local.cost_micro
        } else {
            0
        };
        let mut config = self.config.clone();
        config.permission_mode = mode;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (sync, mut barriers) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let request = RunRequest {
            extensions: Some(self.extensions.clone()),
            limits: Default::default(),
            content,
            reasoning_effort: effort,
            model: &model.model_id,
            max_credits: None,
            dangerous: false,
            cwd: &self.cwd,
            session: Some(local),
            cancel: Some(cancel.clone()),
            event_tx: Some(tx),
            authorizer: Some(Arc::new(Approval {
                session: self.clone(),
                sync,
                cancel: cancel.clone(),
            })),
            web_search: config.web_search,
            questioner: if self.forms { Some(self.clone()) } else { None },
            source: "cli",
        };
        let mut updates = updates::Updates::default();
        let run = run_prompt_inner(
            self.client.clone(),
            &config,
            self.store.clone(),
            request,
            Some(&self.lease),
        );
        tokio::pin!(run);
        let outcome = loop {
            tokio::select! {
                biased;
                Some(event)=rx.recv()=>updates.event(self,&model,base,event),
                Some(ready)=barriers.recv()=>{let _=ready.send(());}
                result=&mut run=>break result
            }
        };
        // A single poll can publish multiple events and finish the run.
        while let Ok(event) = rx.try_recv() {
            updates.event(self, &model, base, event)
        }
        updates.flush(self, &model);
        use AgentStopReason::*;
        let reason = match outcome {
            Ok(o) => {
                self.title(&o.session);
                o.result.stop_reason
            }
            Err(e) if e.starts_with("output_truncated") => ContextLimit,
            Err(e) if e.starts_with("refusal") || e.starts_with("content_filter") => Stopped,
            Err(e) => match crate::headless::error_code(&e) {
                6 => return Err(Error::new(-32000, e)),
                // The error says what to do, such as adding credits.
                4 => {
                    let advice = e.trim_start_matches("budget_exhausted: ");
                    self.chunk("agent_message_chunk", &format!("\n[Ronin] {advice}\n"));
                    return Ok(json!({"stopReason":"end_turn","_meta":{"budgetExhausted":true}}));
                }
                5 => ContextLimit,
                130 => Aborted,
                _ => return Err(failure(e)),
            },
        };
        let stop = match reason {
            Complete => "end_turn",
            Aborted => "cancelled",
            ContextLimit => "max_tokens",
            MaxRounds => "max_turn_requests",
            Stopped => "refusal",
            BudgetExhausted => {
                self.chunk("agent_message_chunk", "\n[Ronin] Budget exhausted.\n");
                return Ok(json!({"stopReason":"end_turn","_meta":{"budgetExhausted":true}}));
            }
        };
        Ok(json!({"stopReason":stop}))
    }

    async fn command(
        self: &Arc<Self>,
        name: &str,
        args: &str,
        mut local: LocalSession,
        model: &ModelSummary,
        cancel: &CancellationToken,
    ) -> Reply {
        let mode = lock(&self.settings).mode;
        let message = match name {
            "cost" if local.model_history.iter().any(|id|id.starts_with("custom/")!=local.model.starts_with("custom/")) => format!("{} rounds. This session uses both credits and USD. See individual usage updates.",local.rounds),
            "cost" => format!(
                "{} rounds, {:.6} {}",
                local.rounds,
                local.cost_micro as f64 / 1e6,
                if local.model.starts_with("custom/") {
                    "USD"
                } else {
                    "credits"
                }
            ),
            "diff" | "undo" if local.last_turn_changes.is_empty() => {
                "No file changes recorded.".into()
            }
            "diff" => diff_file_changes(&local.last_turn_changes),
            "undo" if mode == PermissionMode::Plan => {
                return Err(invalid("Plan mode is read-only"))
            }
            "undo" => {
                let message = match undo_file_changes(&self.cwd, &local.last_turn_changes) {
                    Ok(paths) => {
                        local.last_turn_changes.clear();
                        local.last_turn_affected_paths.clear();
                        local.last_turn_commands.clear();
                        format!("Undid changes to {}", paths.join(", "))
                    }
                    Err(e) => {
                        local
                            .last_turn_changes
                            .retain(|c| !e.restored_paths.contains(&c.path));
                        local
                            .last_turn_affected_paths
                            .retain(|p| !e.restored_paths.contains(p));
                        e.to_string()
                    }
                };
                if let Err(e) = self.store.save(&local) {
                    return Err(failure(e));
                }
                message
            }
            "compact" => {
                let budget =
                    CostBudget::new(self.config.max_credits.map(|c| (c * 1e6).round() as u64));
                let id = match &self.config.internal_model {
                    Some(id) if matches!(tokio::select!{
                        _=cancel.cancelled()=>return Err(Error::request_cancelled()),
                        result=self.client.resolve_model(id)=>result
                    },Ok(Some(_)))=>id,
                    _=>&model.model_id
                };
                match crate::compaction::compact_session(
                    &self.client,
                    &self.store,
                    local,
                    id,
                    &budget,
                    cancel,
                )
                .await
                {
                    Ok(_) => "Conversation compacted.".into(),
                    Err(e) => return Err(failure(e)),
                }
            }
            "init" => {
                let content = match crate::context::init_content(&self.cwd, args == "--force") {
                    Ok(c) => c,
                    Err(e) => return Err(invalid(e)),
                };
                let Some(tool) = create_mutation_tools(&self.cwd)
                    .ok()
                    .and_then(|tools| tools.into_iter().next())
                else {
                    return Err(failure("Write tool unavailable"));
                };
                let args = json!({"path":"RONIN.md","content":content});
                let desc = match tool.describe_permission(&args).await {
                    Ok(d) => d,
                    Err(e) => return Err(invalid(e)),
                };
                let id = uuid::Uuid::new_v4().to_string();
                let hooks = self.bound_hooks();
                if let Err(e) = hooks.before_tool(tool.as_ref(), &args, &id, cancel).await {
                    return Err(failure(e));
                }
                if !self
                    .approve(tool.as_ref(), &args, desc.as_ref(), &id, cancel)
                    .await
                {
                    return Err(failure("Permission denied"));
                }
                let result = tool.execute(&args, cancel).await;
                hooks
                    .after_tool(tool.as_ref(), &args, &id, &result, cancel)
                    .await;
                if result.is_error {
                    return Err(failure(result.result));
                }
                local.last_turn_changes = result.metadata.file_changes;
                local.last_turn_affected_paths = result.metadata.affected_paths;
                local.last_turn_commands.clear();
                if let Err(e) = self.store.save(&local) {
                    return Err(failure(e));
                }
                result.result
            }
            _ => return Err(invalid("Unknown command")),
        };
        self.chunk("agent_message_chunk", &message);
        Ok(json!({"stopReason":"end_turn"}))
    }

    async fn approve(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        description: Option<&ToolPermissionDescription>,
        id: &str,
        cancel: &CancellationToken,
    ) -> bool {
        let policy = || {
            self.policy
                .preauthorize_in(lock(&self.settings).mode, tool, description)
        };
        if let Some(decision) = policy() {
            return decision;
        }
        let Some(desc) = description else {
            return false;
        };
        let persistent = matches!(tool.kind(), AgentToolKind::External | AgentToolKind::Edit)
            || tool.kind() == AgentToolKind::Shell
                && !desc.persistence_key.contains(['\r', '\n'])
                && !desc.persistence_key.trim().is_empty();
        let mut call = self.call(id, &tool.name(), args);
        call["title"] = json!(desc.summary);
        let mut content = vec![];
        if let Some(change) = tool.proposed_change(args).await {
            content.push(self.diff(&change))
        } else if let Some(text) = &desc.preview {
            content.push(updates::wrapped(json!({"type":"text","text":text})))
        }
        if let Some(text) = &desc.warning {
            content.push(updates::wrapped(json!({"type":"text","text":text})))
        }
        call["content"] = json!(content);
        let options: Vec<_> = [
            ("allow_once", "Allow once"),
            ("allow_always", "Always allow"),
            ("reject_once", "Reject"),
        ]
        .into_iter()
        .filter(|(k, _)| persistent || *k != "allow_always")
        .map(|(k, name)| json!({"kind":k,"optionId":k,"name":name}))
        .collect();
        let Ok(request) = serde_json::from_value::<wire::RequestPermissionRequest>(
            json!({"sessionId":self.id,"toolCall":call,"options":options}),
        ) else {
            return false;
        };
        let response = tokio::select! {
            biased;
            _=cancel.cancelled()=>return false,
            result=self.peer.send_request(request).block_task()=>match result{Ok(r)=>json!(r),Err(_)=>return false}
        };
        if cancel.is_cancelled()
            || policy() == Some(false)
            || response["outcome"]["outcome"] != "selected"
        {
            return false;
        }
        match response["outcome"]["optionId"].as_str() {
            Some("allow_once") => true,
            Some("allow_always") if persistent => self.policy.persist_grant(tool, desc).is_ok(),
            _ => false,
        }
    }
}

struct Approval {
    session: Arc<Session>,
    sync: mpsc::UnboundedSender<oneshot::Sender<()>>,
    cancel: CancellationToken,
}
#[async_trait::async_trait]
impl PermissionAuthorizer for Approval {
    async fn authorize(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        description: Option<&ToolPermissionDescription>,
        id: &str,
    ) -> bool {
        // Drain ToolRequested before publishing a request referring to its ID.
        let (tx, rx) = oneshot::channel();
        if self.sync.send(tx).is_err() || rx.await.is_err() {
            return false;
        }
        self.session
            .approve(tool, args, description, id, &self.cancel)
            .await
    }
}

#[async_trait::async_trait]
impl UserQuestioner for Session {
    async fn ask(
        &self,
        questions: Vec<UserQuestion>,
        cancel: &CancellationToken,
    ) -> Result<Vec<UserAnswer>, String> {
        let mut answers = vec![];
        for q in questions {
            let options: Vec<_> = q
                .options
                .iter()
                .map(|o| json!({"const":o.id,"title":o.label}))
                .collect();
            let field = if q.multi_select {
                json!({"type":"array","title":q.header,"items":{"anyOf":options}})
            } else {
                json!({"type":"string","title":q.header,"oneOf":options})
            };
            let mut schema = json!({"type":"object","properties":{"answer":field}});
            if q.options.is_empty() {
                schema = json!({"type":"object","properties":{"other":{"type":"string","title":q.header}},"required":["other"]})
            } else if q.allow_other {
                schema["properties"]["other"] = json!({"type":"string","title":"Other"})
            } else {
                schema["required"] = json!(["answer"])
            }
            let Ok(req) = serde_json::from_value::<wire::CreateElicitationRequest>(
                json!({"mode":"form","sessionId":self.id,"message":q.question,"requestedSchema":schema}),
            ) else {
                return Err("Unsupported question".into());
            };
            let response = tokio::select! {
                _=cancel.cancelled()=>return Err("Cancelled".into()),
                result=self.peer.send_request(req).block_task()=>match result{Ok(r)=>json!(r),Err(_)=>return Err("Question unavailable".into())}
            };
            if response["action"] != "accept" {
                return Err("Question declined".into());
            }
            let content = &response["content"];
            let selected_option_ids = match &content["answer"] {
                Value::String(s) => vec![s.clone()],
                Value::Array(v) => v
                    .iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect(),
                _ => vec![],
            };
            answers.push(UserAnswer {
                question_id: q.id,
                selected_option_ids,
                other_text: content["other"].as_str().map(str::to_owned),
            });
        }
        Ok(answers)
    }
}
