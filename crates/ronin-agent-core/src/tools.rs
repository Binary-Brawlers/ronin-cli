use crate::*;
use async_trait::async_trait;
use ignore::{
    gitignore::{Gitignore, GitignoreBuilder},
    WalkBuilder,
};
use regex::Regex;
use serde_json::{json, Value};
use similar::TextDiff;
use std::{
    borrow::Cow,
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};
use tokio_util::sync::CancellationToken;

const MAX_RESULT_CHARS: usize = 30_000;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_UNDO_BYTES: usize = 2 * 1024 * 1024;
const SHELL_WARNING: &str = "Warning: the shell is shallowly contained. Commands start inside the workspace but can access paths outside it.";

#[derive(Clone)]
pub struct WorkspacePolicy {
    root: PathBuf,
}

impl WorkspacePolicy {
    pub fn new(cwd: impl AsRef<Path>) -> Result<Self, String> {
        match fs::canonicalize(cwd) {
            Ok(root) => Ok(Self { root }),
            Err(error) => Err(error.to_string()),
        }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn resolve_existing(
        &self,
        value: &str,
        directory: bool,
    ) -> Result<(PathBuf, String), String> {
        match self.resolve_existing_with_rules(value, directory) {
            Ok((path, name, _)) => Ok((path, name)),
            Err(error) => Err(error),
        }
    }

    /// Like `resolve_existing`, but also returns the ignore rules loaded for the target so
    /// callers such as `list_dir` can filter children without reloading them.
    fn resolve_existing_with_rules(
        &self,
        value: &str,
        directory: bool,
    ) -> Result<(PathBuf, String, Option<Gitignore>), String> {
        let candidate = self.root.join(value);
        let raw = match candidate.strip_prefix(&self.root) {
            Ok(path) => path,
            Err(_) => return Err("Path escapes the workspace.".into()),
        };
        if secret_path(&raw.to_string_lossy()) {
            return Err("Secret or protected files cannot be accessed.".into());
        }
        let actual = match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(error) => return Err(error.to_string()),
        };
        let resolved = match actual.strip_prefix(&self.root) {
            Ok(path) => path,
            Err(_) => return Err("Path escapes the workspace.".into()),
        };
        if secret_path(&resolved.to_string_lossy()) {
            return Err("Secret or protected files cannot be accessed.".into());
        }
        let meta = match fs::metadata(&actual) {
            Ok(meta) => meta,
            Err(error) => return Err(error.to_string()),
        };
        if directory != meta.is_dir() {
            return Err(if directory {
                "Expected a directory."
            } else {
                "Expected a file."
            }
            .into());
        }
        let rules = self.ignore_rules_for(&actual);
        if is_ignored_by(rules.as_ref(), &actual) {
            return Err("Path is ignored by .gitignore or .roninignore.".into());
        }
        let name = relative(&self.root, &actual);
        Ok((actual, name, rules))
    }
    pub fn resolve_write(&self, value: &str) -> Result<(PathBuf, String), String> {
        match self.validate_write_path(value) {
            Ok((candidate, _)) if self.is_ignored(&candidate) => {
                Err("Path is ignored by .gitignore or .roninignore.".into())
            }
            result => result,
        }
    }

    /// Undo still enforces path safety even when ignore rules have changed.
    fn validate_write_path(&self, value: &str) -> Result<(PathBuf, String), String> {
        let path = Path::new(value);
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err("Path traversal is not allowed.".into());
        }
        let candidate = self.root.join(path);
        let relative_path = match candidate.strip_prefix(&self.root) {
            Ok(path) => path,
            Err(_) => return Err("Path escapes the workspace.".into()),
        };
        if value.trim().is_empty() || secret_path(&relative_path.to_string_lossy()) {
            return Err("Secret, protected, or empty paths cannot be written.".into());
        }
        let mut cursor = self.root.clone();
        for part in relative_path.components() {
            cursor.push(part);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err("Traversal through symlinks is not allowed for writes.".into());
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
            }
        }
        let name = relative(&self.root, &candidate);
        Ok((candidate, name))
    }
    fn is_ignored(&self, path: &Path) -> bool {
        is_ignored_by(self.ignore_rules_for(path).as_ref(), path)
    }

    /// Load `.gitignore`/`.roninignore` files from the workspace root down to `target`'s
    /// directory (including `target` itself when it is a directory), parent before child.
    /// Only this ancestor chain can affect `target` or its direct children, so the rest of the
    /// workspace is never walked. Symlinked ignore files are skipped, as the old walker did.
    fn ignore_rules_for(&self, target: &Path) -> Option<Gitignore> {
        let deepest = if target.is_dir() {
            target
        } else {
            match target.parent() {
                Some(parent) => parent,
                None => &self.root,
            }
        };
        let below_root = match deepest.strip_prefix(&self.root) {
            Ok(path) => path,
            Err(_) => Path::new(""),
        };
        let mut patterns = GitignoreBuilder::new(&self.root);
        let mut directory = self.root.clone();
        let mut add_ignore_files = |folder: &Path| {
            for file_name in [".gitignore", ".roninignore"] {
                let file = folder.join(file_name);
                if fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file()) {
                    let _ = patterns.add(&file);
                }
            }
        };
        add_ignore_files(&directory);
        for part in below_root.components() {
            directory.push(part);
            add_ignore_files(&directory);
        }
        patterns.build().ok()
    }
}

fn is_ignored_by(rules: Option<&Gitignore>, path: &Path) -> bool {
    rules.is_some_and(|rules| {
        rules
            .matched_path_or_any_parents(path, path.is_dir())
            .is_ignore()
    })
}

pub fn create_read_only_tools(cwd: impl AsRef<Path>) -> Result<Vec<DynTool>, String> {
    let policy = match WorkspacePolicy::new(cwd) {
        Ok(policy) => Arc::new(policy),
        Err(error) => return Err(error),
    };
    Ok(vec![
        Arc::new(ReadFile(policy.clone())),
        Arc::new(ListDir(policy.clone())),
        Arc::new(Glob(policy.clone())),
        Arc::new(Grep(policy)),
    ])
}
pub fn create_mutation_tools(cwd: impl AsRef<Path>) -> Result<Vec<DynTool>, String> {
    let policy = match WorkspacePolicy::new(cwd) {
        Ok(policy) => Arc::new(policy),
        Err(error) => return Err(error),
    };
    Ok(vec![
        Arc::new(Mutation::new(policy.clone(), MutationKind::Write)),
        Arc::new(Mutation::new(policy.clone(), MutationKind::Edit)),
        Arc::new(Mutation::new(policy, MutationKind::MultiEdit)),
    ])
}
pub fn create_bash_tool(cwd: impl AsRef<Path>) -> Result<DynTool, String> {
    bash_tool(cwd.as_ref(), false)
}

/// Shell for a protocol session. Child processes must never consume protocol
/// input or leave background jobs running after the command returns.
pub fn create_session_bash_tool(cwd: &Path) -> Result<DynTool, String> {
    bash_tool(cwd, true)
}

fn bash_tool(cwd: &Path, session: bool) -> Result<DynTool, String> {
    match WorkspacePolicy::new(cwd) {
        Ok(policy) => Ok(Arc::new(Bash { policy, session })),
        Err(error) => Err(error),
    }
}

/// Keep synchronous filesystem traversal and text processing off async workers.
async fn run_read(read: impl FnOnce() -> Result<String, String> + Send + 'static) -> ToolResult {
    match tokio::task::spawn_blocking(read).await {
        Ok(Ok(text)) => ToolResult::ok(text),
        Ok(Err(error)) => ToolResult::error(error),
        Err(error) => ToolResult::error(format!("Workspace read failed: {error}")),
    }
}

struct ReadFile(Arc<WorkspacePolicy>);
#[async_trait]
impl AgentTool for ReadFile {
    fn definition(&self) -> AgentToolDefinition {
        definition(
            "read_file",
            "Read a UTF-8 text file inside the workspace with one-based line offsets.",
            json!({"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","minimum":1,"default":1},"limit":{"type":"integer","minimum":1,"maximum":1000,"default":200}},"required":["path"],"additionalProperties":false}),
        )
    }
    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("read_file")
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Read
    }
    async fn execute(&self, args: &Value, _: &CancellationToken) -> ToolResult {
        let policy = self.0.clone();
        let args = args.clone();
        run_read(move || {
            let path = match string(&args, "path") {
                Ok(value) => value,
                Err(error) => return Err(error.to_string()),
            };
            let offset = match integer(&args, "offset", 1, 1, usize::MAX) {
                Ok(value) => value,
                Err(error) => return Err(error.to_string()),
            };
            let limit = match integer(&args, "limit", 200, 1, 1000) {
                Ok(value) => value,
                Err(error) => return Err(error.to_string()),
            };
            let (abs, rel) = match policy.resolve_existing(path, false) {
                Ok(value) => value,
                Err(error) => return Err(error.to_string()),
            };
            let meta = match fs::metadata(&abs) {
                Ok(value) => value,
                Err(error) => return Err(error.to_string()),
            };
            if meta.len() > MAX_FILE_BYTES {
                return Err("File exceeds the 5 MiB read limit.".into());
            }
            let bytes = match fs::read(abs) {
                Ok(value) => value,
                Err(error) => return Err(error.to_string()),
            };
            if bytes.contains(&0) {
                return Err("Binary files cannot be returned by read_file.".into());
            }
            let text = match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => return Err("File is not valid UTF-8.".into()),
            };
            if let Some(s) = detect_secret(&text) {
                return Err(format!(
                    "File content was withheld because it resembles a {s}."
                ));
            }
            let lines: Vec<_> = text.lines().collect();
            if offset > lines.len() {
                return Ok(format!(
                    "{rel} has {} line(s); offset {offset} is past EOF.",
                    lines.len()
                ));
            }
            let end = (offset - 1 + limit).min(lines.len());
            let width = end.to_string().len();
            let body = lines[offset - 1..end]
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{:>width$}: {l}", offset + i, width = width))
                .collect::<Vec<_>>()
                .join("\n");
            let more = if end < lines.len() {
                format!("\n[{} more line(s)]", lines.len() - end)
            } else {
                String::new()
            };
            Ok(truncate(format!(
                "{rel} (lines {offset}-{end} of {})\n{body}{more}",
                lines.len()
            )))
        })
        .await
    }
}

struct ListDir(Arc<WorkspacePolicy>);
#[async_trait]
impl AgentTool for ListDir {
    fn definition(&self) -> AgentToolDefinition {
        definition(
            "list_dir",
            "List one directory inside the workspace. Directories end with / and symlinks with @.",
            json!({"type":"object","properties":{"path":{"type":"string","default":"."}},"additionalProperties":false}),
        )
    }
    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("list_dir")
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Read
    }
    async fn execute(&self, args: &Value, _: &CancellationToken) -> ToolResult {
        let policy = self.0.clone();
        let args = args.clone();
        run_read(move || {
            let path = directory_arg(&args, "path");
            let (abs, rel, rules) = match policy.resolve_existing_with_rules(path, true) {
                Ok(value) => value,
                Err(error) => return Err(error.to_string()),
            };
            let mut names = Vec::new();
            let entries = match fs::read_dir(abs) {
                Ok(value) => value,
                Err(error) => return Err(error.to_string()),
            };
            for entry in entries {
                let e = match entry {
                    Ok(value) => value,
                    Err(error) => return Err(error.to_string()),
                };
                let p = e.path();
                if secret_path(&relative(policy.root(), &p)) || is_ignored_by(rules.as_ref(), &p) {
                    continue;
                }
                let ft = match e.file_type() {
                    Ok(value) => value,
                    Err(error) => return Err(error.to_string()),
                };
                let suffix = if ft.is_dir() {
                    "/"
                } else if ft.is_symlink() {
                    "@"
                } else {
                    ""
                };
                names.push(format!("{}{}", e.file_name().to_string_lossy(), suffix));
            }
            names.sort();
            Ok(truncate(format!(
                "{}\n{}",
                if rel.is_empty() { "." } else { &rel },
                names.join("\n")
            )))
        })
        .await
    }
}

struct Glob(Arc<WorkspacePolicy>);
#[async_trait]
impl AgentTool for Glob {
    fn definition(&self) -> AgentToolDefinition {
        definition(
            "glob",
            "Find workspace files whose relative paths match a glob pattern.",
            json!({"type":"object","properties":{"pattern":{"type":"string"}},"required":["pattern"],"additionalProperties":false}),
        )
    }
    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("glob")
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Read
    }
    async fn execute(&self, args: &Value, _: &CancellationToken) -> ToolResult {
        let policy = self.0.clone();
        let args = args.clone();
        run_read(move || {
            let pattern = match string(&args, "pattern") {
                Ok(v) => v,
                Err(e) => return Err(e),
            };
            let matcher = match ignore::overrides::OverrideBuilder::new(policy.root())
                .add(pattern)
                .and_then(|b| b.build())
            {
                Ok(v) => v,
                Err(e) => return Err(e.to_string()),
            };
            let mut b = WalkBuilder::new(policy.root());
            b.hidden(false)
                .add_custom_ignore_filename(".roninignore")
                .overrides(matcher);
            let mut out: Vec<_> = b
                .build()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .map(|e| relative(policy.root(), e.path()))
                .filter(|p| !secret_path(p))
                .collect();
            out.sort();
            Ok(truncate(if out.is_empty() {
                "No files matched.".into()
            } else {
                out.join("\n")
            }))
        })
        .await
    }
}

struct Grep(Arc<WorkspacePolicy>);
#[async_trait]
impl AgentTool for Grep {
    fn definition(&self) -> AgentToolDefinition {
        definition(
            "grep",
            "Search UTF-8 workspace files with a regular expression.",
            json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string","default":"."},"ignore_case":{"type":"boolean","default":false}},"required":["pattern"],"additionalProperties":false}),
        )
    }
    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("grep")
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Read
    }
    async fn execute(&self, args: &Value, cancel: &CancellationToken) -> ToolResult {
        let policy = self.0.clone();
        let args = args.clone();
        let cancel = cancel.clone();
        run_read(move || {
            let pattern = match string(&args, "pattern") {
                Ok(v) => v,
                Err(e) => return Err(e),
            };
            let source = if args.get("ignore_case").and_then(Value::as_bool) == Some(true) {
                format!("(?i){pattern}")
            } else {
                pattern.into()
            };
            let re = match Regex::new(&source) {
                Ok(v) => v,
                Err(e) => return Err(e.to_string()),
            };
            let path = directory_arg(&args, "path");
            let (abs, _) = match policy.resolve_existing(path, true) {
                Ok(v) => v,
                Err(e) => return Err(e),
            };
            let mut b = WalkBuilder::new(abs);
            b.hidden(false).add_custom_ignore_filename(".roninignore");
            let mut out = Vec::new();
            for e in b.build().filter_map(Result::ok) {
                if cancel.is_cancelled() {
                    return Err("grep aborted.".into());
                }
                if !e.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let rel = relative(policy.root(), e.path());
                if secret_path(&rel) || !e.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES) {
                    continue;
                }
                let bytes = match fs::read(e.path()) {
                    Ok(bytes) => bytes,
                    Err(_) => continue,
                };
                // Skip binaries before paying for UTF-8 validation.
                if bytes.contains(&0) {
                    continue;
                }
                if let Ok(text) = String::from_utf8(bytes) {
                    for (i, line) in text.lines().enumerate() {
                        if re.is_match(line) {
                            out.push(format!("{rel}:{}:{line}", i + 1));
                            if out.len() >= 1000 {
                                break;
                            }
                        }
                    }
                }
                if out.len() >= 1000 {
                    break;
                }
            }
            Ok(truncate(if out.is_empty() {
                "No matches found.".into()
            } else {
                out.join("\n")
            }))
        })
        .await
    }
}

#[derive(Clone, Copy)]
enum MutationKind {
    Write,
    Edit,
    MultiEdit,
}
#[derive(Clone)]
struct Mutation {
    policy: Arc<WorkspacePolicy>,
    kind: MutationKind,
}
impl Mutation {
    fn new(policy: Arc<WorkspacePolicy>, kind: MutationKind) -> Self {
        Self { policy, kind }
    }
    fn tool_name(&self) -> &'static str {
        match self.kind {
            MutationKind::Write => "write_file",
            MutationKind::Edit => "edit_file",
            MutationKind::MultiEdit => "multi_edit",
        }
    }
    /// Resolve the target and compute its new contents. The unified diff is only built when
    /// `include_diff` is set, because only the permission preview displays it.
    fn plan(
        &self,
        args: &Value,
        include_diff: bool,
    ) -> Result<(PathBuf, FileChange, Option<String>), String> {
        let path = match string(args, "path") {
            Ok(path) => path,
            Err(error) => return Err(format!("{}: {error}", self.tool_name())),
        };
        let (abs, rel) = match self.policy.resolve_write(path) {
            Ok(target) => target,
            Err(error) => return Err(format!("{}: {error}", self.tool_name())),
        };
        let before = match fs::read_to_string(&abs) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        };
        let before_text = original_text(&before);
        let after = match self.kind {
            MutationKind::Write => match args.get("content").and_then(Value::as_str) {
                Some(content) => content.to_owned(),
                None => return Err("content must be a string.".into()),
            },
            MutationKind::Edit => match replace_once(before_text, args) {
                Ok(text) => text,
                Err(error) => return Err(format!("edit_file: {error}")),
            },
            MutationKind::MultiEdit => {
                let edits = match args.get("edits").and_then(Value::as_array) {
                    Some(edits) if (1..=100).contains(&edits.len()) => edits,
                    _ => return Err("edits must contain between 1 and 100 replacements.".into()),
                };
                let mut value = before_text.to_string();
                for (index, edit) in edits.iter().enumerate() {
                    value = match replace_once(&value, edit) {
                        Ok(text) => text,
                        Err(error) => return Err(format!("Edit {}: {error}", index + 1)),
                    };
                }
                value
            }
        };
        if let Some(s) = detect_secret(&after) {
            return Err(format!(
                "Refusing to write content containing a detected {s}."
            ));
        }
        let diff = include_diff.then(|| {
            TextDiff::from_lines(before_text, &after)
                .unified_diff()
                .header(&format!("a/{rel}"), &format!("b/{rel}"))
                .to_string()
        });
        Ok((
            abs,
            FileChange {
                path: rel,
                before,
                after,
            },
            diff,
        ))
    }
}
#[async_trait]
impl AgentTool for Mutation {
    fn definition(&self) -> AgentToolDefinition {
        let props = match self.kind {
            MutationKind::Write => json!({"path":{"type":"string"},"content":{"type":"string"}}),
            MutationKind::Edit => {
                json!({"path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"}})
            }
            MutationKind::MultiEdit => json!({"path":{"type":"string"},"edits":{"type":"array"}}),
        };
        definition(
            self.tool_name(),
            "Modify a text file inside the workspace.",
            json!({"type":"object","properties":props}),
        )
    }
    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(self.tool_name())
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Edit
    }
    async fn proposed_change(&self, args: &Value) -> Option<FileChange> {
        let tool = self.clone();
        let args = args.clone();
        match tokio::task::spawn_blocking(move || tool.plan(&args, false)).await {
            Ok(Ok((_, change, _))) => Some(change),
            _ => None,
        }
    }
    async fn describe_permission(
        &self,
        args: &Value,
    ) -> Result<Option<ToolPermissionDescription>, String> {
        let tool = self.clone();
        let args = args.clone();
        // Planning reads the target file, so keep it off async workers.
        let (_, change, preview) =
            match tokio::task::spawn_blocking(move || tool.plan(&args, true)).await {
                Ok(Ok(plan)) => plan,
                Ok(Err(error)) => return Err(error),
                Err(error) => return Err(format!("Workspace read failed: {error}")),
            };
        Ok(Some(ToolPermissionDescription {
            summary: format!("{} will modify {}", self.tool_name(), change.path),
            preview,
            persistence_key: self.tool_name().into(),
            warning: None,
        }))
    }
    async fn execute(&self, args: &Value, _: &CancellationToken) -> ToolResult {
        let tool = self.clone();
        let args = args.clone();
        let applied = tokio::task::spawn_blocking(move || {
            let (path, change, _) = match tool.plan(&args, false) {
                Ok(plan) => plan,
                Err(error) => return Err(error),
            };
            if let Some(parent) = path.parent() {
                if let Err(error) = fs::create_dir_all(parent) {
                    return Err(error.to_string());
                }
            }
            match write_atomic(&path, &change.after) {
                Ok(()) => Ok(change),
                Err(error) => Err(error),
            }
        })
        .await;
        let change = match applied {
            Ok(Ok(change)) => change,
            Ok(Err(error)) => return ToolResult::error(error),
            Err(error) => return ToolResult::error(format!("Workspace write failed: {error}")),
        };
        let undo_bytes = change.before.as_ref().map_or(0, String::len) + change.after.len();
        ToolResult {
            images: vec![],
            result: format!("{} updated {}.", self.tool_name(), change.path),
            is_error: false,
            metadata: ToolResultMetadata {
                affected_paths: vec![change.path.clone()],
                file_changes: if undo_bytes <= MAX_UNDO_BYTES {
                    vec![change]
                } else {
                    vec![]
                },
                ..Default::default()
            },
        }
    }
}

/// Replace the target only after the complete contents and permissions are ready.
fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    let parent = match path.parent() {
        Some(parent) => parent,
        None => return Err("Target has no parent directory.".into()),
    };
    let mut temp = match tempfile::NamedTempFile::new_in(parent) {
        Ok(temp) => temp,
        Err(error) => return Err(error.to_string()),
    };
    if let Err(error) = temp.write_all(content.as_bytes()) {
        return Err(error.to_string());
    }
    match fs::metadata(path) {
        Ok(meta) => {
            if let Err(error) = temp.as_file().set_permissions(meta.permissions()) {
                return Err(error.to_string());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    match temp.persist(path) {
        Ok(_) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn original_text(before: &Option<String>) -> &str {
    match before {
        Some(text) => text,
        None => "",
    }
}

pub fn diff_file_changes(changes: &[crate::FileChange]) -> String {
    changes
        .iter()
        .map(|change| {
            TextDiff::from_lines(original_text(&change.before), &change.after)
                .unified_diff()
                .header(&format!("a/{}", change.path), &format!("b/{}", change.path))
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct UndoFileChangesError {
    pub message: String,
    pub restored_paths: Vec<String>,
}

impl From<String> for UndoFileChangesError {
    fn from(message: String) -> Self {
        Self {
            message,
            restored_paths: vec![],
        }
    }
}

pub fn undo_file_changes(
    cwd: impl AsRef<Path>,
    changes: &[crate::FileChange],
) -> Result<Vec<String>, UndoFileChangesError> {
    let policy = match WorkspacePolicy::new(cwd) {
        Ok(policy) => policy,
        Err(error) => return Err(error.into()),
    };
    // Validate every final state before writing. Earlier edits must form a continuous chain.
    let mut plans: Vec<(PathBuf, String, Option<&str>)> = Vec::new();
    let mut indices = std::collections::HashMap::<PathBuf, usize>::new();
    for change in changes.iter().rev() {
        let (path, relative) = match policy.validate_write_path(&change.path) {
            Ok(target) => target,
            Err(error) => return Err(error.into()),
        };
        if let Some(&index) = indices.get(&path) {
            let (_, _, before) = &mut plans[index];
            if *before != Some(change.after.as_str()) {
                return Err(format!("Cannot undo {relative}: file changed between edits.").into());
            }
            *before = change.before.as_deref();
            continue;
        }
        let current = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                return Err(format!(
                    "Cannot undo {relative}: current file could not be read: {error}"
                )
                .into())
            }
        };
        if current != change.after {
            return Err(
                format!("Cannot undo {relative} because it changed after Ronin's edit.").into(),
            );
        }
        indices.insert(path.clone(), plans.len());
        plans.push((path, relative, change.before.as_deref()));
    }
    let mut restored = Vec::with_capacity(plans.len());
    for (path, relative, before) in plans {
        let applied = match before {
            Some(content) => write_atomic(&path, content),
            None => fs::remove_file(&path).map_err(|error| error.to_string()),
        };
        if let Err(error) = applied {
            let completed = if restored.is_empty() {
                "none".to_string()
            } else {
                restored.join(", ")
            };
            return Err(UndoFileChangesError {
                message: format!(
                    "Undo stopped at {relative}: {error}. Already restored: {completed}."
                ),
                restored_paths: restored,
            });
        }
        restored.push(relative);
    }
    Ok(restored)
}

/// Drain the whole pipe to avoid backpressure, retaining one extra byte to flag truncation.
async fn read_output(mut pipe: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let count = match pipe.read(&mut chunk).await {
            Ok(0) => return Ok(output),
            Ok(count) => count,
            Err(error) => return Err(error),
        };
        let remaining = MAX_OUTPUT_BYTES + 1 - output.len();
        output.extend_from_slice(&chunk[..count.min(remaining)]);
    }
}

#[tokio::test]
async fn output_reader_discards_excess_bytes_and_reaches_eof() {
    let input = vec![b'x'; MAX_OUTPUT_BYTES * 3];
    let mut pipe = input.as_slice();
    match read_output(&mut pipe).await {
        Ok(bytes) => assert_eq!(bytes.len(), MAX_OUTPUT_BYTES + 1),
        Err(error) => panic!("failed to drain output: {error}"),
    }
    assert!(pipe.is_empty());
}

/// Terminate descendants holding pipes open, then reap the direct child.
async fn terminate_command(child: &mut tokio::process::Child, mut reason: String) -> ToolResult {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: pre_exec made the still-unreaped child leader of its own group.
        if unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) } == -1 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                reason.push_str(&format!(" Failed to kill process group: {error}."));
            }
        }
    }
    // Killing PowerShell alone would leave the programs it started running.
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = Command::new("taskkill.exe")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .output()
            .await;
    }
    // The group signal may already have terminated the child. Always wait either way.
    let killed = child.kill().await;
    if let Err(error) = child.wait().await {
        if let Err(kill_error) = killed {
            reason.push_str(&format!(" Failed to kill child: {kill_error}."));
        }
        reason.push_str(&format!(" Failed to reap child: {error}."));
    }
    ToolResult::error(reason)
}

struct Bash {
    policy: WorkspacePolicy,
    session: bool,
}

#[cfg(unix)]
struct ShellGroup(Option<u32>);

#[cfg(unix)]
impl Drop for ShellGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: setpgid isolated this command and all inherited children.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}
#[async_trait]
impl AgentTool for Bash {
    fn definition(&self) -> AgentToolDefinition {
        definition(
            "bash",
            &format!("Run a shell command. {SHELL_WARNING}"),
            json!({"type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"},"timeout_seconds":{"type":"integer","minimum":1,"maximum":120,"default":30}},"required":["command"],"additionalProperties":false}),
        )
    }
    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("bash")
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Shell
    }
    async fn describe_permission(
        &self,
        args: &Value,
    ) -> Result<Option<ToolPermissionDescription>, String> {
        let cmd = match string(args, "command") {
            Ok(command) => command,
            Err(error) => return Err(error),
        };
        let cwd = directory_arg(args, "cwd");
        if let Err(error) = self.policy.resolve_existing(cwd, true) {
            return Err(format!("Invalid working directory: {error}"));
        }
        Ok(Some(ToolPermissionDescription {
            summary: format!("Run in {cwd}: {cmd}"),
            preview: Some(format!("$ {cmd}")),
            persistence_key: normalize_command(cmd),
            warning: Some(SHELL_WARNING.into()),
        }))
    }
    async fn execute(&self, args: &Value, cancel: &CancellationToken) -> ToolResult {
        let command = match string(args, "command") {
            Ok(v) => v,
            Err(e) => return ToolResult::error(e),
        };
        if let Some(s) = detect_secret(command) {
            return ToolResult::error(format!(
                "Refusing to run a command containing a detected {s}."
            ));
        }
        let timeout = match integer(args, "timeout_seconds", 30, 1, 120) {
            Ok(v) => v,
            Err(e) => return ToolResult::error(e),
        };
        let cwd = directory_arg(args, "cwd");
        let (abs, _) = match self.policy.resolve_existing(cwd, true) {
            Ok(v) => v,
            Err(e) => return ToolResult::error(e),
        };
        #[cfg(windows)]
        let mut process = {
            let mut process = Command::new("powershell.exe");
            process.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
            process
        };
        #[cfg(not(windows))]
        let mut process = {
            let mut process = Command::new("/bin/sh");
            process.arg("-c");
            process
        };
        #[cfg(unix)]
        // SAFETY: only async-signal-safe setpgid and errno access run between fork and exec.
        unsafe {
            process.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        if cancel.is_cancelled() {
            return ToolResult::error("Command aborted.");
        }
        if self.session {
            process.stdin(std::process::Stdio::null());
        }
        let mut child = match process
            .arg(command)
            .current_dir(abs)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(v) => v,
            Err(e) => return ToolResult::error(format!("Failed to start command: {e}")),
        };
        #[cfg(unix)]
        let _group = ShellGroup(child.id().filter(|_| self.session));
        let (stdout, stderr) = match (child.stdout.take(), child.stderr.take()) {
            (Some(stdout), Some(stderr)) => (stdout, stderr),
            _ => {
                return terminate_command(&mut child, "Failed to capture command output.".into())
                    .await;
            }
        };
        let wait = async {
            // Keep the child PID reserved until descendants have closed both pipes.
            let (out, err) = match tokio::try_join!(read_output(stdout), read_output(stderr)) {
                Ok(streams) => streams,
                Err(error) => return Err(error.to_string()),
            };
            match child.wait().await {
                Ok(status) => Ok((status, out, err)),
                Err(error) => Err(error.to_string()),
            }
        };
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("Command aborted.".into()),
            _ = tokio::time::sleep(Duration::from_secs(timeout as u64)) => Err("Command timed out.".into()),
            result = wait => result,
        };
        let (status, out, err) = match outcome {
            Ok(result) => result,
            Err(error) => return terminate_command(&mut child, error).await,
        };
        let output_truncated = out.len() > MAX_OUTPUT_BYTES || err.len() > MAX_OUTPUT_BYTES;
        let out = String::from_utf8_lossy(&out[..out.len().min(MAX_OUTPUT_BYTES)]);
        let err = String::from_utf8_lossy(&err[..err.len().min(MAX_OUTPUT_BYTES)]);
        // Scan both streams in place rather than concatenating up to 2 MiB of output.
        if let Some(s) = detect_secret_in(&[&*out, &*err]) {
            return ToolResult::error(format!(
                "Command output withheld because it contained a detected {s}. Exit code: {:?}.",
                status.code()
            ));
        }
        let text = truncate(format!(
            "Command exit code {}\n\nstdout:\n{}\n\nstderr:\n{}",
            status
                .code()
                .map_or_else(|| "unknown".into(), |v| v.to_string()),
            if out.is_empty() { "(empty)" } else { &out },
            if err.is_empty() { "(empty)" } else { &err }
        ));
        ToolResult {
            images: vec![],
            result: text,
            is_error: !status.success(),
            metadata: crate::ToolResultMetadata {
                cost_micro: None,
                exit_code: status.code(),
                truncated: output_truncated,
                affected_paths: vec![],
                file_changes: vec![],
                stdout: Some(out.chars().take(24_000).collect()),
                stderr: Some(err.chars().take(24_000).collect()),
            },
        }
    }
}

pub fn normalize_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}
pub fn detect_secret(text: &str) -> Option<&'static str> {
    detect_secret_in(&[text])
}

/// Report the first secret kind found in any of `texts`, checking kinds in priority order so
/// the result matches scanning the texts as one newline-joined string.
fn detect_secret_in(texts: &[&str]) -> Option<&'static str> {
    static PRIVATE_KEY: std::sync::LazyLock<Result<Regex, regex::Error>> =
        std::sync::LazyLock::new(|| {
            Regex::new(r"(?i)-----begin (rsa |ec |openssh )?private key-----")
        });
    static API_TOKEN: std::sync::LazyLock<Result<Regex, regex::Error>> =
        std::sync::LazyLock::new(|| {
            Regex::new(r"(?i)(sk-[a-z0-9_-]{20,}|gh[opusr]_[a-z0-9]{20,}|workos_[a-z0-9_-]{20,})")
        });
    static AWS_SECRET: std::sync::LazyLock<Result<Regex, regex::Error>> =
        std::sync::LazyLock::new(|| Regex::new(r"(?i)aws_secret_access_key="));
    for (pattern, kind) in [
        (&*PRIVATE_KEY, "private key"),
        (&*API_TOKEN, "API token"),
        (&*AWS_SECRET, "AWS secret"),
    ] {
        match pattern {
            Ok(regex) if texts.iter().any(|text| regex.is_match(text)) => return Some(kind),
            Ok(_) => {}
            Err(_) => return Some("potential secret"),
        }
    }
    None
}
fn secret_path(path: &str) -> bool {
    Path::new(path).components().any(|c| {
        let s = c.as_os_str().to_string_lossy().to_ascii_lowercase();
        s == ".env"
            || s.starts_with(".env.")
            || s.ends_with(".pem")
            || s.ends_with(".key")
            || s == "id_rsa"
            || s == "id_ed25519"
            || s == "credentials"
    })
}
fn definition(name: &str, description: &str, parameters: Value) -> AgentToolDefinition {
    AgentToolDefinition {
        name: name.into(),
        description: description.into(),
        parameters,
    }
}
fn directory_arg<'a>(args: &'a Value, key: &str) -> &'a str {
    if let Some(path) = args.get(key).and_then(Value::as_str) {
        return path;
    }
    "."
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{key} must be a non-empty string."))
}
fn integer(v: &Value, key: &str, default: usize, min: usize, max: usize) -> Result<usize, String> {
    let value = match v.get(key).and_then(Value::as_u64) {
        Some(number) => number as usize,
        None => default,
    };
    if value < min || value > max {
        Err(format!("{key} must be from {min} to {max}."))
    } else {
        Ok(value)
    }
}
fn relative(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) => relative,
        Err(_) => path,
    }
    .to_string_lossy()
    .replace('\\', "/")
}
fn truncate(mut value: String) -> String {
    // A single bounded pass: `nth` stops at the first character past the limit.
    if let Some((byte_index, _)) = value.char_indices().nth(MAX_RESULT_CHARS) {
        value.truncate(byte_index);
        value.push_str("\n[result truncated]")
    }
    value
}
fn replace_once(input: &str, edit: &Value) -> Result<String, String> {
    let old = match string(edit, "old_string") {
        Ok(old) => old,
        Err(error) => return Err(format!("Invalid replacement: {error}")),
    };
    let new = match edit.get("new_string").and_then(Value::as_str) {
        Some(new) => new,
        None => return Err("new_string must be a string.".into()),
    };
    let mut matches = input.match_indices(old);
    let index = match matches.next() {
        Some((index, _)) => index,
        None => return Err("old_string must occur exactly once; found 0.".into()),
    };
    if matches.next().is_some() {
        let count = 2 + matches.count();
        return Err(format!(
            "old_string must occur exactly once; found {count}."
        ));
    }
    let mut output = String::with_capacity(input.len() - old.len() + new.len());
    output.push_str(&input[..index]);
    output.push_str(new);
    output.push_str(&input[index + old.len()..]);
    Ok(output)
}
