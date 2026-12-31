use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

// Keep the mock strictly sequential: an unwanted second POST fails the
// next method/id assertion rather than disappearing in a detached task.
async fn receive(listener: &TcpListener, method: &str) -> (TcpStream, Value) {
    timeout(Duration::from_secs(5), read_post(listener, method))
        .await
        .expect("missing HTTP POST")
}

async fn read_post(listener: &TcpListener, method: &str) -> (TcpStream, Value) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
    }
    let headers = headers.to_ascii_lowercase();
    if method != "initialize" {
        assert!(headers.starts_with("post /mcp/ "));
        assert!(headers.contains("mcp-session-id: sid-123\r\n"));
    }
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

async fn pair() -> (McpHttpClient, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = url(&listener);
    let server = async {
        let (s, _) = receive(&listener, "initialize").await;
        respond(s, "307 Temporary Redirect", "Location: /mcp/\r\n", "").await;
        let (s, init) = receive(&listener, "initialize").await;
        let ack = json!({"jsonrpc":"2.0","id":init["id"],"result":{
            "protocolVersion":PROTOCOL_VERSION,"capabilities":{},"serverInfo":{"name":"mock","version":"0"}
        }});
        respond(
            s,
            "200 OK",
            "Content-Type: application/json\r\nMcp-Session-Id: sid-123\r\n",
            &ack.to_string(),
        )
        .await;
        let (s, notification) = receive(&listener, "notifications/initialized").await;
        assert!(notification.get("id").is_none());
        respond(s, "202 Accepted", "", "").await;
        let (s, list) = receive(&listener, "tools/list").await;
        let tools = json!({"jsonrpc":"2.0","id":list["id"],"result":{"tools":[{"name":"ping"}]}});
        respond(
            s,
            "200 OK",
            "Content-Type: application/json\r\n",
            &tools.to_string(),
        )
        .await;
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
