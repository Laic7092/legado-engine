use std::convert::Infallible;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::{Response, StatusCode};
use serde::Serialize;
use serde_json::{json, Map, Value};

use super::error::ApiError;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type RespBody = BoxBody<Bytes, BoxError>;

pub fn full(bytes: Vec<u8>) -> RespBody {
    Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed()
}

pub fn json_response(status: StatusCode, value: &Value) -> Response<RespBody> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(full(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

pub fn bytes_response(
    status: StatusCode,
    content_type: &str,
    bytes: Vec<u8>,
) -> Response<RespBody> {
    let len = bytes.len();
    let mut response = Response::new(full(bytes));
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_str(content_type).unwrap_or_else(|_| {
            hyper::header::HeaderValue::from_static("application/octet-stream")
        }),
    );
    response.headers_mut().insert(
        hyper::header::CONTENT_LENGTH,
        hyper::header::HeaderValue::from_str(&len.to_string())
            .unwrap_or_else(|_| hyper::header::HeaderValue::from_static("0")),
    );
    response
}

/// Everything the engine wanted to tell the caller but had no channel for.
#[derive(Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Extras {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<crate::parser::js::LoginEffects>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub explore: Vec<ExploreEvent>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExploreEvent {
    pub kind: String,
    pub value: String,
}

impl Extras {
    /// Drain this thread's engine side channels. Must run on the worker thread
    /// that executed the call.
    pub fn from_thread(warnings: Vec<String>) -> Self {
        let login = crate::parser::js::take_login_effects();
        let login = if login.values.is_empty()
            && !login.refresh
            && !login.reset
            && !login.login
            && !login.explore_refresh
        {
            None
        } else {
            Some(login)
        };
        let explore = crate::parser::js::take_explore_intents()
            .into_iter()
            .map(|(kind, value)| ExploreEvent { kind, value })
            .collect();
        Self {
            warnings,
            logs: crate::parser::js::take_js_logs(),
            login,
            explore,
        }
    }
}

/// Merge side channels into an object payload without losing warnings the
/// engine already put there.
pub fn with_extras(payload: Value, extras: &Extras) -> Value {
    let mut object = match payload {
        Value::Object(object) => object,
        other => {
            let mut object = Map::new();
            object.insert("data".to_string(), other);
            object
        }
    };
    if !extras.warnings.is_empty() {
        let mut warnings = match object.remove("warnings") {
            Some(Value::Array(values)) => values,
            _ => Vec::new(),
        };
        for warning in &extras.warnings {
            let value = Value::String(warning.clone());
            if !warnings.contains(&value) {
                warnings.push(value);
            }
        }
        object.insert("warnings".to_string(), Value::Array(warnings));
    }
    if !extras.logs.is_empty() {
        object.insert(
            "logs".to_string(),
            serde_json::to_value(&extras.logs).unwrap_or(Value::Null),
        );
    }
    if let Some(login) = &extras.login {
        object.insert(
            "login".to_string(),
            serde_json::to_value(login).unwrap_or(Value::Null),
        );
    }
    if !extras.explore.is_empty() {
        object.insert(
            "explore".to_string(),
            serde_json::to_value(&extras.explore).unwrap_or(Value::Null),
        );
    }
    Value::Object(object)
}

pub fn error_value(error: &ApiError, extras: &Extras, request_id: &str) -> Value {
    let mut value = json!({
        "code": error.code,
        "message": error.message,
        "cancelled": error.is_cancelled(),
        "requestId": request_id,
    });
    if let Some(details) = &error.details {
        if let Some(object) = value.as_object_mut() {
            object.insert("details".to_string(), details.clone());
        }
    }
    with_extras(value, extras)
}

/// Turn a serializable payload into a response. `status` is almost always 200.
pub fn payload_response<T: Serialize>(
    status: StatusCode,
    payload: T,
    extras: &Extras,
    request_id: &str,
) -> Response<RespBody> {
    let value = serde_json::to_value(payload).unwrap_or(Value::Null);
    let mut value = with_extras(value, extras);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "requestId".to_string(),
            Value::String(request_id.to_string()),
        );
    }
    json_response(status, &value)
}

pub fn error_response(error: &ApiError, extras: &Extras, request_id: &str) -> Response<RespBody> {
    let value = error_value(error, extras, request_id);
    let mut response = json_response(error.status, &value);
    if let Some(seconds) = error.retry_after {
        if let Ok(value) = hyper::header::HeaderValue::from_str(&seconds.to_string()) {
            response
                .headers_mut()
                .insert(hyper::header::RETRY_AFTER, value);
        }
    }
    if error.status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            hyper::header::WWW_AUTHENTICATE,
            hyper::header::HeaderValue::from_static("Bearer realm=\"legado\""),
        );
    }
    response
}

/// `Infallible` is the only error a `Full` body can produce; keep the helper
/// around so future bodies do not need a second conversion.
#[allow(dead_code)]
fn infallible(error: Infallible) -> BoxError {
    match error {}
}
