use serde_json::{json, Value};

use crate::error::{Result, VoloError};

/// 握手采用的 MCP 协议版本。
pub(super) const PROTOCOL_VERSION: &str = "2024-11-05";

/// MCP server 暴露的工具（原始名，未经 sanitize）。
#[derive(Debug, Clone)]
pub struct McpToolInfo {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
}

/// 从 JSON-RPC 响应消息提取 result / error。
pub(super) fn rpc_outcome(msg: &Value) -> Result<Value> {
    if let Some(error) = msg.get("error") {
        return Err(VoloError::Other(format!(
            "MCP error {}: {}",
            error["code"],
            error["message"].as_str().unwrap_or("未知错误")
        )));
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

/// 解析 tools/list 的 result 为工具信息数组。
pub(super) fn parse_tools_list(result: &Value) -> Vec<McpToolInfo> {
    result
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    let name = tool.get("name")?.as_str()?.to_string();
                    Some(McpToolInfo {
                        name,
                        description: tool
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        input_schema: tool
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 从 tools/call 的 result 提取 text 类型 content 拼接；isError 为 true 时返回 Err。
fn extract_tool_text(result: &Value, name: &str) -> Result<Value> {
    // Empty and non-text content are legal. Don't turn missing content
    // or a malformed error flag into an empty success or a retry.
    let invalid = || VoloError::OutcomeUnknown("MCP 工具结果格式无效".into());
    let is_error = match result.get("isError") {
        None => false,
        Some(value) => value.as_bool().ok_or_else(invalid)?,
    };
    let mut parts = Vec::new();
    for item in result["content"].as_array().ok_or_else(invalid)? {
        if item["type"].as_str().ok_or_else(invalid)? == "text" {
            parts.push(item["text"].as_str().ok_or_else(invalid)?);
        }
    }
    let text = parts.join("\n");
    if is_error {
        return Err(VoloError::Other(format!(
            "MCP 工具 {} 执行失败: {}",
            name, text
        )));
    }
    Ok(Value::String(text))
}

/// Both transports have already matched the response ID. Only an explicit
/// rejection may take the ordinary (potentially retryable) error path.
pub(super) fn tool_reply(msg: &Value, name: &str) -> Result<Value> {
    if msg["jsonrpc"] != "2.0" {
        return Err(VoloError::OutcomeUnknown("MCP 工具响应版本无效".into()));
    }
    match (msg.get("result"), msg.get("error")) {
        (Some(result), None) => extract_tool_text(result, name),
        (None, Some(error)) if error["code"].is_i64() && error["message"].is_string() => {
            rpc_outcome(msg)
        }
        _ => Err(VoloError::OutcomeUnknown("MCP 工具响应缺少明确结果".into())),
    }
}

pub(super) fn matches_response(msg: &Value, id: u64) -> bool {
    msg.get("method").is_none() && msg["id"].as_u64() == Some(id)
}

/// Consume complete SSE events, not individual lines or HTTP chunks.
/// Stop on the reply even if the peer leaves the stream open.
#[derive(Default)]
pub(super) struct SseReply {
    line: Vec<u8>,
    data: Vec<u8>,
    after_cr: bool,
}

impl SseReply {
    pub(super) fn push(&mut self, chunk: &[u8], id: u64) -> Option<Value> {
        for &byte in chunk {
            let crlf = self.after_cr && byte == b'\n';
            self.after_cr = byte == b'\r';
            if crlf {
                continue;
            }
            if !matches!(byte, b'\r' | b'\n') {
                self.line.push(byte);
                continue;
            }
            if self.line.is_empty() {
                if self.data.is_empty() {
                    continue;
                }
                let event = serde_json::from_slice::<Value>(&self.data);
                self.data.clear();
                if let Some(msg) = event.ok().filter(|msg| matches_response(msg, id)) {
                    return Some(msg);
                }
            } else {
                let line = self
                    .line
                    .strip_prefix(b"\xef\xbb\xbf")
                    .unwrap_or(&self.line);
                if let Some(data) = line.strip_prefix(b"data:") {
                    self.data.extend_from_slice(data);
                    self.data.push(b'\n');
                }
                self.line.clear();
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_outcome_returns_result_error_or_null() {
        assert_eq!(
            rpc_outcome(&json!({ "id": 1, "result": { "ok": true } })).unwrap(),
            json!({ "ok": true })
        );
        let err = rpc_outcome(&json!({
            "id": 1,
            "error": { "code": -32601, "message": "missing" }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("missing"));
        assert_eq!(rpc_outcome(&json!({ "id": 1 })).unwrap(), Value::Null);
    }

    #[test]
    fn tools_list_defaults_schema_and_skips_invalid_entries() {
        let tools = parse_tools_list(&json!({
            "tools": [
                {
                    "name": "echo",
                    "description": "Echo input",
                    "inputSchema": { "type": "object" }
                },
                { "name": "fallback" },
                { "description": "missing name" }
            ]
        }));
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].description.as_deref(), Some("Echo input"));
        assert_eq!(tools[1].input_schema["type"], "object");
    }

    #[test]
    fn tool_text_joins_text_content_and_surfaces_errors() {
        let result = extract_tool_text(
            &json!({
                "content": [
                    { "type": "text", "text": "one" },
                    { "type": "image", "data": "ignored" },
                    { "type": "text", "text": "two" }
                ]
            }),
            "echo",
        )
        .unwrap();
        assert_eq!(result, Value::String("one\ntwo".to_string()));

        let err = extract_tool_text(
            &json!({
                "isError": true,
                "content": [{ "type": "text", "text": "boom" }]
            }),
            "fail",
        )
        .unwrap_err();
        assert!(err.to_string().contains("boom"));
    }

    #[test]
    fn sse_response_selects_matching_id() {
        let body = "event: message\n\
                    data: {\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{\"skip\":true}}\n\
                    \n\
                    data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"ok\":true}}\n\n";
        let msg = SseReply::default().push(body.as_bytes(), 2).unwrap();
        assert_eq!(rpc_outcome(&msg).unwrap(), json!({ "ok": true }));
        assert!(SseReply::default().push(body.as_bytes(), 99).is_none());
    }

    #[test]
    fn sse_matches_whole_events_across_every_byte_boundary() {
        let stream = concat!(
            "\u{feff}: keepalive\r\n\r\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\r\n\r\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":2,\r\n",
            "data: \"result\":{\"content\":[{\"type\":\"text\",\"text\":\"完成\"}]}}\r\n"
        );
        let mut parser = SseReply::default();
        for byte in stream.as_bytes() {
            assert!(parser.push(&[*byte], 2).is_none());
        }
        // A complete JSON line without a terminating blank line is not an event.
        let msg = parser.push(b"\r\n", 2).unwrap();
        assert_eq!(tool_reply(&msg, "ping").unwrap(), json!("完成"));
    }

    #[test]
    fn tool_reply_distinguishes_empty_content_from_an_incomplete_receipt() {
        let empty = json!({"jsonrpc":"2.0","result":{"content":[]}});
        assert_eq!(tool_reply(&empty, "ping").unwrap(), json!(""));
        for msg in [
            json!({"jsonrpc":"1.0","result":{"content":[]}}),
            json!({"jsonrpc":"2.0","result":{}}),
            json!({"jsonrpc":"2.0","result":{"content":"bad"}}),
            json!({"jsonrpc":"2.0","result":{"content":[],"isError":"false"}}),
            json!({"jsonrpc":"2.0","result":{"content":[{"type":"text"}]}}),
            json!({"jsonrpc":"2.0","error":{"code":"-1","message":"bad"}}),
            json!({"jsonrpc":"2.0","error":{"code":-1,"message":"bad"},"result":{"content":[]}}),
        ] {
            assert!(matches!(
                tool_reply(&msg, "ping"),
                Err(VoloError::OutcomeUnknown(_))
            ));
        }
    }
}
