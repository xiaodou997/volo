use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

// Keep the mock strictly sequential: an unwanted second POST fails the
// next method/id assertion rather than disappearing in a detached task.
async fn receive(listener: &TcpListener, method: &str) -> (TcpStream, Value) {
    let session = (method != "initialize").then_some("sid-123");
    receive_with_session(listener, method, session).await
}

async fn receive_with_session(
    listener: &TcpListener,
    method: &str,
    session: Option<&str>,
) -> (TcpStream, Value) {
    timeout(Duration::from_secs(5), read_post(listener, method, session))
        .await
        .expect("missing HTTP POST")
}

async fn read_post(
    listener: &TcpListener,
    method: &str,
    session: Option<&str>,
) -> (TcpStream, Value) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
    }
    let headers = headers.to_ascii_lowercase();
    if method != "initialize" {
        assert!(headers.starts_with("post /mcp/ "));
    }
    let mut sessions = headers
        .lines()
        .filter_map(|line| line.strip_prefix("mcp-session-id: "));
    assert_eq!(sessions.next(), session);
    assert_eq!(sessions.next(), None);
    let length = headers
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    let msg: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(msg["method"], method);
    (reader.into_inner(), msg)
}

async fn respond(mut stream: TcpStream, status: &str, headers: &str, body: &str) {
    let wire = format!(
        "HTTP/1.1 {status}\r\n{headers}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(wire.as_bytes()).await.unwrap();
}

fn url(listener: &TcpListener) -> String {
    format!(
        "http://{}/mcp?key=private-fixture",
        listener.local_addr().unwrap()
    )
}

async fn serve_handshake(listener: &TcpListener, session: Option<&str>, tool: &str) {
    let (s, init) = receive(listener, "initialize").await;
    let ack = json!({"jsonrpc":"2.0","id":init["id"],"result":{
        "protocolVersion":PROTOCOL_VERSION,"capabilities":{},"serverInfo":{"name":"mock","version":"0"}
    }});
    let header = session
        .map(|sid| format!("Mcp-Session-Id: {sid}\r\n"))
        .unwrap_or_default();
    respond(
        s,
        "200 OK",
        &format!("Content-Type: application/json\r\n{header}"),
        &ack.to_string(),
    )
    .await;
    let (s, notification) =
        receive_with_session(listener, "notifications/initialized", session).await;
    assert!(notification.get("id").is_none());
    respond(s, "202 Accepted", "", "").await;
    let (s, list) = receive_with_session(listener, "tools/list", session).await;
    let tools = json!({"jsonrpc":"2.0","id":list["id"],"result":{"tools":[{"name":tool}]}});
    respond(
        s,
        "200 OK",
        "Content-Type: application/json\r\n",
        &tools.to_string(),
    )
    .await;
}

async fn pair() -> (McpHttpClient, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = url(&listener);
    let server = async {
        let (s, _) = receive(&listener, "initialize").await;
        respond(s, "307 Temporary Redirect", "Location: /mcp/\r\n", "").await;
        serve_handshake(&listener, Some("sid-123"), "ping").await;
    };
    let (client, ()) = tokio::join!(McpHttpClient::connect(&url), server);
    let client = client.unwrap();
    assert_eq!(client.tools().len(), 1);
    assert_eq!(client.tools()[0].name, "ping");
    (client, listener)
}

#[tokio::test]
async fn test_http_connect_and_call() {
    let (client, listener) = pair().await;
    let server = async {
        let (mut s, msg) = receive(&listener, "tools/call").await;
        let id = &msg["id"];
        let text = &msg["params"]["arguments"]["text"];
        let ping = json!({"jsonrpc":"2.0","id":id,"method":"ping"});
        let reply =
            json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}});
        let wire = format!("HTTP/1.1 200 OK\r\nContent-Type: Text/Event-Stream; charset=utf-8\r\nConnection: close\r\n\r\ndata: {ping}\n\nevent: message\ndata: {reply}\n\n");
        s.write_all(wire.as_bytes()).await.unwrap();
        s // Keep the response open: the client cannot wait for EOF.
    };
    let call =
        client.call_tool_with_timeout("ping", json!({"text":"hello-http"}), Duration::from_secs(2));
    let (result, _open) = tokio::join!(call, server);
    assert_eq!(result.unwrap(), json!("hello-http"));
}

#[tokio::test]
async fn uncertain_tool_receipts_neither_replay_nor_replace_the_session() {
    let (client, listener) = pair().await;
    for case in [
        "drop",
        "empty",
        "malformed",
        "truncated",
        "stall",
        "mismatch",
        "method",
        "missing",
        "sse",
        "redirect",
        "gateway",
        "rpc",
        "tool",
        "ok",
    ] {
        let server = async {
            let (mut s, msg) = receive(&listener, "tools/call").await;
            assert_eq!(msg["params"]["arguments"]["case"], case);
            let id = msg["id"].as_u64().unwrap();
            let success = |id| {
                json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"ok"}]}})
                    .to_string()
            };
            let (status, headers, body) = match case {
                "drop" => return None,
                "stall" => return Some(s),
                "truncated" => {
                    s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{").await.unwrap();
                    return None;
                }
                "empty" => ("200 OK", "", String::new()),
                "malformed" => ("200 OK", "", "{".into()),
                "mismatch" => ("200 OK", "Mcp-Session-Id: wrong\r\n", success(id+1)),
                "method" => ("200 OK", "", json!({"jsonrpc":"2.0","id":id,"method":"ping"}).to_string()),
                "missing" => ("200 OK", "", json!({"jsonrpc":"2.0","id":id}).to_string()),
                "sse" => ("200 OK", "Content-Type: text/event-stream\r\n", format!("data: {}\n\n",success(id+1))),
                "redirect" => ("307 Temporary Redirect", "Location: /repeat\r\n", String::new()),
                "gateway" => ("502 Bad Gateway", "", success(id)),
                "rpc" => ("200 OK", "", json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"denied"}}).to_string()),
                "tool" => ("200 OK", "", json!({"jsonrpc":"2.0","id":id,"result":{"isError":true,"content":[{"type":"text","text":"denied"}]}}).to_string()),
                _ => ("200 OK", "Content-Type: application/json\r\n", success(id)),
            };
            respond(s, status, headers, &body).await;
            None
        };
        let limit = if case == "stall" {
            Duration::from_millis(150)
        } else {
            Duration::from_secs(2)
        };
        let (result, _open) = tokio::join!(
            client.call_tool_with_timeout("ping", json!({"case":case}), limit),
            server
        );
        match case {
            "ok" => assert_eq!(result.unwrap(), json!("ok")),
            "stall" => {
                assert!(matches!(result, Err(VoloError::OutcomeUnknown(e)) if e.contains("超时")))
            }
            "gateway" => {
                assert!(matches!(result, Err(VoloError::OutcomeUnknown(e)) if e.contains("502")))
            }
            "rpc" | "tool" => {
                assert!(matches!(result, Err(VoloError::Other(e)) if e.contains("denied")))
            }
            _ => assert!(
                matches!(result, Err(VoloError::OutcomeUnknown(_))),
                "{case}: {result:?}"
            ),
        }
    }
}

#[tokio::test]
async fn wrong_handshake_id_does_not_establish_a_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = url(&listener);
    let server = async {
        let (s, _) = receive(&listener, "initialize").await;
        respond(
            s,
            "200 OK",
            "Mcp-Session-Id: wrong\r\n",
            r#"{"jsonrpc":"2.0","id":99,"result":{}}"#,
        )
        .await;
    };
    let (result, ()) = tokio::join!(McpHttpClient::connect(&endpoint), server);
    assert!(
        matches!(result, Err(VoloError::Other(e)) if e.contains("匹配") && !e.contains("private-fixture"))
    );
}

#[tokio::test]
async fn local_request_failure_is_not_a_lost_reply_or_a_url_leak() {
    let (mut client, _listener) = pair().await;
    client.url = Url::parse("invalid-scheme://example.invalid/?key=private-fixture").unwrap();
    let result = client.call_tool("ping", json!({})).await;
    assert!(matches!(result, Err(VoloError::Other(e)) if !e.contains("private-fixture")));
}

// Even a success-looking body or a session header on a tool response
// cannot override its status or replace the initialized session.
async fn tool_response(stream: TcpStream, msg: &Value, status: &str) {
    let reply =
        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"ok"}]}});
    respond(
        stream,
        status,
        "Mcp-Session-Id: ignored\r\n",
        &reply.to_string(),
    )
    .await;
}

#[tokio::test]
async fn session_404_blocks_new_posts_on_that_client_only() {
    for session in [None, Some("old")] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/mcp/", listener.local_addr().unwrap());
        let (client, ()) = tokio::join!(
            McpHttpClient::connect(&endpoint),
            serve_handshake(&listener, session, "ping")
        );
        let client = client.unwrap();
        let answer = async |status: &str| {
            let (s, msg) = receive_with_session(&listener, "tools/call", session).await;
            tool_response(s, &msg, status).await;
        };
        let call = || client.call_tool("ping", json!({}));
        let (result, ()) = tokio::join!(call(), answer("404 Not Found"));
        assert!(matches!(result, Err(VoloError::OutcomeUnknown(e)) if e.contains("404")));
        if session.is_some() {
            tokio::select! {
                _ = listener.accept() => panic!("retired client posted a tool again"),
                result = call() => assert!(matches!(result, Err(VoloError::Other(_)))),
            }
        } else {
            let (result, ()) = tokio::join!(call(), answer("200 OK"));
            assert_eq!(result.unwrap(), "ok");
        }
    }
}

#[tokio::test]
async fn session_replacement_is_shared_and_late_replies_stay_with_the_old_client() {
    use crate::ai::mcp::McpRegistry;
    use crate::core::config::McpServerConfig;
    use std::collections::HashMap;

    for late_status in ["404 Not Found", "200 OK"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = McpRegistry::new();
        let config = McpServerConfig {
            command: String::new(),
            args: vec![],
            env: HashMap::new(),
            url: format!("http://{}/mcp/", listener.local_addr().unwrap()),
            enabled: true,
        };
        let servers = HashMap::from([("test".into(), config)]);
        let start = || registry.connect_all(&servers);
        tokio::join!(start(), serve_handshake(&listener, Some("old"), "ping"));

        let call = || registry.call("mcp__test__ping", json!({}));
        let mut late = Box::pin(call());
        let (held, original) = tokio::select! {
            request = receive_with_session(&listener, "tools/call", Some("old")) => request,
            _ = &mut late => panic!("first call finished before the reply"),
        };
        let expire = async {
            let (s, msg) = receive_with_session(&listener, "tools/call", Some("old")).await;
            assert_ne!(msg["id"], original["id"]);
            tool_response(s, &msg, "404 Not Found").await;
        };
        let (result, ()) = tokio::join!(call(), expire);
        assert!(matches!(result, Err(VoloError::OutcomeUnknown(_))));
        assert!(registry.specs().is_empty());

        // The next POST must be a fresh initialize with no old session,
        // not a replay. Four simultaneous starts share the refreshed list.
        tokio::join!(
            start(),
            start(),
            start(),
            start(),
            serve_handshake(&listener, Some("fresh"), "pong")
        );
        tool_response(held, &original, late_status).await;
        if late_status == "200 OK" {
            assert_eq!(late.await.unwrap(), "ok");
        } else {
            assert!(matches!(late.await, Err(VoloError::OutcomeUnknown(_))));
        }
        let specs = registry.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "mcp__test__pong");
        let succeed = async {
            let (s, msg) = receive_with_session(&listener, "tools/call", Some("fresh")).await;
            assert_eq!(msg["params"]["name"], "pong");
            tool_response(s, &msg, "200 OK").await;
        };
        let (result, ()) = tokio::join!(registry.call("mcp__test__pong", json!({})), succeed);
        assert_eq!(result.unwrap(), "ok");
    }
}

#[tokio::test]
async fn cold_workflow_setup_keeps_all_matching_aliases_and_skips_unrelated_servers() {
    use crate::ai::mcp::McpRegistry;
    use crate::core::config::McpServerConfig;
    use std::collections::HashMap;

    let bind = || TcpListener::bind("127.0.0.1:0");
    let first = bind().await.unwrap();
    let second = bind().await.unwrap();
    let unrelated = bind().await.unwrap();
    let config = |listener: &TcpListener, enabled| McpServerConfig {
        command: String::new(),
        args: vec![],
        env: HashMap::new(),
        url: format!("http://{}/mcp/", listener.local_addr().unwrap()),
        enabled,
    };
    let servers = HashMap::from([
        ("team.ops".into(), config(&first, true)),
        ("team_ops".into(), config(&second, true)),
        ("team ops".into(), config(&unrelated, false)),
        ("team_ops_extra".into(), config(&unrelated, true)),
    ]);
    let registry = McpRegistry::new();
    let names = ["mcp__team_ops__read_raw", "mcp__team_ops__list__versions"];
    let setup = || registry.connect_for_tools(names.into_iter(), || servers.clone());
    // Separate setup callers share the same two cold handshakes, in either order.
    tokio::select! {
        biased;
        _ = unrelated.accept() => panic!("unexpected workflow connection"),
        _ = async {
            tokio::join!(
                setup(), setup(),
                serve_handshake(&first, Some("sid-123"), "read.raw"),
                serve_handshake(&second, Some("sid-123"), "list__versions")
            );
        } => {}
    }
    assert_eq!(registry.connection_count(), 2);
    for (name, listener, raw) in [
        (names[0], &first, "read.raw"),
        (names[1], &second, "list__versions"),
    ] {
        let server = async {
            let (s, msg) = receive(listener, "tools/call").await;
            assert_eq!(msg["params"]["name"], raw);
            tool_response(s, &msg, "200 OK").await;
        };
        let (result, ()) = tokio::join!(registry.call(name, json!({})), server);
        assert_eq!(result.unwrap(), "ok");
    }
    // Later discovery still starts the remaining enabled service.
    tokio::join!(
        registry.connect_all(&servers),
        serve_handshake(&unrelated, Some("sid-123"), "extra")
    );
    assert_eq!(registry.connection_count(), 3);
}
