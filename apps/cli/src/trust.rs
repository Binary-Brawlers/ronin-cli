//! Workspace approvals bind a canonical directory to an exact definition.
use crate::storage::{atomic_json, secure_dir};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// Separate approval domains for project-defined code.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TrustKind {
    McpServer,
    Hook,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    workspace: PathBuf,
    kind: TrustKind,
    digest: [u8; 32],
}

fn approval(workspace: &Path, kind: TrustKind, definition: &Value) -> Result<Approval, String> {
    let mut canonical = definition.clone();
    canonical.sort_all_objects();
    workspace
        .canonicalize()
        .map(|workspace| Approval {
            workspace,
            kind,
            digest: Sha256::digest(canonical.to_string()).into(),
        })
        .map_err(|error| error.to_string())
}

/// Per-user trust store. Reads observe revocations from other processes.
pub struct TrustStore {
    directory: PathBuf,
}

impl TrustStore {
    /// Select the store under the user's home directory.
    pub fn new(home: &Path) -> Self {
        Self {
            directory: home.join(".ronin"),
        }
    }

    fn read(&self) -> Result<BTreeSet<Approval>, String> {
        match fs::read(self.directory.join("trust.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "Malformed trust.json".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Fail closed on missing workspaces, malformed stores or I/O errors.
    pub fn is_trusted(&self, workspace: &Path, kind: TrustKind, definition: &Value) -> bool {
        match approval(workspace, kind, definition) {
            Ok(entry) => self.read().is_ok_and(|entries| entries.contains(&entry)),
            Err(_) => false,
        }
    }

    /// Approve the complete named definition before environment expansion.
    /// Returns an error if the workspace or store cannot be accessed or saved.
    pub fn trust(
        &self,
        workspace: &Path,
        kind: TrustKind,
        definition: &Value,
    ) -> Result<(), String> {
        let entry = match approval(workspace, kind, definition) {
            Ok(entry) => entry,
            Err(error) => return Err(error),
        };
        self.update(|entries| {
            entries.insert(entry);
        })
    }

    /// Remove all approvals for this workspace, returning their count or a store/path error.
    pub fn revoke_workspace(&self, workspace: &Path) -> Result<usize, String> {
        let path = match workspace.canonicalize() {
            Ok(path) => path,
            Err(error) => return Err(error.to_string()),
        };
        self.update(|entries| {
            let before = entries.len();
            entries.retain(|entry| entry.workspace != path);
            before - entries.len()
        })
    }

    fn update<T>(&self, change: impl FnOnce(&mut BTreeSet<Approval>) -> T) -> Result<T, String> {
        if let Err(error) = secure_dir(&self.directory) {
            return Err(error.to_string());
        }
        let lock = match fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(self.directory.join("trust.lock"))
        {
            Ok(file) => file,
            Err(error) => return Err(error.to_string()),
        };
        if let Err(error) = lock.lock_exclusive() {
            return Err(error.to_string());
        }
        let mut entries = match self.read() {
            Ok(entries) => entries,
            Err(error) => return Err(error),
        };
        let result = change(&mut entries);
        atomic_json(&self.directory.join("trust.json"), &entries)
            .map(|()| result)
            .map_err(|error| error.to_string())
    }
}

#[test]
fn trust_binds_definition_kind_and_workspace() {
    let Ok(home) = tempfile::tempdir() else {
        panic!("tempdir")
    };
    let store = TrustStore::new(home.path());
    let path = home.path();
    let definition = serde_json::json!({"name":"sample","args":["one"]});
    let kind = TrustKind::McpServer;
    assert!(store.trust(path, kind, &definition).is_ok());
    assert!(store.is_trusted(&path.join("."), kind, &definition));
    assert!(!store.is_trusted(&path.join(".ronin"), kind, &definition));
    assert!(!store.is_trusted(path, TrustKind::Hook, &definition));
    assert!(!store.is_trusted(
        path,
        kind,
        &serde_json::json!({"name":"sample","args":["two"]})
    ));
    assert_eq!(store.revoke_workspace(path), Ok(1));
    assert!(!store.is_trusted(path, kind, &definition));
    assert!(store.trust(path, kind, &definition).is_ok());
    assert!(fs::write(path.join(".ronin/trust.json"), "[").is_ok());
    assert!(!store.is_trusted(path, kind, &definition));
    assert!(store.trust(path, kind, &definition).is_err());
}
