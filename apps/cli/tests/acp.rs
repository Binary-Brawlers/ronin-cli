//! Exercise the public stdio transport, including shutdown with outstanding work.
#[path = "support/mcp.rs"]
mod fixture;
mod support;

use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use support::{answer, checked, tool, Endpoint};

struct Client {
    child: Child,
    lines: mpsc::Receiver<Value>,
    reader: Option<thread::JoinHandle<()>>,
    seen: Vec<Value>,
}
fn until(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "condition timed out"
        );
        thread::sleep(Duration::from_millis(10))
    }
}
impl Client {
    fn start(endpoint: &Endpoint, images: bool, authenticated: bool) -> Self {
        let mut cmd = endpoint.command();
        let bin = endpoint.home.path().join("bin");
        if bin.is_dir() {
            cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        }
        cmd.env("RONIN_TEST_NO_VAULT", "1")
            .env("RONIN_ENDPOINT_IMAGES", if images { "1" } else { "0" });
        if !authenticated {
            for key in ["URL", "MODEL", "API_KEY", "IMAGES"] {
                cmd.env_remove(format!("RONIN_ENDPOINT_{key}"));
            }
        }
        let mut child = checked(
            cmd.arg("acp")
                .stdin(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn(),
        );
        let Some(stdout) = child.stdout.take() else {
            panic!("missing pipe")
        };
        let (tx, lines) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = checked(line);
                let value: Value = checked(serde_json::from_str(&line));
                assert_eq!(value["jsonrpc"], "2.0", "{line}");
                assert!(
                    value["method"].is_string()
                        || value.get("id").is_some()
                            && (value.get("result").is_some() || value.get("error").is_some())
                );
                checked(tx.send(value));
            }
        });
        let mut c = Self {
            child,
            lines,
            reader: Some(reader),
            seen: vec![],
        };
        let init=c.request("initialize",json!({"protocolVersion":1,"clientCapabilities":{"auth":{"terminal":true},"elicitation":{"form":{}}}}));
        assert_eq!(init["agentInfo"]["name"], "ronin");
        assert_eq!(init["authMethods"][0]["args"], json!(["--login"]));
        assert_eq!(init["agentCapabilities"]["loadSession"], true);
        c
    }
    fn send(&mut self, v: Value) {
        let Some(stdin) = self.child.stdin.as_mut() else {
            panic!("missing stdin")
        };
        checked(writeln!(stdin, "{v}"))
    }
    fn wait(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        loop {
            let line = match self.lines.recv_timeout(Duration::from_secs(8)) {
                Ok(l) => l,
                Err(e) => panic!("{e} after {}", json!(self.seen)),
            };
            self.seen.push(line.clone());
            if predicate(&line) {
                return line;
            }
        }
    }
    fn response(&mut self, id: u32) -> Value {
        self.wait(|v| v["id"] == id && v.get("method").is_none())
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":98,"method":method,"params":params}));
        let reply = self.response(98);
        assert!(reply.get("result").is_some(), "{reply}");
        reply["result"].clone()
    }
    fn new_session(&mut self, path: &Path) -> Value {
        let result = self.request("session/new", json!({"cwd":path,"mcpServers":[]}));
        assert_eq!(result["modes"]["currentModeId"], "default");
        assert!(result["configOptions"][0]["currentValue"].is_string());
        result["sessionId"].clone()
    }
    fn prompt(&mut self, id: u32, s: &Value, text: &str) {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":s,"prompt":[{"type":"text","text":text}]}}))
    }
    fn permission(&mut self) -> Value {
        self.wait(|v| v["method"] == "session/request_permission")
    }
    fn choose(&mut self, r: Value, choice: &str) {
        assert!(r["params"]["options"].as_array().is_some_and(|opts| opts
            .iter()
            .any(|o| o["optionId"] == choice && o["kind"] == choice)));
        self.send(json!({"jsonrpc":"2.0","id":r["id"],"result":{"outcome":{"outcome":"selected","optionId":choice}}}))
    }
    fn end(&mut self, id: u32) {
        let r = self.response(id);
        assert_eq!(r["result"]["stopReason"], "end_turn", "{r}")
    }
    fn cancel(&mut self, s: &Value) {
        self.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":s}}));
        assert_eq!(self.response(1)["result"]["stopReason"], "cancelled")
    }
    fn updated(&self, kind: &str) -> bool {
        self.seen
            .iter()
            .any(|m| m["params"]["update"]["sessionUpdate"] == kind)
    }
    fn close(&mut self) {
        self.child.stdin.take();
        until(|| checked(self.child.try_wait()).is_some());
        assert!(checked(self.child.wait()).success());
        if let Some(reader) = self.reader.take() {
            assert!(reader.join().is_ok())
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        if !thread::panicking() {
            self.close()
        } else {
            self.child.stdin.take();
        }
    }
}
fn write() -> Value {
    tool("write_file", json!({"path":"answer.txt","content":"saved"}))
}
#[test]
fn edit_permissions_and_updates() {
    for choice in ["allow_once", "reject_once", "allow_always"] {
        let endpoint = Endpoint::new(vec![write(), answer("done"), write(), answer("again")]);
        let root = endpoint.home.path();
        let mut c = Client::start(&endpoint, false, true);
        let s = c.new_session(root);
        c.prompt(1, &s, "edit");
        let req = c.permission();
        assert!(c.updated("tool_call"));
        assert_eq!(req["params"]["toolCall"]["content"][0]["newText"], "saved");
        c.choose(req, choice);
        c.end(1);
        assert!(
            c.updated("usage_update")
                && c.updated("available_commands_update")
                && c.updated("session_info_update")
        );
        let allowed = choice != "reject_once";
        assert_eq!(root.join("answer.txt").exists(), allowed);
        let last = c
            .seen
            .iter()
            .rev()
            .map(|m| &m["params"]["update"])
            .find(|v| v["sessionUpdate"] == "tool_call_update");
        let Some(last) = last else {
            panic!("no result")
        };
        if allowed {
            assert_eq!(last["status"], "completed");
            assert_eq!(last["content"][1]["newText"], "saved");
            assert_eq!(last["content"][1].get("oldText"), Some(&Value::Null));
        } else {
            assert_eq!(last["status"], "failed")
        }
        if choice == "allow_always" {
            c.close();
            let mut other = Client::start(&endpoint, false, true);
            let s = other.new_session(root);
            other.prompt(2, &s, "again");
            other.end(2);
            assert!(!other
                .seen
                .iter()
                .any(|v| v["method"] == "session/request_permission"))
        }
    }
}
#[test]
fn sessions_and_live_mode() {
    let endpoint = Endpoint::new(vec![
        write(),
        write(),
        answer("ok"),
        answer("ok"),
        write(),
        answer("ok"),
    ]);
    let root = endpoint.home.path();
    let b = root.join("other");
    checked(fs::create_dir(&b));
    checked(fs::write(root.join("ronin.toml"), "permission_mode='auto'"));
    let mut c = Client::start(&endpoint, false, true);
    let first = c.new_session(root);
    let other = c.new_session(&b);
    c.prompt(1, &first, "first");
    let pending = c.permission();
    c.prompt(3, &first, "busy");
    assert_eq!(c.response(3)["error"]["code"], -32600);
    c.request(
        "session/set_mode",
        json!({"sessionId":first,"modeId":"plan"}),
    );
    c.request(
        "session/set_config_option",
        json!({"sessionId":other,"configId":"mode","value":"accept-edits"}),
    );
    c.prompt(2, &other, "second");
    c.end(2);
    c.choose(pending, "allow_once");
    c.end(1);
    c.prompt(4, &first, "plan");
    c.end(4);
    assert!(b.join("answer.txt").exists());
    assert!(!root.join("answer.txt").exists());
    assert!(c.updated("current_mode_update") && c.updated("config_option_update"));
}
#[test]
fn streaming_cancel() {
    let endpoint = Endpoint::new(vec![Value::Null]);
    let mut c = Client::start(&endpoint, false, true);
    let id = c.new_session(endpoint.home.path());
    c.prompt(1, &id, "stream");
    checked(endpoint.requests.recv_timeout(Duration::from_secs(3)));
    c.cancel(&id)
}
#[cfg(unix)]
#[test]
fn shell_tree_shutdown() {
    for action in ["cancel", "disconnect", "close"] {
        let endpoint = Endpoint::new(vec![tool(
            "bash",
            json!({"command":"sleep 60 & echo $! > pid; wait"}),
        )]);
        let root = endpoint.home.path();
        let mut c = Client::start(&endpoint, false, true);
        let id = c.new_session(root);
        c.prompt(1, &id, "shell");
        let req = c.permission();
        c.choose(req, "allow_once");
        let pid = || {
            fs::read_to_string(root.join("pid"))
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
        };
        until(|| pid().is_some());
        let Some(pid) = pid() else { panic!("no pid") };
        match action {
            "disconnect" => c.close(),
            "close" => {
                c.request("session/close", json!({"sessionId":id}));
            }
            _ => c.cancel(&id),
        }
        // SAFETY: signal zero only tests existence.
        until(|| unsafe { libc::kill(pid, 0) } != 0);
    }
}
#[test]
fn restart_and_replay() {
    let endpoint = Endpoint::new(vec![write(), answer("done"), answer("second")]);
    let root = endpoint.home.path();
    checked(fs::create_dir(root.join(".ronin")));
    checked(fs::write(
        root.join(".ronin/config.toml"),
        "[[hooks]]\nevent='session_start'\ncommand='echo started >> starts; echo hook-context'\n",
    ));
    checked(fs::write(root.join("RONIN.md"), "project-context"));
    let mut c = Client::start(&endpoint, false, true);
    let id = c.new_session(root);
    c.close();
    let params = json!({"cwd":root,"sessionId":id,"mcpServers":[]});
    let mut c = Client::start(&endpoint, false, true);
    c.request("session/resume", params.clone());
    c.prompt(1, &id, "first");
    let req = c.permission();
    c.choose(req, "allow_once");
    c.end(1);
    c.close();
    let mut c = Client::start(&endpoint, false, true);
    c.request("session/load", params.clone());
    assert!(
        c.updated("user_message_chunk")
            && c.updated("agent_message_chunk")
            && c.updated("tool_call_update")
    );
    c.request("session/close", json!({"sessionId":id}));
    c.seen.clear();
    c.request("session/resume", params);
    assert!(!c.updated("user_message_chunk"));
    c.prompt(2, &id, "second");
    c.end(2);
    assert_eq!(
        checked(fs::read_to_string(root.join("starts"))),
        "started\n"
    );
    for _ in 0..3 {
        let messages =
            checked(endpoint.requests.recv_timeout(Duration::from_secs(2)))["messages"].to_string();
        for marker in ["project-context", "hook-context"] {
            assert_eq!(messages.matches(marker).count(), 1, "{messages}")
        }
    }
}
#[test]
fn spending_limit_says_what_to_do() {
    let endpoint = Endpoint::new(vec![
        json!({"status":403,"body":{"error":{"code":"ai_daily_limit"}}}),
    ]);
    let mut c = Client::start(&endpoint, false, true);
    let s = c.new_session(endpoint.home.path());
    c.prompt(1, &s, "work");
    c.end(1);
    let notices: Vec<_> = c
        .seen
        .iter()
        .filter_map(|m| m["params"]["update"]["content"]["text"].as_str())
        .collect();
    let text = notices.concat();
    assert!(text.contains("midnight UTC"), "{text}");
    assert!(!text.contains("budget_exhausted") && !text.contains("Budget exhausted"));
}
#[test]
fn auth_and_images() {
    let endpoint = Endpoint::new(vec![answer("ok")]);
    let root = endpoint.home.path();
    let mut c = Client::start(&endpoint, false, false);
    assert_eq!(
        c.request("auth/status", json!({}))["state"],
        "unauthenticated"
    );
    c.send(json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":root,"mcpServers":[]}}));
    assert_eq!(c.response(1)["error"]["code"], -32000);
    for supported in [false, true] {
        let mut c = Client::start(&endpoint, supported, true);
        let id = c.new_session(root);
        c.send(json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":id,"prompt":[{"type":"image","mimeType":"image/png","data":"AQID"}]}}));
        if supported {
            c.end(1)
        } else {
            assert_eq!(c.response(1)["error"]["code"], -32602)
        }
    }
}
#[test]
fn client_mcp() {
    let endpoint = Endpoint::new(vec![tool("mcp__sample__echo", json!({})), answer("ok")]);
    let mut c = Client::start(&endpoint, true, true);
    let root = endpoint.home.path();
    let server = json!({"name":"sample","command":checked(std::env::current_exe()),"args":["--exact",fixture::HELPER,"--nocapture","--quiet"],"env":[{"name":"RONIN_MCP_FIXTURE","value":"normal"},{"name":"HOME","value":root}]});
    let s = c.request("session/new", json!({"cwd":root,"mcpServers":[server]}));
    c.prompt(1, &s["sessionId"], "echo");
    let r = c.permission();
    c.choose(r, "allow_once");
    c.end(1);
    assert!(c
        .seen
        .iter()
        .any(|m| m["params"]["update"]["content"][1]["content"]["type"] == "image"));
    c.close();
    assert!(root.join("eof").exists())
}

#[test]
fn model_options_and_session_lifecycle() {
    let endpoint = Endpoint::new(vec![answer("ok")]);
    let root = endpoint.home.path();
    checked(fs::create_dir(root.join(".ronin")));
    checked(fs::write(root.join(".ronin/config.toml"),format!("[endpoints.fixture]\nbase_url='{}'\napi_key_env='RONIN_ENDPOINT_API_KEY'\nmodels=[{{id='smart',reasoning_efforts=['low','high']}},{{id='hidden',supports_tools=false}}]",endpoint.url)));
    let mut c = Client::start(&endpoint, false, true);
    let id = c.new_session(root);
    let mut second = Client::start(&endpoint, false, true);
    let params = json!({"cwd":root,"sessionId":id,"mcpServers":[]});
    second.send(json!({"jsonrpc":"2.0","id":1,"method":"session/load","params":params}));
    assert!(second.response(1)["error"]["message"]
        .as_str()
        .is_some_and(|s| s.contains("already open")));
    for (model, effort) in [
        ("custom/fixture/smart", true),
        ("custom/env/test", false),
        ("custom/fixture/smart", true),
    ] {
        let options = c.request(
            "session/set_config_option",
            json!({"sessionId":id,"configId":"model","value":model}),
        );
        assert!(!options.to_string().contains("hidden"));
        assert_eq!(options.to_string().contains("thought_level"), effort);
    }
    c.request(
        "session/set_config_option",
        json!({"sessionId":id,"configId":"effort","value":"high"}),
    );
    c.prompt(1, &id, "test");
    c.end(1);
    assert_eq!(
        checked(endpoint.requests.recv_timeout(Duration::from_secs(1)))["reasoning_effort"],
        "high"
    );
    assert_eq!(
        c.request("session/list", json!({}))["sessions"][0]["sessionId"],
        id
    );
    c.request("session/close", json!({"sessionId":id}));
    c.request("session/delete", json!({"sessionId":id}));
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":params}));
    assert_eq!(c.response(2)["error"]["code"], -32002)
}

#[test]
fn plan_and_form() {
    let endpoint = Endpoint::new(vec![
        tool(
            "update_plan",
            json!({"entries":[{"content":"Choose","status":"pending"}]}),
        ),
        tool(
            "ask_user",
            json!({"questions":[{"header":"Selection","question":"Choose items","id":"q","options":[{"id":"a","label":"Apple"},{"id":"b","label":"Berry"}],"multiSelect":true,"allowOther":true}]}),
        ),
        write(),
        answer("ok"),
    ]);
    let mut c = Client::start(&endpoint, false, true);
    let id = c.new_session(endpoint.home.path());
    c.request("session/set_mode", json!({"sessionId":id,"modeId":"plan"}));
    c.prompt(1, &id, "ask");
    let req = c.wait(|m| m["method"] == "elicitation/create");
    assert!(c.updated("plan"));
    assert_eq!(
        req["params"]["requestedSchema"]["properties"]["answer"]["items"]["anyOf"][0]["title"],
        "Apple"
    );
    c.request(
        "session/set_mode",
        json!({"sessionId":id,"modeId":"accept-edits"}),
    );
    c.send(json!({"jsonrpc":"2.0","id":req["id"],"result":{"action":"accept","content":{"answer":["a","b"]}}}));
    c.end(1);
    assert!(endpoint.home.path().join("answer.txt").exists());
    assert!(endpoint
        .requests
        .try_iter()
        .any(|r| r["messages"].to_string().contains("selectedOptionIds")))
}

#[test]
fn nested_tool_ids_and_cancelled_permission() {
    let endpoint = Endpoint::new(vec![
        tool(
            "run_agents",
            json!({"tasks":[{"agent":"general","prompt":"write","description":"edit"}]}),
        ),
        write(),
        answer("child"),
        answer("ok"),
        write(),
    ]);
    let mut c = Client::start(&endpoint, false, true);
    let id = c.new_session(endpoint.home.path());
    c.prompt(1, &id, "delegate");
    let req = c.permission();
    let call = &req["params"]["toolCall"]["toolCallId"];
    assert!(c.seen.iter().any(
        |m| m["params"]["update"]["_meta"]["parentToolCallId"] == "call"
            && m["params"]["update"]["toolCallId"] == *call
            && call != "call"
    ));
    c.choose(req, "reject_once");
    c.end(1);
    c.prompt(1, &id, "again");
    c.permission();
    c.cancel(&id);
    assert!(!endpoint.home.path().join("answer.txt").exists())
}

#[cfg(unix)]
#[test]
fn signals_and_broken_stdout() {
    for signal in [libc::SIGTERM, libc::SIGINT, 0] {
        let endpoint = Endpoint::new(vec![Value::Null]);
        if signal == 0 {
            let mut child = checked(
                endpoint
                    .command()
                    .env("RONIN_TEST_NO_VAULT", "1")
                    .arg("acp")
                    .stdin(Stdio::piped())
                    .spawn(),
            );
            child.stdout.take();
            let Some(input) = child.stdin.as_mut() else {
                panic!("missing stdin")
            };
            checked(writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})
            ));
            until(|| checked(child.try_wait()).is_some());
            continue;
        }
        let mut c = Client::start(&endpoint, false, true);
        let id = c.new_session(endpoint.home.path());
        c.prompt(1, &id, "stream");
        checked(endpoint.requests.recv_timeout(Duration::from_secs(3)));
        // SAFETY: only signal the process this test just launched.
        assert_eq!(unsafe { libc::kill(c.child.id() as i32, signal) }, 0);
        until(|| checked(c.child.try_wait()).is_some());
    }
}

#[cfg(unix)]
#[test]
fn slow_probe_and_background_shell() {
    use std::os::unix::fs::PermissionsExt;
    let endpoint = Endpoint::new(vec![
        tool(
            "bash",
            json!({"command":"sleep 60 </dev/null >/dev/null 2>&1 & echo $! > background"}),
        ),
        answer("ok"),
    ]);
    let root = endpoint.home.path();
    checked(fs::create_dir(root.join("bin")));
    let probe = root.join("bin/codex");
    checked(fs::write(
        &probe,
        "#!/bin/sh\nwhile [ ! -f release ]; do sleep 0.05; done\nexit 1\n",
    ));
    checked(fs::set_permissions(
        probe,
        fs::Permissions::from_mode(0o700),
    ));
    let mut c = Client::start(&endpoint, false, true);
    let started = Instant::now();
    let id = c.new_session(root);
    assert!(started.elapsed() < Duration::from_secs(8));
    checked(fs::write(root.join("release"), ""));
    c.wait(|m| m["params"]["update"]["sessionUpdate"] == "config_option_update");
    c.prompt(1, &id, "shell");
    let req = c.permission();
    c.choose(req, "allow_once");
    c.end(1);
    let pid = checked(
        checked(fs::read_to_string(root.join("background")))
            .trim()
            .parse::<i32>(),
    );
    c.close();
    // SAFETY: signal zero only tests existence.
    until(|| unsafe { libc::kill(pid, 0) } != 0);
}

#[test]
fn hooks_can_block_init() {
    let endpoint = Endpoint::new(vec![]);
    let root = endpoint.home.path();
    checked(fs::create_dir(root.join(".ronin")));
    checked(fs::write(
        root.join(".ronin/config.toml"),
        "[[hooks]]\nevent='before_tool'\nmatcher='write_file'\ncommand='exit 2'\n",
    ));
    let mut c = Client::start(&endpoint, false, true);
    let id = c.new_session(root);
    c.prompt(1, &id, "/init");
    // A permission request here would leave the response waiting.
    assert!(c.response(1).get("error").is_some());
    assert!(!root.join("RONIN.md").exists());
}

#[test]
fn commands_and_resources() {
    let endpoint = Endpoint::new(vec![answer("ok")]);
    let root = endpoint.home.path();
    let mut c = Client::start(&endpoint, true, true);
    let id = c.new_session(root);
    c.prompt(1, &id, "/init");
    let req = c.permission();
    c.choose(req, "allow_once");
    c.end(1);
    assert!(root.join("RONIN.md").exists());
    for command in ["/diff", "/cost", "/undo"] {
        c.prompt(1, &id, command);
        c.end(1)
    }
    assert!(!root.join("RONIN.md").exists());
    let file = root.join("example");
    checked(fs::write(&file, "never-inline"));
    let uri = checked(reqwest::Url::from_file_path(&file).map_err(|()| "invalid path"));
    c.request("session/prompt",json!({"sessionId":id,"prompt":[
        {"type":"text","text":"/unknown "},
        {"type":"resource_link","name":"local","uri":uri.as_str()},
        {"type":"resource","resource":{"uri":"file:///context","text":"embedded"}},
        {"type":"resource","resource":{"uri":"file:///image","mimeType":"image/png","blob":"AQID"}}
    ]}));
    let messages =
        checked(endpoint.requests.recv_timeout(Duration::from_secs(2)))["messages"].to_string();
    assert!(
        messages.contains("embedded")
            && messages.contains("/unknown")
            && messages.contains("AQID")
            && !messages.contains("never-inline")
    );
    c.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":id,"prompt":[{"type":"audio","mimeType":"audio/wav","data":"AQID"}]}}));
    assert_eq!(c.response(4)["error"]["code"], -32602);
}

#[test]
fn interrupted_batch_is_repaired_without_execution() {
    use ronin_agent_core::{AgentMessage, AgentToolCall};
    use ronin_runtime::storage::{SessionState, SessionStore};
    let endpoint = Endpoint::new(vec![json!({"content":"continued","omit_usage":true})]);
    let root = endpoint.home.path();
    let store = SessionStore::new(root);
    let mut local = checked(store.create(
        root,
        "custom/env/test",
        vec![
            AgentMessage::user("read"),
            AgentMessage::Assistant {
                content: String::new(),
                tool_calls: Some(vec![AgentToolCall {
                    id: "unlogged".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }]),
                reasoning: None,
            },
            AgentMessage::Tool {
                tool_call_id: "unlogged".into(),
                content: "text".into(),
            },
            AgentMessage::user("write"),
            AgentMessage::Assistant {
                content: String::new(),
                tool_calls: Some(vec![AgentToolCall {
                    id: "orphan".into(),
                    name: "write_file".into(),
                    arguments:
                        json!({"path":"should-not-exist","content":"unexpected"}).to_string(),
                }]),
                reasoning: None,
            },
        ],
    ));
    local.state = SessionState::Interrupted;
    checked(store.save(&local));
    let mut c = Client::start(&endpoint, false, true);
    c.request(
        "session/load",
        json!({"sessionId":local.id,"cwd":root,"mcpServers":[]}),
    );
    assert!(c
        .seen
        .iter()
        .any(|v| v["params"]["update"]["status"] == "failed"));
    assert!(c.seen.iter().any(|v| {
        v["params"]["update"]["toolCallId"] == "unlogged"
            && v["params"]["update"]["status"] == "completed"
    }));
    assert!(
        matches!(checked(store.load(&local.id)).messages.last(),Some(AgentMessage::Tool{tool_call_id,..}) if tool_call_id=="orphan")
    );
    c.prompt(1, &json!(local.id), "continue");
    c.end(1);
    assert!(c
        .seen
        .iter()
        .any(|v| v["params"]["update"]["_meta"]["estimated"] == true));
    assert!(!root.join("should-not-exist").exists());
}
