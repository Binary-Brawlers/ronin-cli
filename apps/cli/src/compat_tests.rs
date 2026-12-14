#[cfg(test)]
mod tests {
    use crate::{config::load_config, storage::*};
    use ronin_agent_core::AgentMessage;
    use tempfile::{tempdir, TempDir};

    fn temp_dir() -> TempDir {
        match tempdir() {
            Ok(dir) => dir,
            Err(error) => panic!("tempdir: {error}"),
        }
    }

    fn write_file(path: &std::path::Path, contents: &str) {
        if let Err(error) = std::fs::write(path, contents) {
            panic!("write {}: {error}", path.display());
        }
    }

    #[test]
    fn config_layers_global_then_project() {
        let home = temp_dir();
        let cwd = temp_dir();
        if let Err(error) = std::fs::create_dir(home.path().join(".ronin")) {
            panic!("create .ronin: {error}");
        }
        write_file(
            &home.path().join(".ronin/config.toml"),
            "api_url='https://global.example'\nmax_rounds=10\n",
        );
        write_file(&cwd.path().join("ronin.toml"), "max_rounds=20\n");
        let value = match load_config(cwd.path(), home.path()) {
            Ok(value) => value,
            Err(error) => panic!("load_config: {error}"),
        };
        assert_eq!(value.api_url, "https://global.example");
        assert_eq!(value.max_rounds, 20);
    }

    #[test]
    fn reads_v1_session_and_writes_v2() {
        let home = temp_dir();
        let store = SessionStore::new(home.path());
        let session = match store.create(home.path(), "model", vec![AgentMessage::user("hello")]) {
            Ok(session) => session,
            Err(error) => panic!("create session: {error}"),
        };
        let path = home
            .path()
            .join(".ronin/sessions")
            .join(format!("{}.json", session.id));
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) => panic!("read session: {error}"),
        };
        let mut value: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => panic!("parse session: {error}"),
        };
        value["version"] = 1.into();
        match value.as_object_mut() {
            Some(object) => {
                object.remove("compactionCount");
                object.remove("modelHistory");
            }
            None => panic!("session record is not a JSON object"),
        }
        match serde_json::to_string(&value) {
            Ok(serialized) => write_file(&path, &serialized),
            Err(error) => panic!("serialize session: {error}"),
        }
        let session = match store.load(&session.id) {
            Ok(session) => session,
            Err(error) => panic!("load session: {error}"),
        };
        assert_eq!(session.version, 3);
        assert_eq!(session.model_history, vec!["model"]);
    }
}
