use serde_json::{json, Value};
use std::{fs, io::BufRead, process::Stdio, time::Duration};
pub(super) fn checked<T, E: std::fmt::Display>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{error}"),
    }
}

pub(super) fn initialize() -> Value {
    json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fixture","version":"1"}})
}

pub(super) fn tool(name: &str) -> Value {
    json!({"name":name,"inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}})
}

pub(super) fn rpc(request: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":request["id"],"result":result})
}

pub(super) const HELPER: &str = "fixture::mcp_stdio_helper";

#[test]
fn mcp_stdio_helper() {
    let Ok(mode) = std::env::var("RONIN_MCP_FIXTURE") else {
        return;
    };
    if mode == "descendant" {
        std::thread::sleep(Duration::from_secs(15));
        return;
    }
    checked(fs::write("started", std::process::id().to_string()));
    if mode == "fail" {
        eprintln!("failure {}", checked(std::env::var("EXAMPLE_VALUE")));
        return;
    }
    let mut descendant = checked(
        std::process::Command::new(checked(std::env::current_exe()))
            .arg(HELPER)
            .env("RONIN_MCP_FIXTURE", "descendant")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn(),
    );
    checked(fs::write("descendant", descendant.id().to_string()));
    let mut changed = false;
    for line in std::io::stdin().lock().lines() {
        let request: Value = checked(serde_json::from_str(&checked(line)));
        let result = match request["method"].as_str() {
            Some("initialize") => {
                assert!(request["params"]["capabilities"]["roots"].is_object());
                initialize()
            }
            Some("notifications/initialized") => {
                println!(
                    "{}",
                    json!({"jsonrpc":"2.0","id":"workspace","method":"roots/list"})
                );
                continue;
            }
            None if request["id"] == "workspace" => {
                checked(fs::write("roots", request["result"]["roots"].to_string()));
                continue;
            }
            Some("tools/list") if changed => json!({"tools":[tool("new")]}),
            Some("tools/list") if request["params"]["cursor"] == "second" => {
                json!({"tools":[tool("a_b"),tool("a.b"),tool(&"x".repeat(90))]})
            }
            Some("tools/list") => json!({"tools":[tool("echo")],"nextCursor":"second"}),
            Some("tools/call") => match request["params"]["arguments"]["mode"].as_str() {
                Some("rpc_error") => {
                    println!(
                        "{}",
                        json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":format!("invalid argument x fixture-value {}", "a".repeat(5000))}})
                    );
                    continue;
                }
                Some("hang") => {
                    checked(fs::write("waiting", ""));
                    continue;
                }
                Some("exit") => std::process::exit(0),
                Some("error") => json!({"content":[{"type":"text","text":"bad"}],"isError":true}),
                Some("change") => {
                    changed = true;
                    println!(
                        "{}",
                        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"})
                    );
                    json!({"content":[]})
                }
                _ => {
                    json!({"content":[{"type":"text","text":"ok"},{"type":"image","mimeType":"image/png","data":"AQID"}]})
                }
            },
            Some("notifications/cancelled") => {
                checked(fs::write("cancelled", ""));
                continue;
            }
            _ => continue,
        };
        println!("{}", rpc(&request, result));
    }
    checked(fs::write("eof", ""));
    let _ = descendant.kill();
    let _ = descendant.wait();
}
