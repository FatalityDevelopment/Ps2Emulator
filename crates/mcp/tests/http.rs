//! The MCP tools over streamable HTTP on the debug server's port, spoken
//! by hand over HTTP/1.1 as an MCP host would.

mod common;

use std::{
    io::{Read, Write},
    net::TcpStream,
    time::Duration,
};

use common::Emulator;
use ps2_mcp::{HTTP_PATH, http_routes};

const PROTOCOL: &str = "2025-06-18";

/// An HTTP response: status code, headers (names in lower case) and body.
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// POSTs `body` to the MCP endpoint with `extra` headers, reading the
/// reply until the server closes the connection.
fn post(addr: &str, host: &str, extra: &[(&str, &str)], body: &str) -> Reply {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut request = format!(
        "POST {HTTP_PATH} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    for (name, value) in extra {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).unwrap().parse().unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    Reply { status, headers, body: body.to_owned() }
}

fn initialize(addr: &str, host: &str, extra: &[(&str, &str)]) -> Reply {
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{PROTOCOL}","capabilities":{{}},"clientInfo":{{"name":"test","version":"1"}}}}}}"#
    );
    post(addr, host, extra, &body)
}

#[test]
fn tools_are_served_over_http_beside_grpc() {
    let emulator = Emulator::start_with(Some(http_routes(false)));
    let addr = emulator.addr.as_str();

    let reply = initialize(addr, addr, &[]);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(reply.body.contains("ps2-mcp"), "{}", reply.body);
    let session = reply.header("mcp-session-id").expect("a session id").to_owned();
    let headers = [("Mcp-Session-Id", session.as_str()), ("MCP-Protocol-Version", PROTOCOL)];

    let initialized = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    assert_eq!(post(addr, addr, &headers, initialized).status, 202);

    let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let reply = post(addr, addr, &headers, list);
    assert!(reply.body.contains("ps2_write_memory"), "{}", reply.body);

    let call = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ps2_disassemble","arguments":{"address":"0x80010000","count":1}}}"#;
    let reply = post(addr, addr, &headers, call);
    assert!(reply.body.contains("80010000: 25080001  addiu"), "{}", reply.body);
}

#[test]
fn readonly_http_tools_leave_out_writes() {
    let emulator = Emulator::start_with(Some(http_routes(true)));
    let addr = emulator.addr.as_str();
    let reply = initialize(addr, addr, &[]);
    let session = reply.header("mcp-session-id").unwrap().to_owned();
    let headers = [("Mcp-Session-Id", session.as_str()), ("MCP-Protocol-Version", PROTOCOL)];
    post(addr, addr, &headers, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let reply = post(addr, addr, &headers, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    assert!(reply.body.contains("ps2_read_memory"), "{}", reply.body);
    assert!(!reply.body.contains("ps2_write_memory"), "{}", reply.body);
}

#[test]
fn foreign_hosts_and_browser_origins_are_refused() {
    let emulator = Emulator::start_with(Some(http_routes(false)));
    let addr = emulator.addr.as_str();
    // DNS rebinding: a page on attacker.example resolving to 127.0.0.1.
    let reply = initialize(addr, "attacker.example", &[]);
    assert_eq!(reply.status, 403, "{}", reply.body);
    let reply = initialize(addr, addr, &[("Origin", "https://attacker.example")]);
    assert_eq!(reply.status, 403, "{}", reply.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_is_still_served_beside_http() {
    use ps2_debug_server::{
        connect_lazy,
        proto::{StatusRequest, session_client::SessionClient},
    };
    let emulator = Emulator::start_with(Some(http_routes(false)));
    let mut session = SessionClient::new(connect_lazy(&emulator.addr).unwrap());
    session.status(StatusRequest {}).await.expect("gRPC over HTTP/2 beside HTTP/1.1");
}
