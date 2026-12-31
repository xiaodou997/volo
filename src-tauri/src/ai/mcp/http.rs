use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use reqwest::{header, Response, StatusCode, Url};
use serde_json::{json, Value};
use tokio::time::timeout;

use crate::error::{Result, VoloError};

use super::protocol::{
    matches_response, parse_tools_list, rpc_outcome, tool_reply, McpToolInfo, SseReply,
    PROTOCOL_VERSION,
};
use super::{CALL_TIMEOUT, CONNECT_TIMEOUT};

/// MCP Streamable HTTP 连接。仅在 initialize 成功后绑定端点和会话。
pub struct McpHttpClient {
    url: Url,
    http: reqwest::Client,
    session_id: Option<header::HeaderValue>,
    retired: AtomicBool,
    next_id: AtomicU64,
    tools: Vec<McpToolInfo>,
}

impl McpHttpClient {
    pub async fn connect(url: &str) -> Result<Self> {
        timeout(CONNECT_TIMEOUT, Self::handshake(url))
            .await
            .map_err(|_| {
                VoloError::Other(format!(
                    "MCP HTTP 握手超时（{} 秒）",
                    CONNECT_TIMEOUT.as_secs()
                ))
            })?
    }

    async fn handshake(url: &str) -> Result<Self> {
        let mut client = Self {
            url: Url::parse(url).map_err(|_| VoloError::Other("MCP HTTP 地址无效".into()))?,
            // Never replay a tool POST, including on a 307/308 response.
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()
                .map_err(http_error)?,
            session_id: None,
            retired: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            tools: Vec::new(),
        };

        let (id, init) = client.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "volo",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }),
        );
        let mut response = client.post(&init).send().await.map_err(http_error)?;
        // Resolve canonical paths (e.g. /mcp -> /mcp/) before any session
        // exists. Never forward the session or arguments to a new endpoint.
        for _ in 0..10 {
            if !matches!(
                response.status(),
                StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
            ) {
                break;
            }
            let target = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|path| client.url.join(path).ok())
                .filter(|url| url.origin() == client.url.origin())
                .ok_or_else(|| VoloError::Other("MCP 初始化重定向无效或跨域".into()))?;
            client.url = target;
            response = client.post(&init).send().await.map_err(http_error)?;
        }
        let mut session_id = response.headers().get("mcp-session-id").cloned();
        if let Some(value) = &mut session_id {
            value.set_sensitive(true);
        }
        let init_reply = read_reply(response, id).await.map_err(VoloError::Other)?;
        handshake_result(&init_reply)?;
        client.session_id = session_id;

        client
            .notify("notifications/initialized", json!({}))
            .await?;
        let (id, list) = client.request("tools/list", json!({}));
        let response = client.post(&list).send().await.map_err(http_error)?;
        let reply = read_reply(response, id).await.map_err(VoloError::Other)?;
        client.tools = parse_tools_list(&handshake_result(&reply)?);
        Ok(client)
    }

    pub(super) fn retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        self.call_tool_with_timeout(name, arguments, CALL_TIMEOUT)
            .await
    }

    async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        limit: Duration,
    ) -> Result<Value> {
        // The caller may have acquired this client before it was retired.
        if self.retired() {
            return Err(VoloError::Other("MCP HTTP 会话已失效，请重新连接".into()));
        }
        let (id, request) = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let exchange = async {
            let response = self.post(&request).send().await.map_err(|err| {
                // With redirects disabled only a builder/connect error proves
                // this POST was not dispatched. A lost reply proves nothing.
                if err.is_builder() || err.is_connect() {
                    http_error(err)
                } else {
                    VoloError::OutcomeUnknown(request_error(err))
                }
            })?;
            // A 404 on a session-bearing POST retires only this generation.
            // Keep the original outcome unknown; never replay the tool here.
            if self.session_id.is_some() && response.status() == StatusCode::NOT_FOUND {
                self.retired.store(true, Ordering::Release);
            }
            let msg = read_reply(response, id)
                .await
                .map_err(VoloError::OutcomeUnknown)?;
            tool_reply(&msg, name)
        };
        timeout(limit, exchange).await.map_err(|_| {
            VoloError::OutcomeUnknown(format!(
                "MCP HTTP 工具 {} 调用超时（{} 秒）",
                name,
                limit.as_secs()
            ))
        })?
    }

    fn request(&self, method: &str, params: Value) -> (u64, Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        (
            id,
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let resp = self.post(&msg).send().await.map_err(http_error)?;
        if !resp.status().is_success() {
            return Err(VoloError::Other(format!(
                "MCP HTTP {}: notification {} 未被接受",
                resp.status().as_u16(),
                method
            )));
        }
        Ok(())
    }

    fn post(&self, msg: &Value) -> reqwest::RequestBuilder {
        let mut req = self
            .http
            .post(self.url.clone())
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(msg);
        if let Some(sid) = &self.session_id {
            req = req.header("mcp-session-id", sid);
        }
        req
    }

    pub fn tools(&self) -> &[McpToolInfo] {
        &self.tools
    }
}

fn handshake_result(msg: &Value) -> Result<Value> {
    let result = rpc_outcome(msg)?;
    if msg["jsonrpc"] != "2.0" || !result.is_object() {
        return Err(VoloError::Other("MCP HTTP 握手响应无效".into()));
    }
    Ok(result)
}

fn http_error(err: reqwest::Error) -> VoloError {
    VoloError::Other(request_error(err))
}

fn request_error(err: reqwest::Error) -> String {
    format!("MCP HTTP 请求失败: {}", err.without_url())
}

/// Check the HTTP status and correlation before interpreting any RPC
/// error or tool result. Diagnostics must not expose the endpoint or body.
async fn read_reply(mut response: Response, id: u64) -> std::result::Result<Value, String> {
    if response.status() != StatusCode::OK {
        return Err(format!(
            "MCP HTTP {}，未确认请求 {}",
            response.status().as_u16(),
            id
        ));
    }
    let is_sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|ct| ct.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|ct| ct.trim().eq_ignore_ascii_case("text/event-stream"));
    let read_error = |err: reqwest::Error| format!("MCP HTTP 响应读取失败: {}", err.without_url());
    if is_sse {
        let mut sse = SseReply::default();
        while let Some(chunk) = response.chunk().await.map_err(read_error)? {
            if let Some(reply) = sse.push(&chunk, id) {
                return Ok(reply);
            }
        }
    } else {
        let body = response.bytes().await.map_err(read_error)?;
        let reply: Value = serde_json::from_slice(&body)
            .map_err(|_| format!("MCP HTTP 请求 {} 的响应不是有效 JSON", id))?;
        if matches_response(&reply, id) {
            return Ok(reply);
        }
    }
    Err(format!("MCP HTTP 未收到与请求 {} 匹配的响应", id))
}

#[cfg(test)]
mod tests;
