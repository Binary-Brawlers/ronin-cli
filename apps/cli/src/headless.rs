//! Versioned line-delimited output and headless input validation.
use crate::{
    config::PermissionMode,
    frontmatter::valid_pattern,
    run::{command_ran, RunEvent, RunOutcome},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use ronin_agent_core::{AgentLoopEvent as Event, ContentPart, MessageContent, TokenUsage};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{self, Write},
    path::PathBuf,
};
use tokio_util::sync::CancellationToken;

/// Validate the tool filter before opening any connections.
pub fn allowed_tools(input: &str) -> Result<Vec<String>, String> {
    let names: Vec<_> = input.split(',').map(|s| s.trim().to_owned()).collect();
    if names.iter().all(|s| valid_pattern(s)) {
        Ok(names)
    } else {
        Err("Use exact tool names or a trailing * in --allowed-tools. Configure allowed_commands for shell command rules.".into())
    }
}

/// Read and encode images with a per-file size limit.
pub fn content(prompt: String, images: &[PathBuf]) -> Result<MessageContent, String> {
    use std::io::Read;
    if images.is_empty() {
        return Ok(prompt.into());
    }
    let mut parts = vec![ContentPart::Text { text: prompt }];
    const LIMIT: u64 = 10 * 1024 * 1024;
    for path in images {
        let mut bytes = Vec::new();
        if let Err(e) =
            std::fs::File::open(path).and_then(|f| f.take(LIMIT + 1).read_to_end(&mut bytes))
        {
            return Err(format!("--image {}: {e}", path.display()));
        }
        if bytes.len() as u64 > LIMIT {
            return Err("--image exceeds 10 MB".into());
        }
        let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if bytes.starts_with(&[255, 216, 255]) {
            "image/jpeg"
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            "image/gif"
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            "image/webp"
        } else {
            return Err("--image requires PNG, JPEG, GIF or WebP".into());
        };
        parts.push(ContentPart::Image {
            mime_type: mime.into(),
            data: STANDARD.encode(bytes),
        });
    }
    Ok(MessageContent::Parts(parts))
}

/// Map startup and transport failures to the documented process status.
pub fn error_code(message: &str) -> i32 {
    let lower = message.to_lowercase();
    // First, because argument errors quote user text such as file names.
    if message.starts_with("--") || message.starts_with("Use either --") {
        2
    } else if lower.contains("cancelled") {
        130
    } else if [
        "credentials_missing",
        "auth",
        "no model selected",
        "no usable",
        "unavailable or does not support tools",
        "not logged in",
        "unauthorized",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        6
    } else if lower.contains("budget_exhausted")
        || lower.contains("budget exhausted")
        || lower.contains("insufficient_credits")
    {
        4
    } else if lower.contains("context_length_exceeded") {
        5
    } else {
        1
    }
}

fn usage(tokens: &TokenUsage) -> Value {
    json!({"input_tokens":tokens.input_tokens,"output_tokens":tokens.output_tokens})
}

/// State for one stream, including partial progress on error paths.
#[derive(Default)]
pub struct Stream {
    session: Option<String>,
    plans: HashMap<(String, String), Value>,
    cost: u64,
    rounds: u32,
    last_usage: Option<Value>,
    denied: Vec<String>,
    paths: Vec<String>,
    commands: Vec<String>,
    pending_commands: HashMap<(String, String), String>,
    pending_usage: Option<Value>,
}
impl Stream {
    fn write(&self, mut line: Value, cancel: &CancellationToken) {
        line["version"] = json!(1);
        if let Some(id) = &self.session {
            line["session_id"] = json!(id)
        }
        let mut out = io::stdout().lock();
        if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
            cancel.cancel()
        }
    }
    /// Publish a nonfatal diagnostic.
    pub fn warning(&self, code: &str, message: &str, cancel: &CancellationToken) {
        self.write(
            json!({"type":"warning","code":code,"message":message}),
            cancel,
        )
    }
    /// Translate one runtime event to protocol lines.
    pub fn event(&mut self, event: RunEvent, cancel: &CancellationToken) {
        // Core emits usage immediately before the cost for the same round.
        if let Some(mut line) = self.pending_usage.take() {
            let cost = match &event {
                RunEvent::Agent(Event::RoundCost(n, _))
                | RunEvent::Subagent {
                    event: Event::RoundCost(n, _),
                    ..
                } => self.cost.saturating_add(*n),
                _ => self.cost,
            };
            let value = json!(cost as f64 / 1e6);
            if line["type"] == "subagent" {
                line["event"]["cost_credits"] = value
            } else {
                line["cost_credits"] = value
            }
            self.write(line, cancel);
        }
        let line = match event {
            RunEvent::Started {
                session_id,
                model,
                cwd,
                permission_mode,
                tools,
            } => {
                self.session = Some(session_id);
                let mode = if permission_mode == PermissionMode::Default {
                    json!("manual")
                } else {
                    json!(permission_mode)
                };
                json!({"type":"session_started","model":model,"cwd":cwd,"permission_mode":mode,"tools":tools})
            }
            RunEvent::Warning(w) => return self.warning(&w.code, &w.message, cancel),
            RunEvent::CompactionStarted { model } => {
                json!({"type":"compaction_started","model":model})
            }
            RunEvent::CompactionCompleted {
                model,
                cost_micro,
                succeeded,
            } => {
                self.cost += cost_micro;
                json!({"type":"compaction_finished","succeeded":succeeded,"model":model,"cost_credits":cost_micro as f64/1e6})
            }
            RunEvent::Checkpoint { .. } => return,
            RunEvent::Agent(event) => return self.agent(event, None, cancel),
            RunEvent::Subagent {
                agent,
                run_id,
                parent_call_id,
                event,
            } => return self.agent(event, Some((agent, run_id, parent_call_id)), cancel),
        };
        self.write(line, cancel)
    }

    fn agent(
        &mut self,
        event: Event,
        child: Option<(String, String, String)>,
        cancel: &CancellationToken,
    ) {
        let scope = child
            .as_ref()
            .map_or_else(String::new, |(_, id, _)| id.clone());
        let mut plan = None;
        let line = match event {
            Event::Delta(text) => json!({"type":"text_delta","text":text}),
            Event::Reasoning(text) => json!({"type":"reasoning_delta","text":text}),
            Event::ToolRequested {
                name,
                call_id,
                arguments,
            } => {
                let input = match serde_json::from_str::<Value>(&arguments) {
                    Ok(input) => input,
                    Err(_) => json!(arguments),
                };
                json!({"type":"tool_requested","name":name,"call_id":call_id,"input":input})
            }
            Event::ToolRejected {
                name,
                call_id,
                reason,
                denied: false,
            } => {
                json!({"type":"tool_finished","name":name,"call_id":call_id,"duration_ms":0,"output":reason,"is_error":true,"changed_files":[]})
            }
            Event::ToolRejected {
                name,
                call_id,
                reason,
                denied: true,
            } => {
                self.denied.push(name.clone());
                json!({"type":"tool_denied","name":name,"call_id":call_id,"reason":reason})
            }
            Event::ToolStart(name, args, call_id) => {
                if name == "bash" {
                    if let Ok(input) = serde_json::from_str::<Value>(&args) {
                        if let Some(command) = input["command"].as_str() {
                            self.pending_commands
                                .insert((scope.clone(), call_id.clone()), command.to_owned());
                        }
                    }
                }
                if name == "update_plan" {
                    if let Ok(v) = serde_json::from_str::<Value>(&args) {
                        self.plans
                            .insert((scope, call_id.clone()), v["entries"].clone());
                    }
                }
                json!({"type":"tool_started","name":name,"call_id":call_id})
            }
            Event::ToolEnd(name, output, is_error, call_id, duration_ms, metadata, _) => {
                let key = (scope, call_id.clone());
                if let Some(command) = self.pending_commands.remove(&key) {
                    if command_ran(&output, is_error, &metadata) {
                        self.commands.push(command);
                    }
                }
                if let Some(entries) = self.plans.remove(&key) {
                    if !is_error {
                        plan = Some(json!({"type":"plan","entries":entries}))
                    }
                }
                for path in &metadata.affected_paths {
                    if !self.paths.contains(path) {
                        self.paths.push(path.clone());
                    }
                }
                json!({"type":"tool_finished","name":name,"call_id":call_id,"duration_ms":duration_ms,"output":output,"is_error":is_error,"changed_files":metadata.affected_paths})
            }
            Event::RoundUsage(tokens, context) => {
                let mut v = usage(&tokens);
                if child.is_none() {
                    self.last_usage = Some(v.clone());
                }
                v["type"] = json!("usage");
                v["context_percent"] = json!(context);
                v["cost_credits"] = json!(self.cost as f64 / 1e6);
                v
            }
            Event::RoundCost(amount, _) => {
                self.cost = self.cost.saturating_add(amount);
                return;
            }
            Event::RoundStart(_) => {
                if child.is_none() {
                    self.rounds += 1
                }
                return;
            }
            _ => return,
        };
        for item in std::iter::once(line).chain(plan) {
            let pending = item["type"] == "usage";
            let line = if let Some((agent, id, parent)) = &child {
                json!({"type":"subagent","agent":agent,"run_id":id,"parent_call_id":parent,"event":item})
            } else {
                item
            };
            if pending {
                self.pending_usage = Some(line)
            } else {
                self.write(line, cancel)
            }
        }
    }
    /// End a failed stream, even when no session could be opened.
    pub fn failure(&self, message: &str, code: i32, cancel: &CancellationToken) {
        let reason = match code {
            130 => "cancelled",
            6 => "authentication_or_model",
            2 => "usage_error",
            4 => "budget_exhausted",
            5 => "context_limit",
            _ => "error",
        };
        self.write(
            json!({"type":"error","code":reason,"message":message}),
            cancel,
        );
        self.write(json!({"type":"result","stop_reason":reason,"text":"","rounds":self.rounds,"cost_credits":self.cost as f64/1e6,"usage":self.last_usage,"changed_files":self.paths,"commands":self.commands,"denied_tools":self.denied,"exit_code":code}),cancel)
    }
    /// Finish a completed or interrupted invocation.
    pub fn result(&self, outcome: &RunOutcome, cancel: &CancellationToken) {
        let r = &outcome.result;
        self.write(json!({"type":"result","stop_reason":r.stop_reason,"text":r.final_text,"rounds":r.rounds,"cost_credits":outcome.invocation_cost_micro as f64/1e6,"usage":r.last_usage.as_ref().map(usage),"changed_files":outcome.affected_paths,"commands":outcome.commands,"denied_tools":outcome.denied_tools,"exit_code":outcome.code}),cancel)
    }
}

#[test]
fn argument_errors_ignore_words_in_file_names() {
    assert_eq!(error_code("--image author.png: not found"), 2);
    assert_eq!(error_code("--image cancelled.png: not found"), 2);
    assert_eq!(error_code("credentials_missing: sign in"), 6);
}
