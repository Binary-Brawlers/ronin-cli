use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::sleep;

#[path = "../tests/support/mcp.rs"]
mod fixture;
use fixture::{checked, initialize, rpc, tool};
const HELPER: &str = "mcp::tests::fixture::mcp_stdio_helper";

async fn wait_for(condition: impl Fn() -> bool) {
    for _ in 0..100 {
        if condition() {
            return;
        }
        sleep(Duration::from_millis(15)).await;
    }
    panic!("condition timed out")
}

fn fixture(path: &Path, mode: &str) -> String {
    format!("[mcp_servers.sample]\ncommand={}\nargs=[\"--exact\",\"{HELPER}\",\"--nocapture\",\"--quiet\"]\nstartup_timeout_seconds=5\ntool_timeout_seconds=1\n[mcp_servers.sample.env]\nRONIN_MCP_FIXTURE=\"{mode}\"\nHOME={}\nEXAMPLE_VALUE=\"fixture-value\"\n",json!(checked(std::env::current_exe())),json!(path))
}

#[tokio::test]
async fn mcp_stdio_trust_discovery_calls_and_shutdown() {
    let dir = checked(tempfile::tempdir());
    let path = dir.path();
    let store = TrustStore::new(path);
    let config = fixture(path, "server");
    checked(fs::write(path.join("ronin.toml"), &config));
    let (specs, warnings) = load_server_specs(path, path);
    assert!(warnings.is_empty(), "{}", warnings.join(", "));
    let manager = McpManager::start(specs.clone(), &store, path, CancellationToken::new()).await;
    assert_eq!(manager.status()[0].state, McpServerState::Untrusted);
    assert!(!path.join("started").exists());
    checked(store.trust(path, TrustKind::McpServer, specs[0].definition()));
    checked(fs::write(
        path.join("ronin.toml"),
        format!("{config}EXTRA=\"changed\"\n"),
    ));
    let changed = load_server_specs(path, path).0;
    assert!(!store.is_trusted(path, TrustKind::McpServer, changed[0].definition()));
    let manager = McpManager::start(specs, &store, path, CancellationToken::new()).await;
    let tools = manager.tools();
    assert_eq!(tools.len(), 4, "{}", manager.warnings().join(", "));
    let roots = path.join("roots");
    let expected = json!([{"uri":checked(reqwest::Url::from_directory_path(path).map_err(|()|"invalid workspace")).as_str()}]).to_string();
    wait_for(|| fs::read_to_string(&roots).is_ok_and(|value| value == expected)).await;
    let names: BTreeSet<_> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names.len(), 4);
    assert!(names
        .iter()
        .all(|name| name.starts_with("mcp__sample__") && name.len() <= 64 && !name.contains('.')));
    let Some(echo) = tools.iter().find(|t| t.name() == "mcp__sample__echo") else {
        panic!("missing echo")
    };
    assert_eq!(echo.kind(), AgentToolKind::External);
    let Some(permission) = checked(echo.describe_permission(&json!({"a":1})).await) else {
        panic!("missing permission")
    };
    assert_eq!(permission.persistence_key, echo.name());
    let token = CancellationToken::new();
    let result = echo.execute(&json!({}), &token).await;
    assert_eq!(result.result, "ok");
    assert_eq!(result.images[0].data, "AQID");
    assert!(
        echo.execute(&json!({"mode":"error"}), &token)
            .await
            .is_error
    );
    let error = echo.execute(&json!({"mode":"rpc_error"}), &token).await;
    assert!(error.is_error && error.result.starts_with("invalid argument x [redacted]"));
    assert_eq!(error.result.len(), 4096);
    let hang = json!({"mode":"hang"});
    let cancel = CancellationToken::new();
    let (cancelled, ()) = tokio::join!(echo.execute(&hang, &cancel), async {
        wait_for(|| path.join("waiting").exists()).await;
        cancel.cancel()
    });
    assert!(cancelled.result.contains("cancelled"));
    wait_for(|| path.join("cancelled").exists()).await;
    assert!(echo
        .execute(&hang, &token)
        .await
        .result
        .contains("timed out"));
    assert!(
        !echo
            .execute(&json!({"mode":"change"}), &token)
            .await
            .is_error
    );
    wait_for(|| manager.tools().len() == 1).await;
    assert_eq!(manager.tools()[0].name(), "mcp__sample__new");
    assert_eq!(tools.len(), 4);
    manager.shutdown().await;
    assert!(path.join("eof").exists());
    #[cfg(unix)]
    for marker in ["started", "descendant"] {
        let pid = checked(checked(fs::read_to_string(path.join(marker))).parse::<i32>());
        // SAFETY: signal zero checks process existence without sending a signal.
        wait_for(|| unsafe { libc::kill(pid, 0) } != 0).await;
    }
}

#[tokio::test]
async fn mcp_scope_precedence_and_secret_redaction() {
    let dir = checked(tempfile::tempdir());
    let path = dir.path();
    checked(fs::create_dir(path.join(".ronin")));
    checked(fs::write(
        path.join(".ronin/config.toml"),
        fixture(path, "fail"),
    ));
    checked(fs::write(path.join("ronin.toml"),"[mcp_servers.sample]\ncommand='unused'\n[mcp_servers.other]\ncommand='unused'\nargs=['${RONIN_MCP_UNSET_FIXTURE}']"));
    let (specs, warnings) = load_server_specs(path, path);
    assert_eq!(warnings.len(), 1);
    let manager = McpManager::start(
        specs,
        &TrustStore::new(path),
        path,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(manager.status()[0].state, McpServerState::Untrusted);
    let messages = manager.warnings().join(" ");
    assert!(!messages.contains("fixture-value") && !messages.contains("RONIN_MCP_UNSET_FIXTURE"));
    assert!(messages.contains("[redacted]"), "{messages}");
}

#[test]
fn mcp_bounds_and_content() {
    let response = checked(serde_json::from_value(json!({"content":[
        {"type":"image","mimeType":"image/svg+xml","data":"AQID"},
        {"type":"audio","mimeType":"audio/wav","data":"AQID"},
        {"type":"resource_link","uri":"file:///example","name":"example"}
    ],"structuredContent":{"answer":42}})));
    let result = convert_result(response, &Diagnostics::default());
    assert!(result.images.is_empty());
    for part in ["Unsupported image", "Audio", "example", "42"] {
        assert!(result.result.contains(part))
    }
    let response = checked(serde_json::from_value(
        json!({"content":[{"type":"resource","resource":{"uri":"file:///example","text":"é".repeat(30001)}}]}),
    ));
    let result = convert_result(response, &Diagnostics::default());
    assert_eq!(result.result.chars().count(), 30000);
    assert!(result.metadata.truncated);
}

async fn serve_http(listener: tokio::net::TcpListener) {
    loop {
        let (socket, _) = checked(listener.accept().await);
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            if checked(reader.read_line(&mut headers).await) == 0 {
                return;
            }
        }
        let headers = headers.to_ascii_lowercase();
        if !headers.starts_with("post ") {
            let _=reader.get_mut().write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            continue;
        }
        assert!(headers.contains("x-example: fixture"));
        let Some(length) = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
        else {
            panic!("missing length")
        };
        let mut body = vec![0; checked(length.parse::<usize>())];
        checked(reader.read_exact(&mut body).await);
        let request: Value = checked(serde_json::from_slice(&body));
        let method = &request["method"];
        if method != "initialize" {
            assert!(
                headers.contains("mcp-session-id: fixture-session"),
                "{headers}"
            )
        }
        let (status, content_type, data) = match method.as_str() {
            Some("initialize") => (
                "200 OK",
                "application/json",
                rpc(&request, initialize()).to_string(),
            ),
            Some("notifications/initialized") => {
                ("202 Accepted", "application/json", String::new())
            }
            Some("tools/list") => (
                "200 OK",
                "text/event-stream",
                format!(
                    "event: message\ndata: {}\n\n",
                    rpc(&request, json!({"tools":[tool("remote")]}))
                ),
            ),
            Some("tools/call") => (
                "200 OK",
                "application/json",
                rpc(
                    &request,
                    json!({"content":[{"type":"text","text":"remote result"}]}),
                )
                .to_string(),
            ),
            _ => panic!("unexpected HTTP request"),
        };
        let response=format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nMcp-Session-Id: fixture-session\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",data.len());
        checked(reader.get_mut().write_all(response.as_bytes()).await);
    }
}

#[tokio::test]
async fn mcp_streamable_http_json_sse_and_session() {
    let listener = checked(tokio::net::TcpListener::bind("127.0.0.1:0").await);
    let url = format!("http://{}/mcp", checked(listener.local_addr()));
    let task = tokio::spawn(serve_http(listener));
    let dir = checked(tempfile::tempdir());
    let mut spec = McpServerSpec::client(
        "web".into(),
        McpTransport::Http {
            url,
            headers: BTreeMap::from([("x-example".into(), "fixture".into())]),
        },
    );
    spec.startup_timeout_seconds = 4;
    spec.tool_timeout_seconds = 3;
    let mut broken = spec.clone();
    broken.name = "broken".into();
    broken.transport = McpTransport::Http {
        url: "http://user@127.0.0.1".into(),
        headers: BTreeMap::new(),
    };
    let cancel = CancellationToken::new();
    let manager = McpManager::start(
        vec![spec, broken],
        &TrustStore::new(dir.path()),
        dir.path(),
        cancel.clone(),
    )
    .await;
    assert_eq!(
        manager.warnings().len(),
        1,
        "{}",
        manager.warnings().join(", ")
    );
    let tools = manager.tools();
    assert_eq!(tools[0].name(), "mcp__web__remote");
    let result = tools[0].execute(&json!({}), &cancel).await;
    assert_eq!(result.result, "remote result");
    manager.shutdown().await;
    task.abort();
}

#[cfg(feature = "cli-ui")]
#[tokio::test]
async fn mcp_commands_preserve_config_and_require_approval() {
    use crate::mcp_commands::{run_mcp_command, McpCommands};
    use clap::Parser;
    #[derive(Parser)]
    struct Args {
        #[command(subcommand)]
        command: McpCommands,
    }
    let dir = checked(tempfile::tempdir());
    let path = dir.path();
    let config = path.join("ronin.toml");
    let initial = "# retained\nunknown = 12\n";
    checked(fs::write(&config, initial));
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    checked(fs::set_permissions(
        &config,
        fs::Permissions::from_mode(0o640),
    ));
    let invalid = checked(Args::try_parse_from([
        "mcp",
        "add",
        "web",
        "--project",
        "--url",
        "https://example.invalid",
        "--header",
        "Authorization=fixture",
    ]));
    assert!(run_mcp_command(invalid.command, path, path).await.is_err());
    assert_eq!(checked(fs::read_to_string(&config)), initial);
    let name = "local".to_string();
    let add = checked(Args::try_parse_from([
        "mcp",
        "add",
        "local",
        "--project",
        "--env",
        "A=B",
        "--",
        "example",
        "--option",
    ]));
    checked(run_mcp_command(add.command, path, path).await);
    #[cfg(unix)]
    assert_eq!(
        checked(fs::metadata(&config)).permissions().mode() & 0o777,
        0o640
    );
    assert!(checked(fs::read_to_string(&config)).contains(initial));
    let (specs, warnings) = load_server_specs(path, path);
    assert!(warnings.is_empty());
    let McpTransport::Stdio { args, env, .. } = &specs[0].transport else {
        panic!("wrong transport")
    };
    assert_eq!(args, &["--option"]);
    assert_eq!(env["A"], "B");
    assert!(
        matches!(run_mcp_command(McpCommands::Test{name:name.clone()},path,path).await,Err(error) if error.contains("ronin mcp trust"))
    );
    checked(
        run_mcp_command(
            McpCommands::Trust {
                name: Some(name.clone()),
                yes: true,
            },
            path,
            path,
        )
        .await,
    );
    let trusted =
        || TrustStore::new(path).is_trusted(path, TrustKind::McpServer, specs[0].definition());
    assert!(trusted());
    checked(run_mcp_command(McpCommands::Untrust, path, path).await);
    assert!(!trusted());
    checked(
        run_mcp_command(
            McpCommands::Remove {
                name,
                project: true,
            },
            path,
            path,
        )
        .await,
    );
    assert!(load_server_specs(path, path).0.is_empty());
    assert!(checked(fs::read_to_string(config)).contains(initial));
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_reconnect_only_before_send_and_cancel_manager() {
    let dir = checked(tempfile::tempdir());
    let path = dir.path();
    checked(fs::create_dir(path.join(".ronin")));
    checked(fs::write(
        path.join(".ronin/config.toml"),
        fixture(path, "server"),
    ));
    let cancel = CancellationToken::new();
    let manager = McpManager::start(
        load_server_specs(path, path).0,
        &TrustStore::new(path),
        path,
        cancel.clone(),
    )
    .await;
    let Some(echo) = manager
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "mcp__sample__echo")
    else {
        panic!("missing echo")
    };
    let pid = |marker: &str| checked(checked(fs::read_to_string(path.join(marker))).parse::<i32>());
    let original = pid("started");
    let descendant = pid("descendant");
    let result = echo.execute(&json!({"mode":"exit"}), &cancel).await;
    assert!(result.is_error);
    assert_eq!(pid("started"), original);
    wait_for(|| matches!(manager.status()[0].state, McpServerState::Failed(_))).await;
    assert_eq!(echo.execute(&json!({}), &cancel).await.result, "ok");
    let replacement = pid("started");
    assert_ne!(replacement, original);
    cancel.cancel();
    for id in [descendant, replacement, pid("descendant")] {
        // SAFETY: signal zero only probes for process existence.
        wait_for(|| unsafe { libc::kill(id, 0) } != 0).await;
    }
}
