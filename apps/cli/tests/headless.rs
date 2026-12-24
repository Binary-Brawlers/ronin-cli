mod support;
use serde_json::{json, Value};
use std::{fs, process::Output, time::Duration};
use support::{answer, checked, tool, Endpoint};
fn write() -> Value {
    tool("write_file", json!({"path":"answer.txt","content":"saved"}))
}
fn run(server: &Endpoint, args: &[&str], code: i32) -> String {
    let output = checked(server.command().args(["-p", "work"]).args(args).output());
    verify(output, code)
}
fn verify(output: Output, code: i32) -> String {
    let text = checked(String::from_utf8(output.stdout));
    assert_eq!(
        output.status.code(),
        Some(code),
        "{text} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    text
}
fn events(text: &str) -> Vec<Value> {
    let lines: Vec<Value> = text
        .lines()
        .map(|line| checked(serde_json::from_str(line)))
        .collect();
    assert!(lines.iter().all(|v| v["version"] == 1));
    assert!(lines.last().is_some_and(|v| v["type"] == "result"));
    lines
}
const STREAM: [&str; 2] = ["--output-format", "stream-json"];
#[test]
fn plain_and_redirect() {
    let server = Endpoint::new(vec![answer("hello")]);
    checked(fs::write(
        server.home.path().join("ronin.toml"),
        "[endpoints.env]\nbase_url='http://127.0.0.1:1'",
    ));
    assert_eq!(run(&server, &[], 0).trim(), "hello");
}
/// Windows gives the main thread 1 MB, so a prompt must not depend on its size.
#[cfg(unix)]
#[test]
fn prompt_runs_with_a_small_main_thread_stack() {
    let server = Endpoint::new(vec![answer("hello")]);
    let command = server.command();
    let mut limited = std::process::Command::new("sh");
    limited
        .args(["-c", "ulimit -s 512 && exec \"$0\" -p work"])
        .arg(command.get_program())
        .env_clear();
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            limited.env(name, value);
        }
    }
    if let Some(directory) = command.get_current_dir() {
        limited.current_dir(directory);
    }
    assert_eq!(verify(checked(limited.output()), 0).trim(), "hello");
}
#[test]
fn default_denial() {
    let server = Endpoint::new(vec![write(), answer("done")]);
    let lines = events(&run(&server, &STREAM, 7));
    assert!(lines.iter().any(|e| e["type"] == "tool_denied"));
    assert_eq!(lines[lines.len() - 1]["text"], "done");
    assert!(!server.home.path().join("answer.txt").exists());
}
#[test]
fn allow_and_deny() {
    for (args, denied) in [
        (vec!["--allowed-tools", "write_file"], false),
        (
            vec!["--allowed-tools", "write*", "--permission-mode", "plan"],
            true,
        ),
        (vec!["--allowed-tools", "*"], true),
    ] {
        let server = Endpoint::new(vec![write(), answer("done")]);
        if args.contains(&"*") {
            checked(fs::write(
                server.home.path().join("ronin.toml"),
                "denied_tools=['write_file']",
            ));
        }
        run(&server, &args, if denied { 7 } else { 0 });
        assert_eq!(server.home.path().join("answer.txt").exists(), !denied);
    }
}
#[test]
fn stopping_limits() {
    for (arg, n, code) in [("--max-rounds", "1", 3), ("--max-credits", "0.001", 4)] {
        let server = Endpoint::new(vec![tool(
            "update_plan",
            json!({"entries":[{"content":"test","status":"pending"}]}),
        )]);
        run(&server, &[arg, n], code);
    }
}
#[test]
fn stream_failures() {
    for (args, code) in [
        (vec![], 6),
        (vec!["--allowed-tools", "bash(git status)"], 2),
        (vec!["--max-rounds", "0"], 2),
    ] {
        let server = Endpoint::new(vec![json!(401)]);
        let text = run(&server, &[STREAM.as_slice(), &args].concat(), code);
        let lines = events(&text);
        assert_eq!(lines[lines.len() - 1]["exit_code"], code);
    }
}
#[test]
fn spending_limits_exit_as_budget_exhausted() {
    for (status, code, advice) in [
        (402, "ai_insufficient_credits", "Add credits"),
        (403, "ai_daily_limit", "midnight UTC"),
    ] {
        let server = Endpoint::new(vec![
            json!({"status":status,"body":{"error":{"code":code,"message":"echoed-secret"}}}),
        ]);
        let text = run(&server, &STREAM, 4);
        assert!(!text.contains("echoed-secret"));
        let lines = events(&text);
        assert_eq!(lines[lines.len() - 1]["stop_reason"], "budget_exhausted");
        assert!(text.contains(advice), "{text}");
        assert_eq!(server.requests.try_iter().count(), 1);
    }
}
#[test]
fn context_continuation_preserves_cost_and_changes() {
    let server = Endpoint::new(vec![write(), json!(400), answer("summary"), answer("done")]);
    let text = run(
        &server,
        &[
            "--allowed-tools",
            "write*",
            "--output-format",
            "stream-json",
            "--max-rounds",
            "2",
        ],
        0,
    );
    let lines = events(&text);
    let last = &lines[lines.len() - 1];
    assert_eq!(last["rounds"], 2);
    assert_eq!(last["cost_credits"], 0.03);
    assert_eq!(last["changed_files"], json!(["answer.txt"]));
    let requests: Vec<_> = server.requests.try_iter().collect();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].get("tools").is_none());
    assert_eq!(requests[2]["messages"][1]["role"], "user");
    assert!(requests[3]["messages"].to_string().contains("summary"));
}
#[cfg(unix)]
#[test]
fn interrupt() {
    for signal in ["-INT", "-TERM"] {
        let server = Endpoint::new(vec![Value::Null]);
        let child = checked(server.command().args(["-p", "work"]).args(STREAM).spawn());
        checked(server.requests.recv_timeout(Duration::from_secs(4)));
        assert!(checked(
            std::process::Command::new("/bin/kill")
                .args([signal, &child.id().to_string()])
                .status()
        )
        .success());
        events(&verify(checked(child.wait_with_output()), 130));
    }
}
#[test]
fn local_commands() {
    for name in ["endpoints", "mcp", "hooks", "skills", "agents"] {
        let server = Endpoint::new(vec![]);
        verify(checked(server.command().args([name, "list"]).output()), 0);
    }
}

#[test]
fn no_model_and_other_failures_end_with_result() {
    let server = Endpoint::new(vec![]);
    let output = checked(
        server
            .command()
            .env_remove("RONIN_ENDPOINT_MODEL")
            .args(["-p", "test"])
            .args(STREAM)
            .output(),
    );
    events(&verify(output, 6));
    for (status, code) in [(400, 5), (500, 1)] {
        let server = Endpoint::new(vec![json!(status)]);
        events(&run(&server, &STREAM, code));
    }
}
#[test]
fn nested_edit_is_reported_once() {
    let server = Endpoint::new(vec![
        tool(
            "run_agents",
            json!({"tasks":[{"agent":"general","prompt":"write","description":"edit"}]}),
        ),
        write(),
        answer("saved"),
        answer("done"),
    ]);
    let lines = events(&run(
        &server,
        &[
            "--output-format",
            "stream-json",
            "--allowed-tools",
            "write_file,run_agents",
        ],
        0,
    ));
    assert!(lines.iter().any(|e| e["type"] == "subagent"
        && e["event"]["type"] == "tool_finished"
        && e["parent_call_id"] == "call"));
    let last = &lines[lines.len() - 1];
    assert_eq!(last["cost_credits"], 0.04);
    let store = ronin_runtime::storage::SessionStore::new(server.home.path());
    let Some(id) = last["session_id"].as_str() else {
        panic!()
    };
    let session = checked(store.load(id));
    assert!(session.active_generation_id.is_none());
    assert_eq!(session.last_turn_changes.len(), 1);
}
#[test]
fn warnings_and_hook_environment() {
    let server = Endpoint::new(vec![answer("done")]);
    checked(fs::create_dir(server.home.path().join(".ronin")));
    checked(fs::write(
        server.home.path().join(".ronin/config.toml"),
        r#"
[endpoints.local]
base_url="http://127.0.0.1:1"
api_key_env="LOCAL_SECRET"
[[hooks]]
event="prompt_submit"
command='test -z "$LOCAL_SECRET" || exit 2'
"#,
    ));
    let output = checked(
        server
            .command()
            .env("LOCAL_SECRET", "fixture")
            .args(["-p", "work", "-m", "custom/env/other"])
            .args(STREAM)
            .output(),
    );
    let lines = events(&verify(output, 0));
    assert_eq!(
        lines
            .iter()
            .filter(|e| e["code"] == "endpoint_model_unlisted")
            .count(),
        1
    );
}

#[test]
fn missing_usage_still_triggers_compaction() {
    let mut read = tool("read_file", json!({"path":"large.txt"}));
    read["omit_usage"] = json!(true);
    let server = Endpoint::new(vec![read, answer("summary"), answer("done")]);
    checked(fs::write(
        server.home.path().join("large.txt"),
        "x".repeat(3500),
    ));
    let output = checked(
        server
            .command()
            .env("RONIN_ENDPOINT_CONTEXT_WINDOW", "512")
            .args(["-p", "work"])
            .args(STREAM)
            .output(),
    );
    let lines = events(&verify(output, 0));
    assert!(lines
        .iter()
        .any(|e| e["type"] == "compaction_finished" && e["succeeded"] == true));
    assert!(lines
        .iter()
        .any(|e| e["type"] == "usage" && e["cost_credits"] == 0.02));
}

#[test]
fn resumed_catalog_survives_compaction_without_duplicates() {
    let server = Endpoint::new(vec![
        answer("first"),
        json!(400),
        answer("summary"),
        answer("second"),
    ]);
    let folder = server.home.path().join(".ronin/skills/demo");
    checked(fs::create_dir_all(&folder));
    for (description, args) in [("original", vec![]), ("refreshed", vec!["--continue"])] {
        checked(fs::write(
            folder.join("SKILL.md"),
            format!("---\nname: demo\ndescription: {description}\n---\nbody"),
        ));
        run(&server, &args, 0);
    }
    let Some(last) = server.requests.try_iter().last() else {
        panic!()
    };
    let messages = last["messages"].to_string();
    assert_eq!(messages.matches("[RONIN_SKILLS]").count(), 1);
    assert!(messages.contains("refreshed") && !messages.contains("original"));
}
#[test]
fn image_effort_and_json_output() {
    let server = Endpoint::new(vec![answer("done")]);
    checked(fs::write(server.home.path().join("sample.gif"), b"GIF89a"));
    let output = checked(
        server
            .command()
            .env("RONIN_ENDPOINT_IMAGES", "1")
            .args([
                "-p",
                "work",
                "--effort",
                "high",
                "--image",
                "sample.gif",
                "--image",
                "sample.gif",
                "--output-format",
                "json",
            ])
            .output(),
    );
    let value: Value = checked(serde_json::from_str(&verify(output, 0)));
    assert_eq!(value["result"], "done");
    let request = checked(server.requests.try_recv());
    assert_eq!(request["reasoning_effort"], "high");
    assert_eq!(
        request["messages"]
            .to_string()
            .matches("data:image/gif")
            .count(),
        2
    );
}
#[test]
fn denied_command_wins_over_tool_filter() {
    let server = Endpoint::new(vec![
        tool("bash", json!({"command":"echo denied"})),
        answer("done"),
    ]);
    checked(fs::write(
        server.home.path().join("ronin.toml"),
        "denied_commands=['echo']",
    ));
    run(&server, &["--allowed-tools", "bash"], 7);
}
#[test]
fn invalid_arguments_are_an_error_not_a_denial() {
    let server = Endpoint::new(vec![tool("read_file", json!("oops")), answer("done")]);
    let lines = events(&run(&server, &STREAM, 0));
    assert!(lines
        .iter()
        .any(|e| e["type"] == "tool_finished" && e["is_error"] == true));
    assert_eq!(lines[lines.len() - 1]["denied_tools"], json!([]));
}
