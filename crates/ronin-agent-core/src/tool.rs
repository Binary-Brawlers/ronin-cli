use crate::AgentToolDefinition;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentToolKind {
    Read,
    Interact,
    Edit,
    Shell,
    /// A tool supplied by an external server.
    External,
    /// A task delegated to a child agent.
    Delegate,
}

/// A base64-encoded image returned by a tool.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolImage {
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    /// Images in display order, following the text result.
    pub images: Vec<ToolImage>,
    pub result: String,
    pub is_error: bool,
    pub metadata: ToolResultMetadata,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMetadata {
    /// Already charged to the shared budget by the child loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micro: Option<u64>,
    pub exit_code: Option<i32>,
    pub truncated: bool,
    pub affected_paths: Vec<String>,
    #[serde(default)]
    pub file_changes: Vec<FileChange>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    /// `None` means the file was created by the tool call.
    pub before: Option<String>,
    pub after: String,
}
impl ToolResult {
    pub fn ok(value: impl Into<String>) -> Self {
        Self {
            images: vec![],
            result: value.into(),
            is_error: false,
            metadata: ToolResultMetadata::default(),
        }
    }
    pub fn error(value: impl Into<String>) -> Self {
        Self {
            images: vec![],
            result: value.into(),
            is_error: true,
            metadata: ToolResultMetadata::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolPermissionDescription {
    pub summary: String,
    pub preview: Option<String>,
    pub persistence_key: String,
    pub warning: Option<String>,
}

#[async_trait]
pub trait AgentTool: Send + Sync {
    fn definition(&self) -> AgentToolDefinition;
    /// The tool's model-facing name. Defaults to `definition().name`; override it to
    /// avoid building the full JSON schema when only the name is needed.
    fn name(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(self.definition().name)
    }
    fn kind(&self) -> AgentToolKind;
    /// Structured preview for clients that render file changes directly.
    async fn proposed_change(&self, _args: &Value) -> Option<FileChange> {
        None
    }
    async fn describe_permission(
        &self,
        _args: &Value,
    ) -> Result<Option<ToolPermissionDescription>, String> {
        Ok(None)
    }
    async fn execute(&self, args: &Value, cancel: &CancellationToken) -> ToolResult;
}

pub type DynTool = Arc<dyn AgentTool>;

pub fn parse_tool_args(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(raw).map_err(|_| {
        format!(
            "Tool arguments were not valid JSON: {}",
            raw.chars().take(200).collect::<String>()
        )
    })
}

#[async_trait]
pub trait PermissionAuthorizer: Send + Sync {
    /// Decides whether this call may run. The ID links any prompt to the request event.
    async fn authorize(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        description: Option<&ToolPermissionDescription>,
        call_id: &str,
    ) -> bool;
}

/// Per-call policy and observation hooks.
#[async_trait]
pub trait ToolHooks: Send + Sync {
    /// Returning an error blocks execution before permission is requested.
    async fn before_tool(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        call_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), String>;
    /// Observes the actual result, including execution failures.
    async fn after_tool(
        &self,
        tool: &dyn AgentTool,
        args: &Value,
        call_id: &str,
        result: &ToolResult,
        cancel: &CancellationToken,
    );
}
