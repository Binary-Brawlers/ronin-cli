use super::*;
use crate::run::RunEvent;
use AgentLoopEvent as Event;

fn blocks(content: &MessageContent) -> Vec<Value> {
    match content {
        MessageContent::Text(text) => vec![json!({"type":"text","text":text})],
        MessageContent::Parts(parts) => parts.iter().map(|p| json!(p)).collect(),
    }
}

pub(super) fn wrapped(block: Value) -> Value {
    json!({"type":"content","content":block})
}

impl Session {
    pub(super) fn update(&self, update: Value) {
        // The schema serializer omits oldText=None. Preserve explicit null for
        // clients distinguishing file creation from an unavailable before-image.
        if update["content"]
            .as_array()
            .is_some_and(|a| a.iter().any(|c| c["type"] == "diff"))
        {
            let _ = self
                .peer
                .send_notification(agent_client_protocol::UntypedMessage {
                    method: "session/update".into(),
                    params: json!({"sessionId":self.id,"update":update}),
                });
            return;
        }
        match serde_json::from_value::<wire::SessionUpdate>(update) {
            Ok(u) => {
                let _ = self
                    .peer
                    .send_notification(wire::SessionNotification::new(self.id.clone(), u));
            }
            Err(_) => eprintln!("Invalid session update"),
        }
    }
    pub(super) fn note(&self, message: &str) {
        self.chunk("agent_thought_chunk", &format!("[Ronin] {message}\n"))
    }
    pub(super) fn chunk(&self, kind: &str, text: &str) {
        self.update(json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}))
    }
    pub(super) fn commands(&self) {
        let commands: Vec<_> = [
            ("compact", "Summarize conversation history"),
            ("diff", "Show the last turn's changes"),
            ("undo", "Undo the last turn's changes"),
            ("cost", "Show session usage"),
            ("init", "Create RONIN.md"),
        ]
        .into_iter()
        .chain(self.extensions.skills.list())
        .map(|(name, description)| json!({"name":name,"description":description}))
        .collect();
        self.update(
            json!({"sessionUpdate":"available_commands_update","availableCommands":commands}),
        )
    }
    pub(super) fn diff(&self, c: &FileChange) -> Value {
        json!({"type":"diff","path":self.cwd.join(&c.path),"oldText":c.before,"newText":c.after})
    }
    pub(super) fn call(&self, id: &str, name: &str, args: &Value) -> Value {
        let kind = match name {
            "write_file" | "edit_file" | "multi_edit" => "edit",
            "bash" => "execute",
            "read_file" | "list_dir" | "load_skill" => "read",
            "grep" | "glob" | "search_files" => "search",
            _ => "other",
        };
        let locations: Vec<_> = args["path"]
            .as_str()
            .into_iter()
            .map(|p| json!({"path":self.cwd.join(p)}))
            .collect();
        json!({"toolCallId":id,"kind":kind,"title":name,"name":name,"status":"pending","rawInput":args,"locations":locations})
    }
    pub(super) fn title(&self, local: &LocalSession) {
        if let Some(title) = &local.title {
            self.update(json!({"sessionUpdate":"session_info_update","title":title,"updatedAt":local.updated_at}))
        }
    }
    pub(super) fn replay(&self, local: &LocalSession) {
        self.title(local);
        let mut plans = HashMap::new();
        // Child activity appears in the same log but has no corresponding
        // top-level transcript message. Match by ID, retaining repeated IDs.
        let mut activity = HashMap::<&str, Vec<bool>>::new();
        for entry in local.activity.iter().rev().filter(|a| a.kind == "tool") {
            activity
                .entry(&entry.id)
                .or_default()
                .push(entry.label.starts_with("Completed"));
        }
        for m in &local.messages {
            match m {
                AgentMessage::User { content } => {
                    for block in blocks(content) {
                        self.update(json!({"sessionUpdate":"user_message_chunk","content":block}))
                    }
                }
                AgentMessage::Assistant {
                    content,
                    tool_calls,
                    ..
                } => {
                    if !content.is_empty() {
                        self.chunk("agent_message_chunk", content)
                    }
                    for c in tool_calls.iter().flatten() {
                        let input = input(&c.arguments);
                        if c.name == "update_plan" {
                            plans.insert(c.id.clone(), input);
                            continue;
                        }
                        let mut call = self.call(&c.id, &c.name, &input);
                        call["sessionUpdate"] = json!("tool_call");
                        self.update(call)
                    }
                }
                AgentMessage::Tool {
                    tool_call_id,
                    content,
                } => {
                    // The log is trimmed and older sessions may lack it. Without
                    // a record, only a repaired call is known to have failed.
                    let status = activity
                        .get_mut(tool_call_id.as_str())
                        .and_then(Vec::pop)
                        .map_or_else(|| content.text() != session::INTERRUPTED, |done| done);
                    if let Some(plan) = plans.remove(tool_call_id) {
                        if status {
                            self.plan(plan)
                        }
                        continue;
                    }
                    self.update(finished(
                        tool_call_id,
                        !status,
                        &content.text(),
                        blocks(content).into_iter().map(wrapped).collect(),
                    ))
                }
                _ => {}
            }
        }
    }
    fn plan(&self, mut input: Value) {
        if let Some(entries) = input["entries"].as_array_mut() {
            for entry in entries.iter_mut() {
                if entry["priority"].is_null() {
                    entry["priority"] = json!("medium")
                }
            }
            self.update(json!({"sessionUpdate":"plan","entries":entries}))
        }
    }
}

fn input(args: &str) -> Value {
    match serde_json::from_str(args) {
        Ok(v) => v,
        Err(_) => json!(args),
    }
}
fn finished(id: &str, failed: bool, output: &str, content: Vec<Value>) -> Value {
    json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":if failed{"failed"}else{"completed"},"rawOutput":output,"content":content})
}

#[derive(Default)]
pub(super) struct Updates {
    plans: HashMap<String, Value>,
    cost: u64,
    usage: Option<u64>,
    last_used: Option<u64>,
    needs_estimate: bool,
}
impl Updates {
    pub(super) fn flush(&mut self, s: &Session, model: &ModelSummary) {
        if let Some(used) = self.usage.take() {
            self.last_used = Some(used);
            let mut line =
                json!({"sessionUpdate":"usage_update","size":model.context_window,"used":used});
            let cost = self.cost as f64 / 1e6;
            if model.model_id.starts_with("custom/") {
                line["cost"] = json!({"amount":cost,"currency":"USD"})
            } else {
                line["_meta"] = json!({"credits":cost})
            }
            if self.needs_estimate {
                line["_meta"]["estimated"] = json!(true);
                self.needs_estimate = false;
            }
            s.update(line)
        }
    }
    pub(super) fn event(&mut self, s: &Session, model: &ModelSummary, base: u64, event: RunEvent) {
        if let RunEvent::Agent(Event::RoundCost(_, total)) = &event {
            self.cost = base.saturating_add(*total)
        }
        self.flush(s, model);
        let (event, scope, meta) = match event {
            RunEvent::Agent(e) => (e, String::new(), None),
            RunEvent::Subagent {
                agent,
                run_id,
                parent_call_id,
                event,
            } => (
                event,
                format!("{run_id}/"),
                Some(json!({"agent":agent,"runId":run_id,"parentToolCallId":parent_call_id})),
            ),
            RunEvent::Checkpoint { checkpoint, .. }
                if self.needs_estimate
                    && matches!(checkpoint.phase, "after_round" | "terminal") =>
            {
                self.usage = Some(
                    (crate::compaction::estimate(&checkpoint.messages, model.context_window)
                        * model.context_window as f64)
                        .ceil() as u64,
                );
                return self.flush(s, model);
            }
            RunEvent::Warning(w) => return s.note(&w.message),
            RunEvent::CompactionStarted { .. } => return s.note("Compacting conversation"),
            RunEvent::CompactionCompleted {
                succeeded,
                cost_micro,
                ..
            } => {
                self.cost += cost_micro;
                return s.note(if succeeded {
                    "Conversation compacted"
                } else {
                    "Compaction failed"
                });
            }
            RunEvent::Started { .. } => {
                self.cost = base;
                return;
            }
            _ => return,
        };
        let mut line = match event {
            Event::Delta(text) if meta.is_none() => return s.chunk("agent_message_chunk", &text),
            Event::Delta(text) | Event::Reasoning(text) => {
                json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":text}})
            }
            Event::RoundStart(_) if meta.is_none() => {
                self.needs_estimate = true;
                return;
            }
            Event::RoundUsage(u, _) if meta.is_none() => {
                self.needs_estimate = false;
                self.usage = Some(u.input_tokens.saturating_add(u.output_tokens));
                return;
            }
            Event::ToolRequested {
                name,
                call_id,
                arguments,
            } => {
                let id = format!("{scope}{call_id}");
                let input = input(&arguments);
                if name == "update_plan" {
                    self.plans.insert(id, input);
                    return;
                }
                let mut call = s.call(&id, &name, &input);
                call["sessionUpdate"] = json!("tool_call");
                call
            }
            Event::ToolStart(name, _, id) if name != "update_plan" => {
                json!({"sessionUpdate":"tool_call_update","toolCallId":format!("{scope}{id}"),"status":"in_progress"})
            }
            Event::ToolRejected {
                call_id, reason, ..
            } => {
                let id = format!("{scope}{call_id}");
                if self.plans.remove(&id).is_some() {
                    return s.note(&reason);
                }
                finished(
                    &id,
                    true,
                    &reason,
                    vec![wrapped(json!({"type":"text","text":reason}))],
                )
            }
            Event::ToolEnd(_, output, failed, id, _, details, images) => {
                // Subagents may spend during the last round, with no later RoundCost to report it.
                // RoundCost totals already include this amount and replace it.
                if let (None, Some(spent)) = (&meta, details.cost_micro.filter(|c| *c > 0)) {
                    self.cost = self.cost.saturating_add(spent);
                    self.usage = self.last_used;
                }
                let id = format!("{scope}{id}");
                if let Some(input) = self.plans.remove(&id) {
                    if !failed {
                        s.plan(input)
                    } else {
                        s.note(&output)
                    }
                    return;
                }
                let mut content = vec![wrapped(json!({"type":"text","text":output}))];
                content.extend(details.file_changes.iter().map(|c| s.diff(c)));
                content.extend(images.into_iter().map(|i| {
                    wrapped(json!({"type":"image","mimeType":i.mime_type,"data":i.data}))
                }));
                finished(&id, failed, &output, content)
            }
            _ => return,
        };
        if let Some(meta) = meta {
            line["_meta"] = meta
        }
        s.update(line)
    }
}
