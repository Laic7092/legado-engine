//! The optional `legado` HTTP service.
//!
//! It is a thin, authenticated wrapper around [`crate::pipeline::Engine`]: the
//! engine still owns rules, JavaScript, cookies and downloads. This layer adds
//! the things a single-file server needs — a token, a source registry, request
//! limits, per-call cancellation and asynchronous download jobs.
//!
//! Enable it with `--features http`; the C ABI build never pulls these crates.

#![allow(clippy::result_large_err)]

mod calls;
mod error;
mod jobs;
mod response;
mod server;
mod sources;
mod ssrf;
mod storage;

pub use error::ApiError;
pub use server::{AuthMode, Limits, Server, ServerConfig, ShutdownHandle};
pub use sources::{SourceKind, SourceMeta};
pub use storage::{ensure_private_dir, load_or_create_token, StorageLock};
