//! Workspace extensions shared across turns.
use crate::{
    agents::AgentCatalog,
    config::RoninConfig,
    hooks::HookRunner,
    mcp::{load_server_specs, McpManager, McpServerSpec},
    skills::SkillCatalog,
    trust::TrustStore,
};
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// Trusted workspace integrations and discovery diagnostics.
pub struct Extensions {
    pub mcp: McpManager,
    pub hooks: HookRunner,
    pub skills: SkillCatalog,
    pub agents: AgentCatalog,
    pub warnings: Vec<String>,
}
impl Extensions {
    /// Load local catalogs and start trusted servers concurrently.
    pub async fn load(
        cwd: &Path,
        home: &Path,
        config: &RoninConfig,
        client_mcp_servers: Vec<McpServerSpec>,
        cancel: CancellationToken,
    ) -> Self {
        let trust = TrustStore::new(home);
        let (mut servers, mut warnings) = load_server_specs(cwd, home);
        servers.extend(client_mcp_servers);
        let (hooks, notes) = HookRunner::load(
            cwd,
            home,
            &trust,
            config.endpoints.api_key_env_names().to_vec(),
        );
        warnings.extend(notes);
        let (skills, notes) = SkillCatalog::load(cwd, home);
        warnings.extend(notes);
        let (agents, notes) = AgentCatalog::load(cwd, home);
        warnings.extend(notes);
        let mcp = McpManager::start(servers, &trust, cwd, cancel).await;
        warnings.extend_from_slice(mcp.warnings());
        Self {
            mcp,
            hooks,
            skills,
            agents,
            warnings,
        }
    }
    /// Whether anything beyond the built-in agent is configured.
    pub fn has_configured_entries(&self) -> bool {
        !self.mcp.status().is_empty()
            || !self.hooks.is_empty()
            || self.skills.list().next().is_some()
            || self.agents.list().nth(1).is_some()
    }

    /// Stop all server connections and subprocesses.
    pub async fn shutdown(&self) {
        self.mcp.shutdown().await
    }
}
