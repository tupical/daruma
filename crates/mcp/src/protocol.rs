//! JSON-RPC 2.0 wire types (subset used by MCP).

use serde::{Deserialize, Serialize};

/// JSON-RPC 2.0 request frame.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    /// Numeric or string id. `None` indicates a notification (no response).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<serde_json::Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "parse_params")]
    pub params: Option<serde_json::Value>,
}

// Validate query arguments from the original bytes before Value collapses duplicate keys.
fn parse_params<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    use serde::de::Error;
    let Some(raw) = Option::<Box<serde_json::value::RawValue>>::deserialize(d)? else {
        return Ok(None);
    };
    let params: serde_json::Value = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
    if params.get("name").and_then(|v| v.as_str()) == Some("daruma_query") {
        #[derive(Deserialize)]
        struct Call<'a> {
            #[serde(borrow)]
            arguments: &'a serde_json::value::RawValue,
        }
        let call: Call = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
        if call.arguments.get().len() > 32 * 1024 {
            return Err(D::Error::custom("query exceeds 32 KiB"));
        }
        serde_json::from_str::<daruma_api_dto::query::QueryRequest>(call.arguments.get())
            .map_err(D::Error::custom)?;
    }
    Ok(Some(params))
}

/// JSON-RPC 2.0 response frame.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// JSON-RPC 2.0 error object.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl JsonRpcResponse {
    pub fn ok(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: serde_json::Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

// Standard JSON-RPC error codes (a small subset).
pub const ERR_PARSE: i32 = -32700;
pub const ERR_INVALID_REQUEST: i32 = -32600;
pub const ERR_METHOD_NOT_FOUND: i32 = -32601;
pub const ERR_INVALID_PARAMS: i32 = -32602;
pub const ERR_INTERNAL: i32 = -32603;
