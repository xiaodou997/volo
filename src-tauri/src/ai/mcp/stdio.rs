use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::warn;

use crate::error::{Result, VoloError};

use super::protocol::{parse_tools_list, rpc_outcome, tool_reply, McpToolInfo, PROTOCOL_VERSION};
use super::{CALL_TIMEOUT, CONNECT_TIMEOUT};

#[derive(Default)]
struct Replies {
    closed: bool,
    waiting: HashMap<u64, oneshot::Sender<Value>>,
}

// Removing on normal response alone leaks a sender when a caller times
// out or drops its future and the server never replies.
struct Pending<'a> {
    replies: &'a Mutex<Replies>,
    id: u64,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Ok(mut replies) = self.replies.lock() {
            replies.waiting.remove(&self.id);
        }
    }
}

/// 一条 MCP stdio 连接：写端 + pending 分发表；读端由后台 task 消费。
///
/// 泛型化以便测试用 tokio::io::duplex 模拟 server；R 只出现在 connect 参数里，
/// 经 PhantomData<fn() -> R> 保留类型信息（不影响 Send/Sync 自动推导）。
pub struct McpConnection<R, W> {
    writer: tokio::sync::Mutex<Option<W>>,
    pending: Arc<Mutex<Replies>>,
    next_id: AtomicU64,
    tools: Vec<McpToolInfo>,
    reader_task: tokio::task::JoinHandle<()>,
    _reader: PhantomData<fn() -> R>,
}

impl<R, W> Drop for McpConnection<R, W> {
    fn drop(&mut self) {
        // The peer may keep stdout open even after we drop the writer.
        self.reader_task.abort();
    }
}

impl<R, W> McpConnection<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send,
{
    /// 建立连接：initialize 握手 → notifications/initialized → tools/list（默认 10s 超时）。
    pub async fn connect(reader: R, writer: W) -> Result<Self> {
        Self::connect_with_timeout(reader, writer, CONNECT_TIMEOUT).await
    }

    /// 同 connect，超时可注入（测试用）。
    pub async fn connect_with_timeout(
        reader: R,
        writer: W,
        handshake_timeout: Duration,
    ) -> Result<Self> {
        timeout(handshake_timeout, Self::handshake(reader, writer))
            .await
            .map_err(|_| {
                VoloError::Other(format!(
                    "MCP 握手超时（{} 秒）",
                    handshake_timeout.as_secs()
                ))
            })?
    }

    async fn handshake(reader: R, writer: W) -> Result<Self> {
        let pending = Arc::new(Mutex::new(Replies::default()));

        // 后台读循环：只分发 response（有 id 且无 method）；
        // server 主动发的 request/notification 忽略。读到 EOF 后 fail 所有 pending。
        let pending_reader = pending.clone();
        let reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                            warn!("MCP: 无法解析的消息行");
                            continue;
                        };
                        if msg.get("method").is_some() {
                            continue;
                        }
                        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                            continue;
                        };
                        let tx = pending_reader
                            .lock()
                            .ok()
                            .and_then(|mut pending| pending.waiting.remove(&id));
                        let Some(tx) = tx else {
                            warn!("MCP: 未知响应 id: {}", id);
                            continue;
                        };
                        let _ = tx.send(msg);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("MCP: 读 stdio 失败: {}", e);
                        break;
                    }
                }
            }

            if let Ok(mut pending) = pending_reader.lock() {
                pending.closed = true;
                pending.waiting.clear();
            }
        });

        let mut conn = Self {
            reader_task,
            writer: tokio::sync::Mutex::new(Some(writer)),
            pending,
            next_id: AtomicU64::new(1),
            tools: Vec::new(),
            _reader: PhantomData,
        };

        conn.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "volo",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }),
        )
        .await?;

        conn.notify("notifications/initialized", json!({})).await?;

        let result = conn.request("tools/list", json!({})).await?;
        conn.tools = parse_tools_list(&result);
        Ok(conn)
    }

    /// 调用工具：tools/call（默认 30s 超时）。
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        self.call_tool_with_timeout(name, arguments, CALL_TIMEOUT)
            .await
    }

    /// 同 call_tool，超时可注入（测试用）。
    pub async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        call_timeout: Duration,
    ) -> Result<Value> {
        // A timeout while queued for the writer is a known non-dispatch.
        // Once writing starts, losing the reply cannot prove non-execution.
        let mut started = false;
        let exchange = self.exchange(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
            Some(&mut started),
        );
        let result = timeout(call_timeout, exchange).await.unwrap_or_else(|_| {
            Err(VoloError::Other(format!(
                "MCP 工具 {} 调用超时（{} 秒）",
                name,
                call_timeout.as_secs()
            )))
        });
        let msg = result.map_err(|error| {
            if started {
                VoloError::OutcomeUnknown(error.to_string())
            } else {
                error
            }
        })?;
        tool_reply(&msg, name)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        rpc_outcome(&self.exchange(method, params, None).await?)
    }

    // Return the matched envelope. Keep transport failure distinct from
    // an explicit error until the caller knows whether this was a tool.
    async fn exchange(
        &self,
        method: &str,
        params: Value,
        started: Option<&mut bool>,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        });
        let (tx, rx) = oneshot::channel();
        let mut writer = self.writer.lock().await;
        {
            let mut replies = self
                .pending
                .lock()
                .map_err(|_| VoloError::Other("MCP 连接状态不可用".into()))?;
            if replies.closed {
                return Err(VoloError::Other("MCP 连接已断开".into()));
            }
            replies.waiting.insert(id, tx);
        }
        let _pending = Pending {
            replies: &self.pending,
            id,
        };
        Self::write_line(&mut writer, &msg, started).await?;
        drop(writer);
        rx.await
            .map_err(|_| VoloError::Other("MCP 连接已断开".into()))
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let mut writer = self.writer.lock().await;
        Self::write_line(&mut writer, &msg, None).await
    }

    async fn write_line(
        slot: &mut Option<W>,
        msg: &Value,
        started: Option<&mut bool>,
    ) -> Result<()> {
        let mut line = serde_json::to_string(msg)?;
        line.push('\n');
        // A cancelled first write leaves the stream usable. After the
        // first byte, don't put a truncated frame back into circulation.
        let writer = slot
            .as_mut()
            .ok_or_else(|| VoloError::Other("MCP 写入通道已关闭".into()))?;
        let written = match writer.write(line.as_bytes()).await {
            Ok(0) => {
                *slot = None;
                return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
            }
            Ok(n) => n,
            Err(error) => {
                *slot = None;
                return Err(error.into());
            }
        };
        if let Some(started) = started {
            *started = true;
        }
        let mut writer = slot.take().expect("writer is exclusively locked");
        writer.write_all(&line.as_bytes()[written..]).await?;
        writer.flush().await?;
        *slot = Some(writer);
        Ok(())
    }

    // A busy writer may temporarily own the stream. If it was actually
    // lost mid-frame, allow other dispatched requests to drain before
    // replacing the child. A slow or missing reply alone is not EOF.
    pub(super) fn retired(&self) -> bool {
        let Ok(replies) = self.pending.lock() else {
            return true;
        };
        replies.closed
            || (replies.waiting.is_empty()
                && self.writer.try_lock().is_ok_and(|writer| writer.is_none()))
    }

    /// 已握手拿到的工具列表。
    pub fn tools(&self) -> &[McpToolInfo] {
        &self.tools
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, split, DuplexStream, Lines, ReadHalf, WriteHalf};

    type Client = McpConnection<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>>;
    type Input = Lines<BufReader<ReadHalf<DuplexStream>>>;

    async fn next(input: &mut Input) -> Value {
        let line = timeout(Duration::from_secs(3), input.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn pair() -> (Arc<Client>, Input, WriteHalf<DuplexStream>) {
        let (client, server) = duplex(1024);
        let (rx, tx) = split(client);
        let (r, mut w) = split(server);
        let mut lines = BufReader::new(r).lines();
        let handshake = async {
            for method in ["initialize", "notifications/initialized", "tools/list"] {
                let msg = next(&mut lines).await;
                assert_eq!(msg["method"], method);
                if let Some(id) = msg.get("id") {
                    let reply = json!({"jsonrpc":"2.0","id":id,"result":{"tools":[]}});
                    w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
            }
        };
        let (client, ()) = tokio::join!(Client::connect(rx, tx), handshake);
        (Arc::new(client.unwrap()), lines, w)
    }

    #[tokio::test]
    async fn lost_reply_is_unknown_and_late_response_cannot_complete_another_call() {
        let (client, mut lines, mut writer) = pair().await;
        let first = client.call_tool_with_timeout("counter", json!({}), Duration::from_millis(50));
        let (result, request) = tokio::join!(first, next(&mut lines));
        assert!(matches!(result, Err(VoloError::OutcomeUnknown(_))));
        assert!(client.pending.lock().unwrap().waiting.is_empty());

        assert!(!client.retired());
        let respond = async {
            let second = next(&mut lines).await;
            assert_ne!(request["id"], second["id"]);
            for (id, text) in [(&request["id"], "late"), (&second["id"], "current")] {
                let msg = json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}});
                writer
                    .write_all(format!("{msg}\n").as_bytes())
                    .await
                    .unwrap();
            }
        };
        let (ok, ()) = tokio::join!(client.call_tool("second", json!({})), respond);
        assert_eq!(ok.unwrap(), json!("current"));
        assert!(client.pending.lock().unwrap().waiting.is_empty());
    }

    #[tokio::test]
    async fn cancelled_call_unregisters_only_its_own_id_and_eof_is_unknown() {
        let (client, mut lines, mut writer) = pair().await;
        let spawn = || {
            let c = client.clone();
            tokio::spawn(async move { c.call_tool("counter", json!({})).await })
        };
        let first = spawn();
        let _ = next(&mut lines).await;
        let other = spawn();
        let other_id = next(&mut lines).await["id"].as_u64().unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        {
            let pending = client.pending.lock().unwrap();
            assert_eq!(pending.waiting.len(), 1);
            assert!(pending.waiting.contains_key(&other_id));
        }
        // Closing just the write half of a split duplex stream needs shutdown.
        writer.shutdown().await.unwrap();
        assert!(matches!(
            other.await.unwrap(),
            Err(VoloError::OutcomeUnknown(_))
        ));
        assert!(client.pending.lock().unwrap().waiting.is_empty());
        assert!(client.retired());
        assert!(matches!(
            client.call_tool("after-eof", json!({})).await,
            Err(VoloError::Other(_))
        ));
    }

    #[tokio::test]
    async fn malformed_ack_is_not_a_success_or_a_retryable_error() {
        let (client, mut lines, mut writer) = pair().await;
        for mut msg in [
            json!({}),
            json!({"error":null}),
            json!({"result":{}, "error":{"code":-32603, "message":"ambiguous"}}),
        ] {
            let respond = async {
                msg["jsonrpc"] = json!("2.0");
                msg["id"] = next(&mut lines).await["id"].clone();
                writer
                    .write_all(format!("{msg}\n").as_bytes())
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(client.call_tool("counter", json!({})), respond);
            assert!(matches!(result, Err(VoloError::OutcomeUnknown(_))));
        }
    }

    #[tokio::test]
    async fn writer_queue_timeout_is_unsent_and_partial_lines_are_not_reused() {
        let (client, _lines, _writer) = pair().await;
        let short = Duration::from_millis(30);
        let held = client.writer.lock().await;
        let err = client
            .call_tool_with_timeout("queued", json!({}), short)
            .await
            .unwrap_err();
        assert!(matches!(err, VoloError::Other(_)));
        assert!(client.pending.lock().unwrap().waiting.is_empty());
        assert!(!client.retired());
        drop(held);
        // No reader drains the 1 KiB pipe. This JSON line cannot fit.
        let err = client
            .call_tool_with_timeout("partial", json!({"body":"x".repeat(4096)}), short)
            .await
            .unwrap_err();
        assert!(matches!(err, VoloError::OutcomeUnknown(_)));
        assert!(client.writer.lock().await.is_none());
        assert!(client.retired());
        assert!(matches!(
            client.call_tool("next", json!({})).await,
            Err(VoloError::Other(_))
        ));
        assert!(client.pending.lock().unwrap().waiting.is_empty());
    }

    #[tokio::test]
    async fn a_broken_writer_does_not_retire_an_outstanding_reply() {
        let (client, mut lines, mut writer) = pair().await;
        let server = async {
            let request = next(&mut lines).await;
            let result = client
                .call_tool_with_timeout(
                    "partial",
                    json!({"body":"x".repeat(4096)}),
                    Duration::from_millis(50),
                )
                .await;
            assert!(matches!(result, Err(VoloError::OutcomeUnknown(_))));
            assert!(!client.retired());
            let msg = json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":[]}});
            writer
                .write_all(format!("{msg}\n").as_bytes())
                .await
                .unwrap();
        };
        let (first, ()) = tokio::join!(client.call_tool("first", json!({})), server);
        assert_eq!(first.unwrap(), json!(""));
        assert!(client.retired());
    }

    #[tokio::test]
    async fn broken_pipe_before_first_byte_retires_without_claiming_dispatch() {
        let (stream, peer) = duplex(64);
        drop(peer);
        let mut slot = Some(stream);
        let mut started = false;
        let result =
            McpConnection::<DuplexStream, _>::write_line(&mut slot, &json!({}), Some(&mut started))
                .await;
        assert!(result.is_err());
        assert!(!started);
        assert!(slot.is_none());
    }

    #[tokio::test]
    async fn dropping_client_stops_reader_even_if_peer_holds_stdout_open() {
        let (client, _input, _writer) = pair().await;
        let state = Arc::downgrade(&client.pending);
        drop(client);
        timeout(Duration::from_secs(2), async {
            while state.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached reader retained the connection state");
    }
}
