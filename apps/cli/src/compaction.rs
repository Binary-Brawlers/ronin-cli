//! Transcript compaction shared by all clients.
use crate::{
    client::RoninApiClient,
    run::{is_project_instruction, scoped_session_id},
    storage::{LocalSession, SessionStore},
};
use futures::StreamExt;
use ronin_agent_core::*;
use tokio_util::sync::CancellationToken;

fn plain(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Parts(parts) => parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => text.as_str(),
                ContentPart::Image { .. } => "[image]",
            })
            .collect(),
    }
}

fn render(message: &AgentMessage) -> String {
    match message {
        AgentMessage::User { content } => format!("User: {}", plain(content)),
        AgentMessage::System { content } => format!("System: {content}"),
        AgentMessage::Tool {
            tool_call_id,
            content,
        } => format!("Result {tool_call_id}: {}", plain(content)),
        AgentMessage::Assistant {
            content,
            tool_calls,
            ..
        } => {
            let mut line = format!("Assistant: {content}");
            for call in tool_calls.iter().flatten() {
                line.push_str(&format!(
                    "\nCall {} {} {}",
                    call.id, call.name, call.arguments
                ));
            }
            line
        }
    }
}

pub(crate) fn estimate(messages: &[AgentMessage], window: u64) -> f64 {
    messages
        .iter()
        .map(|m| render(m).chars().count() + 1)
        .sum::<usize>() as f64
        / 4.0
        / window.max(1) as f64
}

const MARKER: &str = "[truncated]";

fn transcript(messages: &[AgentMessage], limit: usize) -> String {
    let mut lines: Vec<_> = messages
        .iter()
        .map(|message| {
            let mut line = render(message);
            if matches!(message, AgentMessage::Tool { .. }) && line.len() > 8192 {
                let mut end = 8192;
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                line.truncate(end);
                line.push_str(MARKER);
            }
            line.push('\n');
            line
        })
        .collect();
    let total: usize = lines.iter().map(String::len).sum();
    if total <= limit {
        return lines.concat();
    }
    let mut excess = total.saturating_sub(limit.saturating_sub(MARKER.len()));
    for tools in [true, false] {
        for (message, line) in messages.iter().zip(&mut lines) {
            if excess == 0 {
                break;
            }
            if matches!(message, AgentMessage::Tool { .. }) == tools {
                let mut cut = excess.min(line.len());
                while !line.is_char_boundary(cut) {
                    cut += 1;
                }
                line.drain(..cut);
                excess = excess.saturating_sub(cut);
            }
        }
    }
    format!("{MARKER}{}", lines.concat())
}

// Walk backwards in complete groups. Reserve the last user message separately.
fn tail(messages: &[AgentMessage], window: u64) -> Result<(usize, usize), String> {
    let nothing = "Nothing to compact.";
    let Some(user) = messages
        .iter()
        .rposition(|m| matches!(m, AgentMessage::User { .. }))
    else {
        return Err(nothing.into());
    };
    let mut start = messages.len();
    let mut remaining = window as usize;
    while start > user + 1 {
        let mut first = start - 1;
        while first > user && matches!(messages[first], AgentMessage::Tool { .. }) {
            first -= 1;
        }
        let AgentMessage::Assistant { tool_calls, .. } = &messages[first] else {
            break;
        };
        let results = &messages[first + 1..start];
        if tool_calls.as_ref().map_or(0, Vec::len) != results.len()
            || !tool_calls.iter().flatten().all(|call| {
                results.iter().any(
                    |m| matches!(m,AgentMessage::Tool{tool_call_id,..} if tool_call_id==&call.id),
                )
            })
        {
            break;
        }
        let size: usize = messages[first..start]
            .iter()
            .map(|m| render(m).len() + 1)
            .sum();
        if size > remaining {
            break;
        }
        if first == user + 1
            && messages[..user]
                .iter()
                .all(|m| matches!(m, AgentMessage::System { .. }))
        {
            break;
        }
        remaining -= size;
        start = first;
    }
    if start == user + 1
        && messages[..user]
            .iter()
            .all(|m| matches!(m, AgentMessage::System { .. }))
    {
        return Err(nothing.into());
    }
    Ok((user, start))
}

/// Compact a snapshot, committing only a complete, uncancelled summary.
pub async fn compact_session(
    client: &RoninApiClient,
    store: &SessionStore,
    mut session: LocalSession,
    model: &str,
    budget: &CostBudget,
    cancel: &CancellationToken,
) -> Result<LocalSession, String> {
    if budget.is_exhausted() {
        return Err("Compaction budget exhausted.".into());
    }
    let selected = tokio::select! {
    _=cancel.cancelled()=>return Err("Cancelled".into()),
    result=client.resolve_model(model)=>match result{Ok(Some(m))=>m,_=>return Err("No usable compaction model".into())}
    };
    let window = selected.context_window;
    let (user, start) = match tail(&session.messages, window) {
        Ok(indices) => indices,
        Err(e) => return Err(e),
    };
    let output = (window / 4).clamp(1, 4096) as u32;
    let output = selected.max_output_tokens.map_or(output, |n| n.min(output));
    let instruction = concat!(
        "Summarize this transcript for continuation. Preserve intent, decisions, constraints, ",
        "files, commands, test outcomes, unresolved work and identifiers. Return only the summary."
    );
    let limit = (window.saturating_sub(output as u64) as usize)
        .saturating_mul(4)
        .saturating_sub(instruction.len() + 128);
    if limit < MARKER.len() {
        return Err("Context window too small to compact.".into());
    }
    let messages = vec![
        AgentMessage::system(instruction),
        AgentMessage::user(transcript(&session.messages[..start], limit)),
    ];
    let creation = client.create_completion(
        AgentCompletionRequest {
            model: model.into(),
            messages,
            tools: vec![],
            web_search: None,
            session_id: Some(scoped_session_id(&session.provider_session_id, "compact")),
            cache_control: (!model.starts_with("custom/")).then(CacheControl::default),
            reasoning_effort: None,
            max_output_tokens: Some(output),
            max_cost_micro: budget.remaining(),
            temperature: None,
        },
        cancel,
    );
    let opened = tokio::select! {
        _ = cancel.cancelled()=>return Err("Cancelled".into()),
        result = creation=>result,
    };
    let stream = match opened {
        Ok(stream) => stream,
        Err(error) => return Err(error.to_string()),
    };
    let generation_id = stream.generation_id;
    let mut events = stream.events;
    let mut summary = String::new();
    let mut cost = 0;
    let mut complete = false;
    while let Some(event) = tokio::select! {
        _ = cancel.cancelled()=>{
            let _=tokio::time::timeout(std::time::Duration::from_millis(250),client.stop_generation(&generation_id)).await;
            return Err("Cancelled".into())
        },
        item = events.next()=>item
    } {
        let event = match event {
            Ok(event) => event,
            Err(error) => return Err(error.to_string()),
        };
        match event {
            GenerationStreamEvent::Delta { text } => summary.push_str(&text),
            GenerationStreamEvent::Done {
                cost_micro,
                finish_reason,
                ..
            } => {
                cost = match cost_micro {
                    Some(cost) => cost,
                    None => 0,
                };
                budget.add(cost);
                complete = finish_reason == FinishReason::Complete;
                break;
            }
            GenerationStreamEvent::Error { message, .. } => return Err(message),
            _ => {}
        }
    }
    if !complete || summary.trim().is_empty() {
        return Err("Internal generation did not complete.".into());
    }

    if cancel.is_cancelled() {
        return Err("Cancelled".into());
    }
    let mut compacted: Vec<_> = session
        .messages
        .iter()
        .filter(|m| is_project_instruction(m))
        .cloned()
        .collect();
    compacted.push(AgentMessage::system(format!(
        "[RONIN_COMPACTED_CONTEXT]\n{}",
        summary.trim()
    )));
    if session.pending_turn_base.is_some() {
        session.pending_turn_base = Some(compacted.len());
    }
    compacted.push(session.messages[user].clone());
    compacted.extend_from_slice(&session.messages[start..]);
    session.messages = compacted;
    session.cost_micro = session.cost_micro.saturating_add(cost);
    session.compaction_count += 1;
    session.last_usage = None;
    session.context_percent = None;
    session.active_generation_id = None;
    store.save(&session).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(messages: &mut Vec<AgentMessage>, ids: &[&str], size: usize) {
        messages.push(AgentMessage::Assistant {
            content: String::new(),
            reasoning: Some(AssistantReasoning {
                model: "test".into(),
                fields: serde_json::Map::from_iter([(
                    "hidden".into(),
                    serde_json::json!("private reasoning"),
                )]),
            }),
            tool_calls: Some(
                ids.iter()
                    .map(|id| AgentToolCall {
                        id: id.to_string(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    })
                    .collect(),
            ),
        });
        for id in ids.iter().rev() {
            messages.push(AgentMessage::Tool {
                tool_call_id: id.to_string(),
                content: "界".repeat(size).into(),
            });
        }
    }

    #[test]
    fn parallel_results_are_atomic() {
        let mut messages = vec![AgentMessage::user("old"), AgentMessage::user("keep")];
        group(&mut messages, &["a", "b"], 10);
        assert_eq!(tail(&messages, 512), Ok((1, 2)));
        assert_eq!(tail(&messages, 64), Ok((1, 5)));
        messages.pop();
        assert_eq!(tail(&messages, 512), Ok((1, 4)));
    }

    #[test]
    fn long_turn_keeps_recent_groups_and_makes_progress() {
        let mut messages = vec![AgentMessage::system("keep"), AgentMessage::user("exact")];
        assert!(tail(&messages, 512).is_err());
        group(&mut messages, &["large"], 10000);
        group(&mut messages, &["recent"], 5);
        assert_eq!(tail(&messages, 512), Ok((1, 4)));
        assert_eq!(tail(&messages, 100000), Ok((1, 4)));
        let text = transcript(&messages, 200);
        assert!(text.len() <= 200 && text.contains(MARKER));
        assert!(text.contains("User: exact") && text.contains("Call recent"));
        assert!(!text.contains("private reasoning"));
    }

    #[test]
    fn images_are_placeholders() {
        let message = AgentMessage::user(MessageContent::Parts(vec![ContentPart::Image {
            mime_type: "image/png".into(),
            data: "sensitive".into(),
        }]));
        assert_eq!(transcript(&[message], 256), "User: [image]\n");
    }
}
