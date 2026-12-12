//! JSON-RPC / MCP message types and the protocol pieces shared by all
//! transports.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Serialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: &'static str,
    pub id: u64,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    pub fn new(id: u64, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            method: method.into(),
            params,
        }
    }
}

/// A notification (no id, no reply expected).
pub fn notification(method: &str, params: Option<Value>) -> Value {
    let mut v = json!({"jsonrpc": "2.0", "method": method});
    if let Some(p) = params {
        v["params"] = p;
    }
    v
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
}

/// Something the server sent.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    /// Reply to one of our requests.
    Response {
        id: Option<u64>,
        result: Result<Value, JsonRpcError>,
    },
    /// The server asks us something (e.g. ping); needs a reply.
    Request { id: Value, method: String },
    /// Log messages, progress, list_changed, ...
    Notification { method: String, params: Value },
}

pub fn classify(v: &Value) -> Option<Incoming> {
    let method = v.get("method").and_then(Value::as_str);
    let id = v.get("id").filter(|i| !i.is_null());
    match (method, id) {
        (Some(m), Some(id)) => Some(Incoming::Request {
            id: id.clone(),
            method: m.to_string(),
        }),
        (Some(m), None) => Some(Incoming::Notification {
            method: m.to_string(),
            params: v.get("params").cloned().unwrap_or(Value::Null),
        }),
        (None, _) if v.get("result").is_some() || v.get("error").is_some() => {
            let id = id.and_then(|i| {
                i.as_u64()
                    .or_else(|| i.as_str().and_then(|s| s.parse().ok()))
            });
            let result = match v.get("error").filter(|e| !e.is_null()) {
                Some(e) => Err(serde_json::from_value(e.clone()).unwrap_or(JsonRpcError {
                    code: 0,
                    message: e.to_string(),
                })),
                None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
            };
            Some(Incoming::Response { id, result })
        }
        _ => None,
    }
}

/// Our reply to a server request: ping is answered, anything else is
/// "method not found".
pub fn reply_to(id: &Value, method: &str) -> Value {
    if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": id,
               "error": {"code": -32601, "message": format!("chatus does not support {method}")}})
    }
}

/// A readable line for a notification (for the server log).
pub fn describe_notification(method: &str, params: &Value) -> String {
    let msg = params
        .get("data")
        .and_then(|d| {
            d.get("message")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| d.as_str().map(String::from))
        })
        .unwrap_or_else(|| params.to_string());
    let level = params.get("level").and_then(Value::as_str).unwrap_or("");
    format!("{method} {level} {msg}").trim().to_string()
}

pub fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {"name": "chatus", "version": env!("CARGO_PKG_VERSION")}
    })
}

#[derive(Debug, Deserialize, Clone)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(rename = "inputSchema", default = "empty_schema")]
    pub input_schema: Value,
}

fn empty_schema() -> Value {
    json!({"type": "object", "properties": {}})
}

#[derive(Debug, Deserialize)]
pub struct McpToolsResult {
    pub tools: Vec<McpToolInfo>,
    #[serde(rename = "nextCursor", default)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct McpCallResult {
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(rename = "isError", default)]
    pub is_error: bool,
    #[serde(rename = "structuredContent", default)]
    pub structured: Option<Value>,
}

/// Text for the model from a tools/call result; Err when the tool reported
/// an error (its text is the error message).
pub fn render_call_result(result: Value) -> Result<String> {
    let r: McpCallResult = serde_json::from_value(result)?;
    let mut parts: Vec<String> = r
        .content
        .iter()
        .map(
            |c| match c.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => c
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                // a picture is kept for the model (api/media.rs: sent as an image_url part to vision servers)
                "image" => match crate::api::media::save(
                    c.get("data").and_then(Value::as_str).unwrap_or(""),
                    c.get("mimeType").and_then(Value::as_str).unwrap_or(""),
                ) {
                    Ok(mark) => mark,
                    Err(e) => format!("[image content, not shown: {e}]"),
                },
                "audio" => format!(
                    "[{} content ({}), not shown]",
                    c["type"].as_str().unwrap_or(""),
                    c.get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown type")
                ),
                "resource" => {
                    let res = &c["resource"];
                    res.get("text")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| {
                            format!(
                                "[resource {}]",
                                res.get("uri").and_then(Value::as_str).unwrap_or("?")
                            )
                        })
                }
                "resource_link" => format!(
                    "[resource link: {}]",
                    c.get("uri").and_then(Value::as_str).unwrap_or("?")
                ),
                other => format!("[{other} content, not shown]"),
            },
        )
        .collect();
    if parts.iter().all(|p| p.trim().is_empty())
        && let Some(s) = &r.structured
    {
        parts = vec![s.to_string()];
    }
    let text = parts.join("\n");
    if r.is_error {
        bail!(
            "{}",
            if text.trim().is_empty() {
                "tool reported an error"
            } else {
                text.trim()
            }
        );
    }
    Ok(if text.trim().is_empty() {
        "(no output)".into()
    } else {
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_jsonrpc_request() {
        let json = serde_json::to_value(JsonRpcRequest::new(1, "tools/list", None)).unwrap();
        assert_eq!(json["jsonrpc"], "2.0");
        assert_eq!(json["id"], 1);
        assert!(json.get("params").is_none());
        assert!(
            notification("notifications/initialized", None)
                .get("id")
                .is_none()
        );
    }

    #[test]
    fn classifies_messages() {
        let log = json!({"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","data":{"message":"connected"}}});
        match classify(&log).unwrap() {
            Incoming::Notification { method, params } => assert_eq!(
                describe_notification(&method, &params),
                "notifications/message info connected"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            classify(&json!({"jsonrpc":"2.0","id":3,"result":{"ok":1}})),
            Some(Incoming::Response {
                id: Some(3),
                result: Ok(json!({"ok":1}))
            })
        );
        assert_eq!(
            classify(&json!({"jsonrpc":"2.0","id":"4","error":{"code":-1,"message":"bad"}})),
            Some(Incoming::Response {
                id: Some(4),
                result: Err(JsonRpcError {
                    code: -1,
                    message: "bad".into()
                })
            })
        );
        assert!(matches!(
            classify(&json!({"jsonrpc":"2.0","id":9,"method":"ping"})),
            Some(Incoming::Request { .. })
        ));
        assert_eq!(classify(&json!({"x":1})), None);
        assert_eq!(reply_to(&json!(9), "ping")["result"], json!({}));
        assert_eq!(reply_to(&json!(9), "roots/list")["error"]["code"], -32601);
    }

    #[test]
    fn tools_result_with_cursor() {
        let r: McpToolsResult = serde_json::from_str(
            r#"{"tools":[{"name":"read","description":"Read","inputSchema":{"type":"object"}},{"name":"noschema"}],"nextCursor":"p2"}"#,
        )
        .unwrap();
        assert_eq!(r.tools.len(), 2);
        assert_eq!(r.next_cursor.as_deref(), Some("p2"));
        assert_eq!(r.tools[1].input_schema["type"], "object");
    }

    #[test]
    fn renders_call_results() {
        assert_eq!(
            render_call_result(
                json!({"content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]})
            )
            .unwrap(),
            "a\nb"
        );
        let img = render_call_result(
            json!({"content":[{"type":"image","data":"xx","mimeType":"image/png"}]}),
        )
        .unwrap();
        assert!(img.starts_with(crate::api::media::MARK), "{img}");
        let bad = render_call_result(
            json!({"content":[{"type":"image","data":"xx","mimeType":"image/svg+xml"}]}),
        )
        .unwrap();
        assert!(bad.starts_with("[image content, not shown"), "{bad}");
        let err = render_call_result(
            json!({"content":[{"type":"text","text":"rate limited"}],"isError":true}),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "rate limited");
        assert_eq!(
            render_call_result(json!({"content":[]})).unwrap(),
            "(no output)"
        );
        assert_eq!(
            render_call_result(json!({"content":[],"structuredContent":{"n":1}})).unwrap(),
            r#"{"n":1}"#
        );
        assert_eq!(
            render_call_result(json!({"content":[{"type":"resource","resource":{"uri":"file:///a","text":"body"}}]})).unwrap(),
            "body"
        );
    }
}
