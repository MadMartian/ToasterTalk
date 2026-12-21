//! TLS on the MCP listener (TDD 14), driven against the real server binary so the
//! wiring in `main.rs` — startup, listener choice and reload — is what is tested.
//!
//! Test → rubric mapping:
//!   test_without_certificate_serves_plain_http          → 14.1
//!   test_round_trip_over_tls_on_streamable_http         → 14.2, 14.3
//!   test_round_trip_over_tls_on_sse                     → 14.2
//!   test_unusable_tls_settings_refuse_to_start          → 14.4
//!   test_stalled_and_failed_handshakes_leave_held_call  → 14.5
//!   test_reload_swaps_certificate_and_keeps_bad_one_out → 14.6

#![cfg(unix)]

mod common;

use std::{
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::Duration,
};

use reqwest::{Certificate, Client, Response};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

// ── Fixtures ─────────────────────────────────────────────────────────────────

/// Write a fresh self-signed certificate for `localhost` and return its PEM.
fn write_certificate(dir: &Path) -> String {
    let pair = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("server.crt"), pair.cert.pem()).unwrap();
    std::fs::write(dir.join("server.key"), pair.signing_key.serialize_pem()).unwrap();
    pair.cert.pem()
}

const TLS_KEYS: &str = "tls_cert = \"server.crt\"\ntls_key = \"server.key\"\n";

struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Write a config into `dir` (with `top_level` keys added) and return the command
/// that runs the server from it, plus the port it will use.
fn server_command(dir: &Path, top_level: &str) -> (Command, u16) {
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
            "port = {port}\nmgmt_socket = \"{d}/mgmt.sock\"\n\
             master_secret_file = \"master.secret\"\n{top_level}\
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
    (command, port)
}

async fn start(dir: &Path, top_level: &str) -> Server {
    let (mut command, port) = server_command(dir, top_level);
    let child = command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let server = Server { child, port };
    for _ in 0..200 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() && dir.join("mgmt.sock").exists() {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("server did not come up on port {port}");
}

/// A client that trusts exactly `pem` (or nothing extra, for plain HTTP).
fn client(pem: Option<&str>) -> Client {
    let mut builder = Client::builder().timeout(Duration::from_secs(20));
    if let Some(pem) = pem {
        builder = builder.add_root_certificate(Certificate::from_pem(pem.as_bytes()).unwrap());
    }
    builder.build().unwrap()
}

// ── Minimal MCP clients ──────────────────────────────────────────────────────

fn initialize() -> Value {
    json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
        "protocolVersion":"2025-03-26","capabilities":{},
        "clientInfo":{"name":"tls-test","version":"0"}}})
}

fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":name,"arguments":arguments}})
}

/// Read server-sent events off `response` until one carries `marker`, returning
/// that event's data.
async fn next_event(response: &mut Response, buffer: &mut String, marker: &str) -> String {
    loop {
        while let Some(end) = buffer.find("\n\n") {
            let event: String = buffer.drain(..end + 2).collect();
            let data: String = event
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim)
                .collect();
            if data.contains(marker) {
                return data;
            }
        }
        let chunk = response.chunk().await.unwrap().expect("event stream ended");
        buffer.push_str(&String::from_utf8_lossy(&chunk));
    }
}

/// The YAML body of a successful tool call.
fn tool_result(data: &str) -> Value {
    let message: Value = serde_json::from_str(data).unwrap();
    assert_ne!(message["result"]["isError"], json!(true), "{message}");
    let text = message["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("unexpected response: {message}"));
    serde_yml::from_str(text).unwrap_or_else(|e| panic!("{e}: {message}"))
}

enum Mcp {
    Streamable {
        client: Client,
        url: String,
        session: String,
    },
    Sse {
        client: Client,
        post_url: String,
        stream: Response,
        buffer: String,
    },
}

impl Mcp {
    async fn streamable(client: Client, base: &str) -> Self {
        let url = format!("{base}/mcp");
        let response = client
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .json(&initialize())
            .send()
            .await
            .unwrap();
        let session = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_string();
        response.text().await.unwrap();
        client
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-session-id", &session)
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap();
        Self::Streamable {
            client,
            url,
            session,
        }
    }

    async fn sse(client: Client, base: &str) -> Self {
        let mut stream = client.get(format!("{base}/sse")).send().await.unwrap();
        let mut buffer = String::new();
        let post_path = next_event(&mut stream, &mut buffer, "sessionId").await;
        let post_url = format!("{base}{post_path}");
        let mut mcp = Self::Sse {
            client,
            post_url,
            stream,
            buffer,
        };
        mcp.request(initialize()).await;
        mcp.post(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await;
        mcp
    }

    async fn post(&mut self, body: &Value) {
        if let Self::Sse {
            client, post_url, ..
        } = self
        {
            let status = client
                .post(post_url.as_str())
                .json(body)
                .send()
                .await
                .unwrap()
                .status();
            assert!(status.is_success(), "POST /message returned {status}");
        }
    }

    /// Send a JSON-RPC request and return the response message's raw data.
    async fn request(&mut self, body: Value) -> String {
        let marker = format!("\"id\":{}", body["id"]);
        if matches!(self, Self::Sse { .. }) {
            self.post(&body).await;
        }
        match self {
            Self::Streamable {
                client,
                url,
                session,
            } => {
                let mut response = client
                    .post(url.as_str())
                    .header("accept", "application/json, text/event-stream")
                    .header("mcp-session-id", session.as_str())
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                next_event(&mut response, &mut String::new(), &marker).await
            }
            Self::Sse { stream, buffer, .. } => next_event(stream, buffer, &marker).await,
        }
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        tool_result(&self.request(tool_call(1, name, arguments)).await)
    }

    /// Connect and join `room` as `member`, returning the session token.
    async fn enter(&mut self, room_token: &str, member: &str) -> String {
        let session = self.call("connect", json!({})).await["session_token"]
            .as_str()
            .unwrap()
            .to_string();
        self.call(
            "join",
            json!({"session_token":session,"room_token":room_token,"member_name":member}),
        )
        .await;
        session
    }
}

/// Create `room` over the management socket and return its token.
async fn create_room(dir: &Path, room: &str) -> String {
    let response = common::mgmt_request(&dir.join("mgmt.sock"), &format!("ADDRM \"{room}\"")).await;
    assert!(response.starts_with("+ROOM_CREATED"), "{response}");
    let store = std::fs::read_to_string(dir.join("rooms.yaml")).unwrap();
    let store: serde_yml::Value = serde_yml::from_str(&store).unwrap();
    find_token(&store).unwrap_or_else(|| panic!("no token in store: {store:?}"))
}

fn find_token(value: &serde_yml::Value) -> Option<String> {
    match value {
        serde_yml::Value::Mapping(map) => map
            .get("token")
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .or_else(|| map.iter().find_map(|(_, v)| find_token(v))),
        serde_yml::Value::Sequence(items) => items.iter().find_map(find_token),
        _ => None,
    }
}

/// `alice` sends to `bob` while `bob` is already blocked in `receive`.
async fn round_trip(mut alice: Mcp, mut bob: Mcp, room_token: &str) {
    let a = alice.enter(room_token, "alice").await;
    let b = bob.enter(room_token, "bob").await;

    let waiting = tokio::spawn(async move {
        bob.call("receive", json!({"session_token":b,"timeout_secs":15}))
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    alice
        .call(
            "send",
            json!({"session_token":a,"room_name":"tls-room","to":"bob","message":"hello over tls"}),
        )
        .await;

    let received = waiting.await.unwrap();
    assert_eq!(
        received["messages"].as_array().map(Vec::len),
        Some(1),
        "{received}"
    );
    assert!(received.to_string().contains("hello over tls"));
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_without_certificate_serves_plain_http() {
    let dir = TempDir::new().unwrap();
    let server = start(dir.path(), "").await;
    let room = create_room(dir.path(), "tls-room").await;
    let base = format!("http://localhost:{}", server.port);

    let alice = Mcp::streamable(client(None), &base).await;
    let bob = Mcp::sse(client(None), &base).await;
    round_trip(alice, bob, &room).await;
}

#[tokio::test]
async fn test_round_trip_over_tls_on_streamable_http() {
    let dir = TempDir::new().unwrap();
    let pem = write_certificate(dir.path());
    let server = start(dir.path(), TLS_KEYS).await;
    let room = create_room(dir.path(), "tls-room").await;
    let base = format!("https://localhost:{}", server.port);

    let alice = Mcp::streamable(client(Some(&pem)), &base).await;
    let bob = Mcp::streamable(client(Some(&pem)), &base).await;
    round_trip(alice, bob, &room).await;

    let plaintext = client(None)
        .get(format!("http://localhost:{}/sse", server.port))
        .send()
        .await;
    assert!(
        plaintext.is_err(),
        "plaintext must be refused: {plaintext:?}"
    );
}

#[tokio::test]
async fn test_round_trip_over_tls_on_sse() {
    let dir = TempDir::new().unwrap();
    let pem = write_certificate(dir.path());
    let server = start(dir.path(), TLS_KEYS).await;
    let room = create_room(dir.path(), "tls-room").await;
    let base = format!("https://localhost:{}", server.port);

    let alice = Mcp::sse(client(Some(&pem)), &base).await;
    let bob = Mcp::sse(client(Some(&pem)), &base).await;
    round_trip(alice, bob, &room).await;
}

fn run_to_exit(dir: &Path, top_level: &str) -> Output {
    let (mut command, _) = server_command(dir, top_level);
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    panic!("server kept running with TLS settings: {top_level:?}");
}

#[test]
fn test_unusable_tls_settings_refuse_to_start() {
    let dir = TempDir::new().unwrap();
    write_certificate(dir.path());
    let other = TempDir::new().unwrap();
    write_certificate(other.path());
    std::fs::copy(
        other.path().join("server.key"),
        dir.path().join("other.key"),
    )
    .unwrap();
    std::fs::write(dir.path().join("junk.pem"), "not a certificate").unwrap();

    for (keys, named) in [
        ("tls_cert = \"server.crt\"\n", "tls_key"),
        ("tls_key = \"server.key\"\n", "tls_cert"),
        (
            "tls_cert = \"absent.crt\"\ntls_key = \"server.key\"\n",
            "absent.crt",
        ),
        (
            "tls_cert = \"junk.pem\"\ntls_key = \"server.key\"\n",
            "junk.pem",
        ),
        (
            "tls_cert = \"server.crt\"\ntls_key = \"junk.pem\"\n",
            "junk.pem",
        ),
        (
            "tls_cert = \"server.crt\"\ntls_key = \"other.key\"\n",
            "other.key",
        ),
    ] {
        let output = run_to_exit(dir.path(), keys);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{keys:?} must be fatal: {text}");
        assert!(text.contains(named), "{keys:?} must name {named}: {text}");
    }
}

#[tokio::test]
async fn test_stalled_and_failed_handshakes_leave_held_call() {
    let dir = TempDir::new().unwrap();
    let pem = write_certificate(dir.path());
    let server = start(dir.path(), TLS_KEYS).await;
    let room = create_room(dir.path(), "tls-room").await;
    let base = format!("https://localhost:{}", server.port);

    let mut bob = Mcp::streamable(client(Some(&pem)), &base).await;
    let b = bob.enter(&room, "bob").await;
    let held = tokio::spawn(async move {
        bob.call("receive", json!({"session_token":b,"timeout_secs":15}))
            .await
    });

    // One client connects and says nothing; another talks garbage.
    let _stalled = TcpStream::connect(("127.0.0.1", server.port))
        .await
        .unwrap();
    let mut garbage = TcpStream::connect(("127.0.0.1", server.port))
        .await
        .unwrap();
    garbage
        .write_all(b"GET /sse HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut reply = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), garbage.read_to_end(&mut reply))
        .await
        .expect("a failed handshake must be closed");
    assert!(
        !reply.starts_with(b"HTTP/"),
        "plaintext must get no HTTP reply"
    );

    // A new client still gets through, and the held call completes.
    let mut alice = tokio::time::timeout(
        Duration::from_secs(5),
        Mcp::streamable(client(Some(&pem)), &base),
    )
    .await
    .expect("a stalled handshake must not block the accept loop");
    let a = alice.enter(&room, "alice").await;
    alice
        .call(
            "send",
            json!({"session_token":a,"room_name":"tls-room","to":"bob","message":"still here"}),
        )
        .await;
    assert!(held.await.unwrap().to_string().contains("still here"));
}

#[tokio::test]
async fn test_reload_swaps_certificate_and_keeps_bad_one_out() {
    let dir = TempDir::new().unwrap();
    let old = write_certificate(dir.path());
    let server = start(dir.path(), TLS_KEYS).await;
    let base = format!("https://localhost:{}", server.port);
    let mgmt = dir.path().join("mgmt.sock");
    let accepts = |pem: String| {
        let url = format!("{base}/sse");
        async move { client(Some(&pem)).get(url).send().await.is_ok() }
    };

    // An existing MCP session, to show the reload does not drop it.
    let mut held = Mcp::streamable(client(Some(&old)), &base).await;

    let new = write_certificate(dir.path());
    assert!(!accepts(new.clone()).await, "no reload yet");
    assert_eq!(common::mgmt_request(&mgmt, "RELOAD").await, "+RELOADED");
    assert!(accepts(new.clone()).await, "new certificate after RELOAD");
    assert!(!accepts(old).await, "old certificate is gone");
    held.call("connect", json!({})).await;

    std::fs::write(dir.path().join("server.key"), "not a key").unwrap();
    assert_eq!(common::mgmt_request(&mgmt, "RELOAD").await, "+RELOADED");
    assert!(
        accepts(new).await,
        "a bad reload keeps the running certificate"
    );
}
