//! Read-only progress updates for the current task.
use crate::{AgentTool, AgentToolDefinition, AgentToolKind, DynTool, ToolResult};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Creates the plan tool. The tool call itself carries the displayed plan.
pub fn create_update_plan_tool() -> DynTool {
    Arc::new(UpdatePlan)
}

struct UpdatePlan;

#[async_trait]
impl AgentTool for UpdatePlan {
    fn definition(&self) -> AgentToolDefinition {
        AgentToolDefinition {
            name: "update_plan".into(),
            description: "Show the current plan and progress. Supply the full list of steps."
                .into(),
            parameters: json!({
                "type":"object", "required":["entries"], "additionalProperties":false,
                "properties":{"entries":{"type":"array","items":{
                    "type":"object", "required":["content","status"], "additionalProperties":false,
                    "properties":{
                        "content":{"type":"string","minLength":1},
                        "status":{"type":"string","enum":["pending","in_progress","completed"]},
                        "priority":{"type":"string","enum":["high","medium","low"]}
                    }
                }}}
            }),
        }
    }

    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Read
    }

    async fn execute(&self, args: &Value, _: &CancellationToken) -> ToolResult {
        let Some(entries) = args["entries"].as_array() else {
            return ToolResult::error("entries must be an array.");
        };
        if args.as_object().is_none_or(|fields| fields.len() != 1) {
            return ToolResult::error("Only entries is allowed.");
        }
        for entry in entries {
            if entry["content"]
                .as_str()
                .is_none_or(|text| text.trim().is_empty())
                || !matches!(
                    entry["status"].as_str(),
                    Some("pending" | "in_progress" | "completed")
                )
                || entry
                    .get("priority")
                    .is_some_and(|p| !matches!(p.as_str(), Some("high" | "medium" | "low")))
                || entry.as_object().is_some_and(|fields| {
                    fields
                        .keys()
                        .any(|key| !matches!(key.as_str(), "content" | "status" | "priority"))
                })
            {
                return ToolResult::error("Each plan entry needs nonempty content, a valid status and optionally a valid priority.");
            }
        }
        ToolResult::ok("Plan updated.")
    }
}

#[tokio::test]
async fn validates_plan_entries() {
    let cancel = CancellationToken::new();
    let mut args = json!({"entries":[{"content":"Test","status":"in_progress","priority":"high"}]});
    assert_eq!(
        UpdatePlan.execute(&args, &cancel).await.result,
        "Plan updated."
    );
    for (key, value) in [("content", " "), ("priority", "urgent"), ("status", "done")] {
        let previous = args["entries"][0][key].take();
        args["entries"][0][key] = json!(value);
        assert!(UpdatePlan.execute(&args, &cancel).await.is_error);
        args["entries"][0][key] = previous;
    }
}
