use hyper::StatusCode;
use serde_json::Value;

use crate::error::Code;

/// An error that is safe to hand back to an HTTP client.
///
/// `code` is stable and machine readable; `message` is prose and may change.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub retry_after: Option<u64>,
    pub details: Option<Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: clip(message.into()),
            retry_after: None,
            details: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "busy", message).with_retry_after(1)
    }

    pub fn too_many_requests(message: impl Into<String>, retry_after: u64) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message)
            .with_retry_after(retry_after)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, "timeout", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }

    pub fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds.max(1));
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn is_cancelled(&self) -> bool {
        self.code == Code::Cancelled.as_str()
    }

    /// Map the engine's classified failure onto a status a browser or client
    /// can act on. Only `internal` / `network` reach 5xx for an ordinary bad
    /// source; a missing rule is the caller's source, not our outage.
    pub fn from_engine(error: anyhow::Error) -> Self {
        let code = crate::error::classify(&error);
        let message = format!("{error:#}");
        let status = match code {
            Code::Cancelled => StatusCode::from_u16(499).expect("499 is a valid status"),
            Code::Timeout => StatusCode::GATEWAY_TIMEOUT,
            Code::Network | Code::HttpStatus => StatusCode::BAD_GATEWAY,
            Code::Rule => StatusCode::UNPROCESSABLE_ENTITY,
            Code::Login => StatusCode::FORBIDDEN,
            Code::Config => StatusCode::BAD_REQUEST,
            Code::Browser | Code::Unsupported => StatusCode::NOT_IMPLEMENTED,
            Code::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let code = match code {
            Code::HttpStatus => "http_status",
            other => other.as_str(),
        };
        Self::new(status, code, message)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::from_engine(error)
    }
}

fn clip(message: String) -> String {
    let message: String = message
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .take(4000)
        .collect();
    if message.trim().is_empty() {
        "request failed".to_string()
    } else {
        message
    }
}
