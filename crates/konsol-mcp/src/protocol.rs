//! JSON-RPC 2.0 and MCP wire types.

use serde_json::{Value, json};

/// Version advertised when the client asks for something we do not know.
pub const FALLBACK_PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Negotiate the protocol version: echo the client's version when supported.
pub fn negotiate_protocol_version(requested: Option<&str>) -> String {
    match requested {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v.to_string(),
        _ => FALLBACK_PROTOCOL_VERSION.to_string(),
    }
}

#[derive(Debug, Clone)]
pub enum RpcError {
    Parse(String),
    InvalidRequest(String),
    MethodNotFound(String),
    InvalidParams(String),
    Internal(String),
    ResourceNotFound(String),
}

impl RpcError {
    pub fn code(&self) -> i64 {
        match self {
            Self::Parse(_) => -32700,
            Self::InvalidRequest(_) => -32600,
            Self::MethodNotFound(_) => -32601,
            Self::InvalidParams(_) => -32602,
            Self::Internal(_) => -32603,
            Self::ResourceNotFound(_) => -32002,
        }
    }

    pub fn message(&self) -> String {
        let (prefix, detail) = match self {
            Self::Parse(d) => ("parse error", d),
            Self::InvalidRequest(d) => ("invalid request", d),
            Self::MethodNotFound(d) => ("method not found", d),
            Self::InvalidParams(d) => ("invalid params", d),
            Self::Internal(d) => ("internal error", d),
            Self::ResourceNotFound(d) => ("resource not found", d),
        };
        if detail.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}: {detail}")
        }
    }
}

#[derive(Debug, Clone)]
pub struct RpcRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone)]
pub enum ParsedMessage {
    Request(RpcRequest),
    Notification { method: String, params: Value },
    Response(Value),
}

/// Parse a single JSON-RPC 2.0 message (batches are not supported by the
/// current MCP spec and are rejected).
pub fn parse_message(value: Value) -> Result<ParsedMessage, RpcError> {
    let obj = value
        .as_object()
        .ok_or_else(|| RpcError::InvalidRequest("message must be a JSON object".into()))?;
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(RpcError::InvalidRequest("jsonrpc must be \"2.0\"".into()));
    }
    if let Some(method) = obj.get("method").and_then(Value::as_str) {
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        if !(params.is_object() || params.is_null()) {
            return Err(RpcError::InvalidParams("params must be an object".into()));
        }
        return match obj.get("id") {
            Some(id) => Ok(ParsedMessage::Request(RpcRequest {
                id: id.clone(),
                method: method.to_string(),
                params,
            })),
            None => Ok(ParsedMessage::Notification {
                method: method.to_string(),
                params,
            }),
        };
    }
    if obj.contains_key("result") || obj.contains_key("error") {
        return Ok(ParsedMessage::Response(value));
    }
    Err(RpcError::InvalidRequest(
        "message has neither method nor result/error".into(),
    ))
}

pub fn response_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn response_error(id: Value, err: &RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": err.code(), "message": err.message()}})
}

pub fn raw_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

/// Result of a `tools/call`. Tool failures are reported in-band with
/// `isError: true`, execution errors are JSON-RPC errors.
#[derive(Debug, Clone)]
pub struct ToolCallResult {
    pub text: String,
    pub structured: Option<Value>,
    pub is_error: bool,
}

impl ToolCallResult {
    pub fn ok(value: Value) -> Self {
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        let structured = if value.is_object() {
            Some(value)
        } else {
            Some(json!({ "value": value }))
        };
        Self {
            text,
            structured,
            is_error: false,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            text: message.into(),
            structured: None,
            is_error: true,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut out = json!({
            "content": [{"type": "text", "text": self.text}],
            "isError": self.is_error,
        });
        if !self.is_error
            && let Some(structured) = &self.structured
        {
            out["structuredContent"] = structured.clone();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_versions() {
        assert_eq!(negotiate_protocol_version(Some("2025-06-18")), "2025-06-18");
        assert_eq!(
            negotiate_protocol_version(Some("1999-01-01")),
            FALLBACK_PROTOCOL_VERSION
        );
        assert_eq!(negotiate_protocol_version(None), FALLBACK_PROTOCOL_VERSION);
    }

    #[test]
    fn classifies_requests_and_notifications() {
        let req = parse_message(json!({"jsonrpc":"2.0","id":1,"method":"ping"})).unwrap();
        assert!(matches!(req, ParsedMessage::Request(r) if r.id == json!(1)));
        let note =
            parse_message(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).unwrap();
        assert!(matches!(note, ParsedMessage::Notification { .. }));
        assert!(parse_message(json!({"id":1})).is_err());
        assert!(parse_message(json!({"jsonrpc":"1.0","id":1,"method":"ping"})).is_err());
    }

    #[test]
    fn tool_result_shapes() {
        let ok = ToolCallResult::ok(json!({"a": 1}));
        let v = ok.to_value();
        assert_eq!(v["isError"], json!(false));
        assert_eq!(v["structuredContent"]["a"], json!(1));
        let err = ToolCallResult::error("boom").to_value();
        assert_eq!(err["isError"], json!(true));
        assert!(err.get("structuredContent").is_none());
    }
}
