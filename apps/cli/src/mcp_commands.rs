//! Manage MCP configuration without starting servers during inspection or approval.
use crate::{
    mcp::{
        load_server_specs, valid_name, valid_url, McpManager, McpServerSpec, McpServerState,
        McpSource, McpTransport,
    },
    storage::secure_dir,
    trust::{TrustKind, TrustStore},
};
use clap::Subcommand;
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
};
use tokio_util::sync::CancellationToken;
use toml_edit::{value, Array, DocumentMut, InlineTable, Item, Table};

/// MCP configuration and connection commands.
#[derive(Subcommand)]
pub enum McpCommands {
    /// Show configured servers without connecting.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add an HTTP URL or a stdio command after --.
    Add {
        name: String,
        #[arg(long)]
        project: bool,
        #[arg(long, value_name = "KEY=VALUE")]
        env: Vec<String>,
        #[arg(long, value_name = "KEY=VALUE")]
        header: Vec<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(last = true, num_args = 1..)]
        command: Vec<String>,
    },
    /// Remove a server from the selected scope.
    Remove {
        name: String,
        #[arg(long)]
        project: bool,
    },
    /// Connect to one server and list its tools.
    Test { name: String },
    /// Approve one or all project MCP definitions.
    Trust {
        name: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Revoke all workspace approvals, including hooks.
    Untrust,
}

fn settings(values: Vec<String>, headers: bool) -> Result<InlineTable, String> {
    let mut table = InlineTable::new();
    for pair in values {
        let Some((key, value)) = pair.split_once('=') else {
            return Err("Use KEY=VALUE".into());
        };
        if key.is_empty() || key.chars().any(char::is_control) || table.contains_key(key) {
            return Err("Invalid or duplicate setting name".into());
        }
        if headers
            && (reqwest::header::HeaderName::from_bytes(key.as_bytes()).is_err()
                || reqwest::header::HeaderValue::from_str(value).is_err())
        {
            return Err("Invalid HTTP header".into());
        }
        let upper = key.to_ascii_uppercase();
        if !value.is_empty()
            && !value.contains("${")
            && (value.len() >= 24
                || ["TOKEN", "AUTH", "SECRET", "KEY", "PASSWORD", "COOKIE"]
                    .iter()
                    .any(|word| upper.contains(word)))
        {
            eprintln!(
                "Warning: {key} looks like a literal secret. Use a ${{VAR}} reference instead."
            );
        }
        table.insert(key, value.into());
    }
    Ok(table)
}

fn new_entry(
    url: Option<String>,
    command: Vec<String>,
    env: Vec<String>,
    headers: Vec<String>,
) -> Result<Table, String> {
    let mut entry = Table::new();
    let (key, settings) = if let Some(url) = url {
        if !command.is_empty() || !env.is_empty() || !valid_url(&url) {
            return Err(
                "Use --url with an HTTP(S) URL without credentials and optional --header".into(),
            );
        }
        entry["url"] = value(url);
        ("headers", settings(headers, true))
    } else {
        let Some((program, args)) = command.split_first() else {
            return Err("Specify --url or -- COMMAND [ARGS]".into());
        };
        if program.trim().is_empty() || !headers.is_empty() {
            return Err("Use -- COMMAND [ARGS] with optional --env".into());
        }
        entry["command"] = value(program.clone());
        if !args.is_empty() {
            entry["args"] = value(args.iter().map(String::as_str).collect::<Array>())
        }
        ("env", settings(env, false))
    };
    match settings {
        Err(error) => return Err(error),
        Ok(table) if !table.is_empty() => entry[key] = value(table),
        Ok(_) => {}
    }
    Ok(entry)
}

fn edit(
    cwd: &Path,
    home: &Path,
    project: bool,
    name: &str,
    entry: Option<Table>,
) -> Result<(), String> {
    if !valid_name(name) {
        return Err("Use 1–32 ASCII letters, digits, _ or - for the server name".into());
    }
    let path = if project {
        cwd.join("ronin.toml")
    } else {
        home.join(".ronin/config.toml")
    };
    let Some(parent) = path.parent() else {
        return Err("Missing config directory".into());
    };
    let mut document = match fs::read_to_string(&path) {
        Ok(raw) => match raw.parse::<DocumentMut>() {
            Ok(document) => document,
            Err(_) => return Err(format!("Invalid TOML in {}", path.display())),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => DocumentMut::new(),
        Err(error) => return Err(error.to_string()),
    };
    let Some(servers) = document
        .entry("mcp_servers")
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
    else {
        return Err("mcp_servers must be a table".into());
    };
    if let Some(entry) = entry {
        if servers.contains_key(name) {
            return Err(format!("MCP server {name} already exists"));
        }
        servers.insert(name, Item::Table(entry));
        // Do not write a credential header that would prevent the CLI from loading.
        let Ok(config) = toml::from_str::<toml::Value>(&document.to_string()) else {
            return Err("Invalid MCP configuration".into());
        };
        if crate::endpoints::contains_secret(&config) {
            return Err("Literal credential headers are forbidden. Use a ${VAR} reference.".into());
        }
    } else if servers.remove(name).is_none() {
        return Err(format!("No MCP server {name} in this scope"));
    }
    if !project {
        if let Err(error) = secure_dir(parent) {
            return Err(error.to_string());
        }
    }
    let mut temp = match tempfile::NamedTempFile::new_in(parent) {
        Ok(file) => file,
        Err(error) => return Err(error.to_string()),
    };
    #[cfg(unix)]
    if project {
        use std::os::unix::fs::PermissionsExt;
        let permissions = match fs::metadata(&path) {
            Ok(metadata) => metadata.permissions(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::Permissions::from_mode(0o644)
            }
            Err(error) => return Err(error.to_string()),
        };
        if let Err(error) = temp.as_file().set_permissions(permissions) {
            return Err(error.to_string());
        }
    }
    if let Err(error) = temp
        .write_all(document.to_string().as_bytes())
        .and_then(|()| temp.as_file().sync_all())
    {
        return Err(error.to_string());
    }
    temp.persist(path)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn preview(spec: &McpServerSpec) -> String {
    match &spec.transport {
        McpTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => format!(
            "Command and arguments: {}\nWorking directory: {}\nEnvironment: {}",
            serde_json::json!(std::iter::once(command).chain(args).collect::<Vec<_>>()),
            serde_json::json!(cwd),
            serde_json::json!(env)
        ),
        McpTransport::Http { url, headers } => format!(
            "URL: {}\nHeaders: {}",
            serde_json::json!(url),
            serde_json::json!(headers)
        ),
    }
}

#[test]
fn mcp_preview_shows_literal_settings() {
    let spec = McpServerSpec::client(
        "sample".into(),
        McpTransport::Http {
            url: "https://example.invalid".into(),
            headers: [("X-Test".into(), "line\n${VALUE}".into())].into(),
        },
    );
    assert!(preview(&spec).contains(r#""X-Test":"line\n${VALUE}""#));
}

fn approve(
    specs: &[McpServerSpec],
    name: Option<String>,
    yes: bool,
    store: &TrustStore,
    cwd: &Path,
) -> Result<(), String> {
    let selected: Vec<_> = specs
        .iter()
        .filter(|s| s.source == McpSource::Project && name.as_ref().is_none_or(|n| n == &s.name))
        .collect();
    if selected.is_empty() {
        return Err("No matching project MCP server".into());
    }
    for spec in &selected {
        println!("Project MCP server {}\n{}", spec.name, preview(spec))
    }
    if !yes {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err("Use --yes to approve without a terminal".into());
        }
        print!("Trust these project definitions [y/N] ");
        if let Err(error) = io::stdout().flush() {
            return Err(error.to_string());
        }
        let mut answer = String::new();
        if let Err(error) = io::stdin().read_line(&mut answer) {
            return Err(error.to_string());
        }
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err("Approval cancelled".into());
        }
    }
    for spec in selected {
        if let Err(error) = store.trust(cwd, TrustKind::McpServer, spec.definition()) {
            return Err(error);
        }
        println!("Trusted {}", spec.name);
    }
    Ok(())
}

/// Run one MCP command, returning validation, trust, connection or I/O errors.
pub async fn run_mcp_command(command: McpCommands, cwd: &Path, home: &Path) -> Result<(), String> {
    let store = TrustStore::new(home);
    let command = match command {
        McpCommands::Add {
            name,
            project,
            env,
            header,
            url,
            command,
        } => {
            return match new_entry(url, command, env, header) {
                Ok(entry) => edit(cwd, home, project, &name, Some(entry)),
                Err(error) => Err(error),
            }
        }
        McpCommands::Remove { name, project } => return edit(cwd, home, project, &name, None),
        McpCommands::Untrust => {
            return store
                .revoke_workspace(cwd)
                .map(|count| println!("Revoked {count} workspace approvals"))
        }
        other => other,
    };
    let (specs, warnings) = load_server_specs(cwd, home);
    for warning in warnings {
        eprintln!("{warning}")
    }
    match command {
        McpCommands::List { json } => {
            let mut rows = Vec::new();
            for spec in specs {
                let trusted = spec.source != McpSource::Project
                    || store.is_trusted(cwd, TrustKind::McpServer, spec.definition());
                if json {
                    rows.push(serde_json::json!({"name":spec.name,"source":spec.source,"enabled":spec.enabled,"trusted":trusted}))
                } else {
                    println!(
                        "{}  {}  enabled={}  trusted={trusted}",
                        spec.name,
                        serde_json::json!(spec.source),
                        spec.enabled
                    )
                }
            }
            if json {
                println!("{}", serde_json::json!(rows))
            }
            Ok(())
        }
        McpCommands::Trust { name, yes } => approve(&specs, name, yes, &store, cwd),
        McpCommands::Test { name } => {
            let Some(spec) = specs.into_iter().find(|s| s.name == name) else {
                return Err("Unknown MCP server".into());
            };
            let manager =
                McpManager::start(vec![spec], &store, cwd, CancellationToken::new()).await;
            let result = match manager.status().pop().map(|status| status.state) {
                Some(McpServerState::Ready) => {
                    let tools = manager.tools();
                    println!("{} tools", tools.len());
                    for tool in tools {
                        println!("{}", tool.name())
                    }
                    Ok(())
                }
                Some(McpServerState::Untrusted) => Err(format!(
                    "Run ronin mcp trust {name} before testing this project server"
                )),
                Some(McpServerState::Failed(error)) => Err(error),
                _ => Err("MCP server disabled or stopped".into()),
            };
            manager.shutdown().await;
            result
        }
        _ => unreachable!(),
    }
}
