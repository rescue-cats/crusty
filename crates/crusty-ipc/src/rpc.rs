use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{IpcError, RpcError};

/// JSON-RPC version tag required on every wire frame.
pub const JSONRPC_VERSION: &str = "2.0";

/// JSON-RPC 2.0 request/response correlation ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Int(i64),
    Str(String),
}

impl From<i64> for RequestId {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<u64> for RequestId {
    fn from(v: u64) -> Self {
        Self::Int(v as i64)
    }
}

impl From<String> for RequestId {
    fn from(v: String) -> Self {
        Self::Str(v)
    }
}

impl From<&str> for RequestId {
    fn from(v: &str) -> Self {
        Self::Str(v.to_string())
    }
}

/// JSON-RPC 2.0 Request (client -> daemon).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: RequestId,
    pub method: String,
    #[serde(default = "default_params")]
    pub params: Value,
}

impl RpcRequest {
    pub fn typed<P: Serialize>(
        id: impl Into<RequestId>,
        method: impl Into<String>,
        params: &P,
    ) -> Result<Self, IpcError> {
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            method: method.into(),
            params: serde_json::to_value(params)?,
        })
    }

    #[must_use]
    pub fn new(id: impl Into<RequestId>, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 Response (daemon -> client).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: RequestId,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some_value"
    )]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// Preserves explicit `"result": null` as `Some(Value::Null)` instead of `None`.
fn deserialize_some_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

impl RpcResponse {
    pub fn ok<R: Serialize>(id: RequestId, result: &R) -> Result<Self, IpcError> {
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id,
            result: Some(serde_json::to_value(result)?),
            error: None,
        })
    }

    #[must_use]
    pub fn err(id: RequestId, error: RpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// JSON-RPC 2.0 Notification (no `id`; used for daemon -> client push events).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default = "default_params")]
    pub params: Value,
}

impl RpcNotification {
    pub fn typed<P: Serialize>(method: impl Into<String>, params: &P) -> Result<Self, IpcError> {
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.into(),
            method: method.into(),
            params: serde_json::to_value(params)?,
        })
    }
}

/// Discriminated NDJSON wire frame carrying a JSON-RPC 2.0 Request, Response, or Notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireFrame {
    Request(RpcRequest),
    Response(RpcResponse),
    Notification(RpcNotification),
}

impl WireFrame {
    /// Parses a single JSON line into a validated [`WireFrame`].
    pub fn from_json_str(line: &str) -> Result<Self, IpcError> {
        let val: Value = serde_json::from_str(line)?;
        let obj = val
            .as_object()
            .ok_or_else(|| IpcError::InvalidFrame("expected JSON object".into()))?;

        let version = obj
            .get("jsonrpc")
            .and_then(Value::as_str)
            .ok_or_else(|| IpcError::InvalidFrame("missing jsonrpc field".into()))?;
        if version != JSONRPC_VERSION {
            return Err(IpcError::InvalidFrame(format!(
                "unsupported jsonrpc version: {version}"
            )));
        }

        let has_method = obj.contains_key("method");
        let has_id = obj.contains_key("id");

        if has_method && has_id {
            let req: RpcRequest = serde_json::from_value(val)?;
            Ok(Self::Request(req))
        } else if has_method {
            let notif: RpcNotification = serde_json::from_value(val)?;
            Ok(Self::Notification(notif))
        } else if has_id {
            let resp: RpcResponse = serde_json::from_value(val)?;
            if resp.result.is_none() && resp.error.is_none() {
                return Err(IpcError::InvalidFrame(
                    "response must contain either result or error".into(),
                ));
            }
            if resp.result.is_some() && resp.error.is_some() {
                return Err(IpcError::InvalidFrame(
                    "response must not contain both result and error".into(),
                ));
            }
            Ok(Self::Response(resp))
        } else {
            Err(IpcError::InvalidFrame(
                "frame must have method and/or id".into(),
            ))
        }
    }

    /// Serializes this frame into a single-line JSON string (without trailing newline).
    pub fn to_json_string(&self) -> Result<String, IpcError> {
        match self {
            Self::Request(r) => Ok(serde_json::to_string(r)?),
            Self::Response(r) => Ok(serde_json::to_string(r)?),
            Self::Notification(n) => Ok(serde_json::to_string(n)?),
        }
    }
}

fn default_params() -> Value {
    Value::Object(serde_json::Map::new())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    #[test]
    fn wire_frame_request_response_notification_round_trip() {
        let req = WireFrame::Request(RpcRequest::new(1i64, "session.ping", json!({})));
        let raw = req.to_json_string().unwrap();
        assert_eq!(WireFrame::from_json_str(&raw).unwrap(), req);

        let resp =
            WireFrame::Response(RpcResponse::ok(RequestId::Int(1), &json!({"ok": true})).unwrap());
        let raw = resp.to_json_string().unwrap();
        assert_eq!(WireFrame::from_json_str(&raw).unwrap(), resp);

        // Explicit `"result": null` must round-trip cleanly per JSON-RPC 2.0
        let null_resp = WireFrame::Response(RpcResponse::ok(RequestId::Int(2), &()).unwrap());
        let raw_null = null_resp.to_json_string().unwrap();
        assert_eq!(WireFrame::from_json_str(&raw_null).unwrap(), null_resp);

        let notif =
            WireFrame::Notification(RpcNotification::typed("event", &json!({"seq": 1})).unwrap());
        let raw = notif.to_json_string().unwrap();
        assert_eq!(WireFrame::from_json_str(&raw).unwrap(), notif);
    }

    #[test]
    fn reject_invalid_jsonrpc_frames() {
        assert!(WireFrame::from_json_str(r#"{"jsonrpc":"1.0","id":1,"method":"x"}"#).is_err());
        assert!(WireFrame::from_json_str(r#"{"jsonrpc":"2.0","id":1}"#).is_err());
        assert!(WireFrame::from_json_str(
            r#"{"jsonrpc":"2.0","id":1,"result":1,"error":{"code":-1,"message":"x"}}"#
        )
        .is_err());
    }

    proptest! {
        #[test]
        fn request_round_trip(id in any::<i64>(), method in "[a-z]+\\.[a-z_]+", msg in "[^\0\r\n]{0,64}") {
            let req = WireFrame::Request(RpcRequest::new(id, method, json!({"msg": msg})));
            let raw = req.to_json_string().unwrap();
            prop_assert!(!raw.contains('\n'));
            let parsed = WireFrame::from_json_str(&raw).unwrap();
            prop_assert_eq!(parsed, req);
        }

        #[test]
        fn arbitrary_strings_never_panic(s in ".*") {
            let _ = WireFrame::from_json_str(&s);
        }
    }
}
