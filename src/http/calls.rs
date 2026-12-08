use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;

use super::error::ApiError;
use crate::cancel::CancelToken;

/// In-flight calls, keyed by the id a client can cancel.
///
/// Engine calls run on blocking threads; this registry only holds the token so
/// `DELETE /v1/calls/{id}` can reach them from the HTTP task.
pub struct CallRegistry {
    inner: Mutex<HashMap<String, CallEntry>>,
    max: usize,
}

struct CallEntry {
    token: Arc<CancelToken>,
    kind: &'static str,
    created: Instant,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallInfo {
    pub id: String,
    pub kind: String,
    pub age_ms: u64,
}

impl CallRegistry {
    pub fn new(max: usize) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            max: max.max(1),
        }
    }

    pub fn register(&self, id: &str, kind: &'static str) -> Result<Arc<CancelToken>, ApiError> {
        let mut calls = self.lock();
        if calls.contains_key(id) {
            return Err(ApiError::conflict(format!(
                "call id {id} is already in flight"
            )));
        }
        if calls.len() >= self.max {
            return Err(ApiError::busy(
                "too many calls in flight; retry after one finishes",
            ));
        }
        let token = CancelToken::new();
        calls.insert(
            id.to_string(),
            CallEntry {
                token: token.clone(),
                kind,
                created: Instant::now(),
            },
        );
        Ok(token)
    }

    pub fn cancel(&self, id: &str) -> bool {
        let token = self.lock().get(id).map(|entry| entry.token.clone());
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub fn remove(&self, id: &str) {
        self.lock().remove(id);
    }

    pub fn list(&self) -> Vec<CallInfo> {
        self.lock()
            .iter()
            .map(|(id, entry)| CallInfo {
                id: id.clone(),
                kind: entry.kind.to_string(),
                age_ms: entry.created.elapsed().as_millis() as u64,
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, CallEntry>> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// Removes a call from the registry when its worker truly finishes, even if the
/// HTTP response was already sent (timeout, disconnect).
pub struct CallGuard {
    registry: Arc<CallRegistry>,
    id: String,
}

impl CallGuard {
    pub fn new(registry: Arc<CallRegistry>, id: String) -> Self {
        Self { registry, id }
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.registry.remove(&self.id);
    }
}

/// Cancels the token when the HTTP future is dropped, so a client that
/// disconnects does not leave a network call running for the full timeout.
pub struct CancelOnDrop(pub Arc<CancelToken>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub fn validate_call_id(raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim();
    if raw.len() < 8 || raw.len() > 64 {
        return Err(ApiError::bad_request(
            "call id must be 8 to 64 characters long",
        ));
    }
    if !raw
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(ApiError::bad_request(
            "call id may only contain letters, digits, '-' and '_'",
        ));
    }
    Ok(raw.to_string())
}

pub fn new_call_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
