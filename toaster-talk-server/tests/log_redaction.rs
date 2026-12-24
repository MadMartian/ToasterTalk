//! What the server's own log may contain (TDD 13.14), driven against the real server
//! binary because the log filter is only installed in `main.rs`.
//!
//! Test → rubric mapping:
//!   test_verbose_log_holds_no_credentials  → 13.14
//!   test_naming_rmcp_logs_whole_requests   → 13.14 (control: a leak would be seen)

#![cfg(unix)]

mod common;

use std::{
    fs::File,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

use reqwest::Client;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpStream;

const BODY: &str = "message-body-canary";

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start the server in `dir`, logging to `dir/log`, and return it with its port.
async fn start(dir: &Path, log_level: &str, rust_log: Option<&str>) -> (Server, u16) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(dir.join("master.secret"), common::TEST_MASTER_SECRET).unwrap();
    let d = dir.display();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "port = {port}\nlog_level = \"{log_level}\"\nmgmt_socket = \"{d}/mgmt.sock\"\n\
             master_secret_file = \"master.secret\"\n\
             [rooms]\nstore_path = \"{d}/rooms.yaml\"\n\
             [messages]\nmember_idle_ttl_secs = 1800\n"
        ),
    )
    .unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_toaster-talk-server"));
    command.arg("--config").arg(dir.join("config.toml"));
    for (key, _) in std::env::vars() {
        if key.starts_with("TOASTER_") {
            command.env_remove(key);
        }
    }
    command.env_remove("RUST_LOG");
    if let Some(directives) = rust_log {
        command.env("RUST_LOG", directives);
    }
    let log = File::create(dir.join("log")).unwrap();
    let server = Server(
        command
            .stdout(log.try_clone().unwrap())
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    for _ in 0..200 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() && dir.join("mgmt.sock").exists() {
            return (server, port);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("server did not come up on port {port}");
}

/// POST a JSON-RPC message, returning the MCP session id (if any) and the body.
async fn post(url: &str, session: Option<&str>, body: Value) -> (Option<String>, String) {
    let mut request = Client::new()
        .post(url)
        .timeout(Duration::from_secs(20))
        .header("accept", "application/json, text/event-stream")
        .json(&body);
    if let Some(session) = session {
        request = request.header("mcp-session-id", session);
    }
    let response = request.send().await.unwrap();
    let id = response
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());
    (id, response.text().await.unwrap())
}

/// Call a tool and return its YAML result, failing the test on a tool error.
async fn call(url: &str, session: &str, name: &str, arguments: Value) -> Value {
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":name,"arguments":arguments}});
    let (_, body) = post(url, Some(session), request).await;
    let message: Value = body
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .find_map(|data| serde_json::from_str(data.trim()).ok())
        .unwrap_or_else(|| panic!("no response to {name}: {body}"));
    assert_ne!(message["result"]["isError"], json!(true), "{message}");
    let text = message["result"]["content"][0]["text"].as_str().unwrap();
    serde_yml::from_str(text).unwrap()
}

struct Logged {
    muffin: bool,
    session_token: bool,
    body: bool,
    own_debug_lines: bool,
}

/// Join with a muffin and send a message, then report what reached the log.
async fn log_after_join_and_send(log_level: &str, rust_log: Option<&str>) -> Logged {
    let dir = TempDir::new().unwrap();
    let (server, port) = start(dir.path(), log_level, rust_log).await;
    let baked = common::mgmt_request(&dir.path().join("mgmt.sock"), "ADDRM \"room\"").await;
    assert!(baked.starts_with("+ROOM_CREATED"), "{baked}");
    let muffin = baked.split_whitespace().nth(2).unwrap().to_string();

    let url = format!("http://127.0.0.1:{port}/mcp");
    let initialize = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
        "protocolVersion":"2025-03-26","capabilities":{},
        "clientInfo":{"name":"log-test","version":"0"}}});
    let session = post(&url, None, initialize).await.0.unwrap();
    let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    post(&url, Some(&session), initialized).await;

    let mut tokens = Vec::new();
    for member in ["alice", "bob"] {
        let connected = call(&url, &session, "connect", json!({})).await;
        let token = connected["session_token"].as_str().unwrap().to_string();
        let join = json!({"session_token":token,"muffin":muffin,"member_name":member});
        call(&url, &session, "join", join).await;
        tokens.push(token);
    }
    let send = json!({"session_token":tokens[0],"room_name":"room","to":"bob","message":BODY});
    call(&url, &session, "send", send).await;

    drop(server);
    let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
    Logged {
        muffin: log.contains(&muffin),
        session_token: tokens.iter().any(|token| log.contains(token)),
        body: log.contains(BODY),
        own_debug_lines: log
            .lines()
            .any(|line| line.contains("DEBUG") && line.contains("toaster_talk")),
    }
}

#[tokio::test]
async fn test_verbose_log_holds_no_credentials() {
    for (log_level, rust_log) in [
        ("debug", None),
        ("trace", None),
        ("info", Some("debug")),
        ("info", Some("trace")),
    ] {
        let case = format!("log_level={log_level} RUST_LOG={rust_log:?}");
        let logged = log_after_join_and_send(log_level, rust_log).await;
        assert!(logged.own_debug_lines, "{case}: log is not verbose");
        assert!(!logged.muffin, "{case}: muffin logged");
        assert!(!logged.session_token, "{case}: session token logged");
        assert!(!logged.body, "{case}: message body logged");
    }
}

#[tokio::test]
async fn test_naming_rmcp_logs_whole_requests() {
    let logged = log_after_join_and_send("debug,rmcp=debug", None).await;
    assert!(logged.muffin && logged.session_token && logged.body);
}
