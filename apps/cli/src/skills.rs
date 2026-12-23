//! Discover skill summaries and read their instructions and resources on demand.
use crate::frontmatter::{discover, parse_skill, read_text};
use async_trait::async_trait;
use ronin_agent_core::{AgentTool, AgentToolDefinition, AgentToolKind, DynTool, ToolResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    name: String,
    description: String,
}

struct Skill {
    description: String,
    folder: PathBuf,
}

/// Skill metadata only. The body is never cached in the system prompt.
#[derive(Clone, Default)]
pub struct SkillCatalog(Arc<BTreeMap<String, Skill>>);

fn instructions(folder: &Path) -> Result<(Summary, String), String> {
    let text = match read_text(folder, Path::new("SKILL.md")) {
        Ok(text) => text,
        Err(e) => return Err(e),
    };
    let (fields, body) = match parse_skill(&text) {
        Ok(value) => value,
        Err(e) => return Err(e),
    };
    match serde_json::from_value::<Summary>(fields) {
        Ok(summary)
            if !summary.name.contains(['/', '\\'])
                && !summary.name.contains(char::is_whitespace) =>
        {
            Ok((summary, body))
        }
        Ok(_) => Err("invalid skill name".into()),
        Err(e) => Err(e.to_string()),
    }
}

impl SkillCatalog {
    /// Load valid user and project skills, with diagnostics for skipped entries.
    pub fn load(cwd: &Path, home: &Path) -> (Self, Vec<String>) {
        let mut skills = BTreeMap::new();
        let warnings = discover(cwd, home, "skills", |_, path| {
            if path.is_symlink() {
                return Err("symlinked skill directory refused".into());
            }
            if !path.is_dir() {
                return Ok(());
            }
            let (summary, _) = match instructions(path) {
                Ok(value) => value,
                Err(e) => return Err(e),
            };
            skills.insert(
                summary.name,
                Skill {
                    description: summary.description,
                    folder: path.to_owned(),
                },
            );
            Ok(())
        });
        (Self(Arc::new(skills)), warnings)
    }

    /// All names and descriptions in name order.
    pub fn list(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, skill)| (name.as_str(), skill.description.as_str()))
    }

    /// Bounded catalog for the model, omitted when no skills were found.
    pub fn prompt_section(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let mut section = String::from("Available skills (use load_skill for instructions):");
        for (name, description) in self.list().take(100) {
            section.push_str("\n- ");
            section.extend(
                name.chars()
                    .chain([':', ' '])
                    .chain(description.chars())
                    .take(500),
            );
        }
        Some(section)
    }

    /// A read-only loader, omitted for an empty catalog.
    pub fn tool(&self) -> Option<DynTool> {
        if self.0.is_empty() {
            None
        } else {
            Some(Arc::new(self.clone()))
        }
    }

    fn read(&self, name: &str, file: Option<&str>) -> Result<String, String> {
        let Some(skill) = self.0.get(name) else {
            return Err(format!("Unknown skill: {name}"));
        };
        let mut text = if let Some(file) = file {
            match read_text(&skill.folder, Path::new(file)) {
                Ok(text) => text,
                Err(e) => return Err(e),
            }
        } else {
            match instructions(&skill.folder) {
                Ok((summary, body)) if summary.name == name => body,
                Ok(_) => return Err("Skill name changed since discovery".into()),
                Err(e) => return Err(e),
            }
        };
        if let Some((end, _)) = text.char_indices().nth(30_000) {
            text.truncate(end);
            text.push_str("\n[result truncated]");
        }
        Ok(text)
    }

    /// Expand a slash command, failing if the named skill cannot be read safely.
    pub fn expand(&self, name: &str, arguments: &str) -> Result<String, String> {
        self.read(name, None).map(|mut body| {
            if !arguments.is_empty() {
                body.push_str("\n\nArguments: ");
                body.push_str(arguments);
            }
            body
        })
    }
}

#[async_trait]
impl AgentTool for SkillCatalog {
    fn definition(&self) -> AgentToolDefinition {
        AgentToolDefinition {
            name: "load_skill".into(),
            description:
                "Load a skill's instructions or read a relative text file in its directory.".into(),
            parameters: json!({"type":"object","properties":{"name":{"type":"string"},"file":{"type":"string"}},"required":["name"],"additionalProperties":false}),
        }
    }
    fn kind(&self) -> AgentToolKind {
        AgentToolKind::Read
    }
    async fn execute(&self, args: &Value, cancel: &CancellationToken) -> ToolResult {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            name: String,
            file: Option<String>,
        }
        let input = match serde_json::from_value::<Input>(args.clone()) {
            Ok(input) => input,
            Err(e) => return ToolResult::error(e.to_string()),
        };
        if cancel.is_cancelled() {
            return ToolResult::error("Cancelled");
        }
        let catalog = self.clone();
        match tokio::task::spawn_blocking(move || catalog.read(&input.name, input.file.as_deref()))
            .await
        {
            Ok(Ok(text)) => ToolResult::ok(text),
            Ok(Err(e)) => ToolResult::error(e),
            Err(e) => ToolResult::error(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn prompt_bounds_count_and_unicode_characters() {
        let mut entries = BTreeMap::new();
        for index in 0..101 {
            entries.insert(
                format!("skill{index:03}"),
                Skill {
                    description: "é".repeat(600),
                    folder: PathBuf::new(),
                },
            );
        }
        let catalog = SkillCatalog(Arc::new(entries));
        let Some(section) = catalog.prompt_section() else {
            panic!("missing section")
        };
        assert_eq!(section.lines().skip(1).count(), 100);
        assert!(section
            .lines()
            .skip(1)
            .all(|line| line.chars().count() == 502));
        assert!(!section.contains("skill100"));
    }

    #[tokio::test]
    async fn scoped_on_demand_reads() {
        let (Ok(home), Ok(cwd)) = (tempfile::tempdir(), tempfile::tempdir()) else {
            panic!("tempdir")
        };
        let empty = SkillCatalog::load(cwd.path(), home.path()).0;
        assert!(empty.prompt_section().is_none() && empty.tool().is_none());
        for (root, body) in [(home.path(), "user"), (cwd.path(), "project")] {
            let folder = root.join(".ronin/skills/demo");
            assert!(fs::create_dir_all(&folder).is_ok());
            assert!(fs::write(
                folder.join("SKILL.md"),
                format!("---\nname: demo\nlicense: MIT\nallowed-tools: [read]\nmetadata:\n  nested:\n    name: ignored\ndescription: summary\n---\n{body}")
            )
            .is_ok());
        }
        let folder = cwd.path().join(".ronin/skills/demo");
        assert!(fs::create_dir(folder.join("../broken")).is_ok());
        let (catalog, warnings) = SkillCatalog::load(cwd.path(), home.path());
        assert_eq!(warnings.len(), 1);
        assert!(catalog
            .prompt_section()
            .is_some_and(|s| s.contains("demo: summary") && !s.contains("project")));
        assert_eq!(
            catalog.expand("demo", "args"),
            Ok("project\n\nArguments: args".into())
        );
        let Some(tool) = catalog.tool() else {
            panic!("missing tool")
        };
        assert_eq!(tool.kind(), AgentToolKind::Read);
        assert!(fs::write(
            folder.join("SKILL.md"),
            "---\nname: demo\ndescription: summary\n---\nchanged"
        )
        .is_ok());
        let cancel = CancellationToken::new();
        assert_eq!(
            tool.execute(&json!({"name":"demo"}), &cancel).await.result,
            "changed"
        );
        for (file, content) in [
            ("note", "hello"),
            ("../outside", "outside"),
            ("binary", "a\0b"),
            ("secret", "-----BEGIN PRIVATE KEY-----"),
            (".env", "value"),
        ] {
            assert!(fs::write(folder.join(file), content).is_ok());
        }
        assert_eq!(catalog.read("demo", Some("note")), Ok("hello".into()));
        #[cfg(unix)]
        assert!(std::os::unix::fs::symlink("../outside", folder.join("link")).is_ok());
        for file in [
            "../outside",
            "/absolute",
            "binary",
            "secret",
            ".env",
            "link",
        ] {
            assert!(
                tool.execute(&json!({"name":"demo","file":file}), &cancel)
                    .await
                    .is_error
            );
        }
        assert!(fs::write(folder.join("large"), vec![b'x'; 5 * 1024 * 1024 + 1]).is_ok());
        assert!(catalog.read("demo", Some("large")).is_err());
    }
}
