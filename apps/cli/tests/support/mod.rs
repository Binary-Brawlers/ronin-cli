//! Scripted loopback endpoint for binary tests.
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

pub fn checked<T, E: std::fmt::Display>(value: Result<T, E>) -> T {
    match value {
        Ok(v) => v,
        Err(e) => panic!("{e}"),
    }
}

pub struct Endpoint {
    pub home: tempfile::TempDir,
    pub url: String,
    pub requests: mpsc::Receiver<Value>,
    stop: mpsc::Sender<()>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}

pub fn answer(text: &str) -> Value {
    json!({"content":text})
}
pub fn tool(name: &str, args: Value) -> Value {
    json!({"tool_calls":[{"index":0,"id":"call","type":"function","function":{"name":name,"arguments":args.to_string()}}]})
}

impl Endpoint {
    pub fn new(script: Vec<Value>) -> Self {
        let server = checked(TcpListener::bind("127.0.0.1:0"));
        let url = format!("http://{}/v1", checked(server.local_addr()));
        checked(server.set_nonblocking(true));
        let (tx, requests) = mpsc::channel();
        let (stop, done) = mpsc::channel();
        thread::spawn(move || {
            let mut replies = script.into_iter();
            while done.try_recv().is_err() {
                let Ok((mut socket, _)) = server.accept() else {
                    thread::sleep(Duration::from_millis(3));
                    continue;
                };
                checked(socket.set_nonblocking(false));
                checked(socket.set_read_timeout(Some(Duration::from_secs(2))));
                let mut data = Vec::new();
                let mut buffer = [0; 8192];
                let (status, kind, body) = loop {
                    let Ok(n) = socket.read(&mut buffer) else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buffer[..n]);
                    let Some(index) = data.windows(4).position(|s| s == b"\r\n\r\n") else {
                        continue;
                    };
                    let header = String::from_utf8_lossy(&data[..index]).to_ascii_lowercase();
                    if header.starts_with("get ") {
                        break (
                            200,
                            "application/json",
                            json!({"data":[{"id":"test"}]}).to_string(),
                        );
                    }
                    let Some(length) = header.lines().find_map(|s| {
                        s.strip_prefix("content-length: ")
                            .and_then(|s| s.parse::<usize>().ok())
                    }) else {
                        return;
                    };
                    let bytes = &data[index + 4..];
                    if bytes.len() < length {
                        continue;
                    }
                    let request = checked(serde_json::from_slice(bytes));
                    let _ = tx.send(request);
                    let Some(delta) = replies.next() else {
                        break (400, "application/json", "unexpected request".into());
                    };
                    if delta.is_null() {
                        let _ = done.recv_timeout(Duration::from_secs(4));
                        return;
                    }
                    if let Some(status) = delta.as_u64() {
                        break (status, "application/json", "context_length_exceeded".into());
                    }
                    if let Some(status) = delta["status"].as_u64() {
                        break (status, "application/json", delta["body"].to_string());
                    }
                    let finish = if delta.get("tool_calls").is_some() {
                        "tool_calls"
                    } else {
                        "stop"
                    };
                    let mut chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}],"usage":{"prompt_tokens":10,"completion_tokens":2,"cost":0.01}});
                    if delta["omit_usage"] == true {
                        chunk["usage"] = Value::Null;
                    }
                    break (
                        200,
                        "text/event-stream",
                        format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                    );
                };
                let _=write!(socket,"HTTP/1.1 {status} Test\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            }
        });
        Self {
            home: checked(tempfile::tempdir()),
            url,
            requests,
            stop,
        }
    }
    pub fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ronin"));
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("RONIN_ENDPOINT_URL", &self.url)
            .env("RONIN_ENDPOINT_MODEL", "test")
            .env("RONIN_ENDPOINT_API_KEY", "local-fixture")
            .current_dir(self.home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Windows needs these to open sockets and to find PowerShell. Without its
        // module path, PowerShell takes about 20 seconds to run its first command.
        #[cfg(windows)]
        for name in ["SystemRoot", "PATH", "PSModulePath"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
    }
}
