use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::TryStreamExt;
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio_util::io::ReaderStream;

use super::calls::{new_call_id, validate_call_id, CallGuard, CallRegistry, CancelOnDrop};
use super::error::ApiError;
use super::jobs::{Job, JobStore};
use super::response::{
    bytes_response, error_response, full, payload_response, with_extras, BoxError, Extras, RespBody,
};
use super::sources::{
    detect_kind, meta_of, parse_book, parse_rss, NewSource, SourceKind, SourceMeta, SourceStore,
};
use super::ssrf;
use super::storage::{ensure_private_dir, StorageLock};
use crate::cancel::{self, CancelToken};
use crate::model::book::Book;
use crate::model::book_chapter::BookChapter;
use crate::model::book_source::BookSource;
use crate::model::replace_rule::ReplaceRule;
use crate::model::rss::{RssArticle, RssSource};
use crate::parser::replace::{self, ReplaceContext, Target};
use crate::pipeline::{Config, Engine};

#[derive(Clone)]
pub enum AuthMode {
    Token(String),
    Disabled,
}

impl std::fmt::Debug for AuthMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Token(_) => formatter.write_str("AuthMode::Token(<redacted>)"),
            Self::Disabled => formatter.write_str("AuthMode::Disabled"),
        }
    }
}

impl AuthMode {
    pub fn enabled(&self) -> bool {
        matches!(self, Self::Token(_))
    }

    fn matches(&self, candidate: &str) -> bool {
        match self {
            Self::Token(expected) => constant_time_eq(expected.as_bytes(), candidate.as_bytes()),
            Self::Disabled => true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_body_bytes: usize,
    pub max_concurrency: usize,
    pub max_downloads: usize,
    pub max_calls: usize,
    pub call_timeout: Duration,
    pub download_timeout: Duration,
    pub rate_limit_per_sec: f64,
    pub rate_burst: f64,
    pub max_image_bytes: usize,
    pub max_jobs: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body_bytes: 4 * 1024 * 1024,
            max_concurrency: 8,
            max_downloads: 2,
            max_calls: 64,
            call_timeout: Duration::from_secs(300),
            download_timeout: Duration::from_secs(30 * 60),
            rate_limit_per_sec: 30.0,
            rate_burst: 60.0,
            max_image_bytes: 32 * 1024 * 1024,
            max_jobs: 256,
        }
    }
}

#[derive(Clone)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub storage: PathBuf,
    pub auth: AuthMode,
    pub limits: Limits,
    pub cors_origins: Vec<String>,
    pub allow_private_networks: bool,
    pub trust_proxy: bool,
    pub proxy: Option<String>,
    pub timeout_secs: Option<u64>,
    pub direct: bool,
    pub user_ns: Option<String>,
    pub log_requests: bool,
}

struct AppState {
    config: ServerConfig,
    engine: Arc<Engine>,
    sources: SourceStore,
    calls: Arc<CallRegistry>,
    jobs: Arc<JobStore>,
    calls_slots: Arc<Semaphore>,
    download_slots: Arc<Semaphore>,
    limiter: RateLimiter,
    downloads_dir: PathBuf,
    started: Instant,
    _lock: StorageLock,
}

/// A bound but not yet running server. `run()` owns the accept loop; the handle
/// stops it and drains in-flight connections.
pub struct Server {
    listener: TcpListener,
    state: Arc<AppState>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    addr: SocketAddr,
}

#[derive(Clone)]
pub struct ShutdownHandle {
    tx: watch::Sender<bool>,
}

impl ShutdownHandle {
    pub fn shutdown(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_shutdown(&self) -> bool {
        *self.tx.borrow()
    }
}

impl Server {
    pub async fn bind(config: ServerConfig) -> Result<Self> {
        // Bind before the engine exists: if anything below fails, no Tokio
        // runtime owned by `Engine` is dropped inside this async context.
        let listener = TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("listen on {}", config.listen))?;
        let addr = listener.local_addr()?;
        ensure_private_dir(&config.storage)
            .with_context(|| format!("prepare storage {}", config.storage.display()))?;
        let lock = StorageLock::acquire(&config.storage)?;
        let engine_dir = config.storage.join("engine");
        ensure_private_dir(&engine_dir)?;
        let downloads_dir = config.storage.join("downloads");
        ensure_private_dir(&downloads_dir)?;

        let sources = SourceStore::load(&config.storage)?;
        let engine = Engine::new(Config {
            storage_dir: Some(engine_dir),
            proxy: config.proxy.clone(),
            timeout_secs: config.timeout_secs,
            user_ns: config.user_ns.clone(),
            direct: config.direct,
        })
        .context("open the engine")?;

        let limiter = RateLimiter::new(config.limits.rate_limit_per_sec, config.limits.rate_burst);
        let state = Arc::new(AppState {
            calls: Arc::new(CallRegistry::new(config.limits.max_calls)),
            jobs: Arc::new(JobStore::new(config.limits.max_jobs)),
            calls_slots: Arc::new(Semaphore::new(config.limits.max_concurrency)),
            download_slots: Arc::new(Semaphore::new(config.limits.max_downloads)),
            limiter,
            downloads_dir,
            started: Instant::now(),
            config,
            engine: Arc::new(engine),
            sources,
            _lock: lock,
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Ok(Self {
            listener,
            state,
            shutdown_tx,
            shutdown_rx,
            addr,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            tx: self.shutdown_tx.clone(),
        }
    }

    pub async fn run(mut self) -> Result<Self> {
        let graceful = GracefulShutdown::new();
        loop {
            tokio::select! {
                biased;
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || *self.shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = self.listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::warn!(error = %error, "accept failed");
                            continue;
                        }
                    };
                    let _ = stream.set_nodelay(true);
                    let io = TokioIo::new(stream);
                    let state = self.state.clone();
                    let service = service_fn(move |request| {
                        handle(state.clone(), peer, request)
                    });
                    let mut builder = http1::Builder::new();
                    builder
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(20))
                        .keep_alive(true);
                    let connection = builder.serve_connection(io, service);
                    let watched = graceful.watch(connection);
                    tokio::spawn(async move {
                        if let Err(error) = watched.await {
                            tracing::debug!(error = %error, "connection ended");
                        }
                    });
                }
            }
        }
        if tokio::time::timeout(Duration::from_secs(20), graceful.shutdown())
            .await
            .is_err()
        {
            tracing::warn!("shutdown timed out; dropping remaining connections");
        }
        Ok(self)
    }
}

// ---------------------------------------------------------------------------
// Request dispatch
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Cors {
    allow_origin: Option<String>,
}

async fn handle(
    state: Arc<AppState>,
    peer: SocketAddr,
    request: Request<Incoming>,
) -> std::result::Result<Response<RespBody>, std::convert::Infallible> {
    let started = Instant::now();
    let request_id = request_id(&request);
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let cors = Cors {
        allow_origin: state.allowed_origin(origin.as_deref()),
    };
    let result = dispatch(state.clone(), peer, request, &request_id, &cors).await;
    let mut response = match result {
        Ok(response) => response,
        Err((error, extras)) => error_response(&error, &extras, &request_id),
    };
    finalize(&mut response, &request_id, &cors);
    if state.config.log_requests {
        let call_id = response
            .headers()
            .get("x-legado-call-id")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        tracing::info!(
            target: "legado::http",
            method = %method,
            path = %path,
            status = response.status().as_u16(),
            latency_ms = started.elapsed().as_millis() as u64,
            peer = %peer.ip(),
            request_id = %request_id,
            call_id = %call_id,
            "request"
        );
    }
    Ok(response)
}

async fn dispatch(
    state: Arc<AppState>,
    peer: SocketAddr,
    request: Request<Incoming>,
    request_id: &str,
    cors: &Cors,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let path = request.uri().path().to_string();
    let method = request.method().clone();

    if method == Method::OPTIONS {
        return Ok(preflight(cors));
    }
    if path == "/health" || path == "/healthz" {
        return Ok(payload_response(
            StatusCode::OK,
            json!({
                "status": "ok",
                "uptimeSeconds": state.started.elapsed().as_secs(),
            }),
            &Extras::default(),
            request_id,
        ));
    }
    if path == "/" {
        return Ok(bytes_response(
            StatusCode::OK,
            "text/plain; charset=utf-8",
            b"legado http server; see /v1/capabilities\n".to_vec(),
        ));
    }

    if !authorized(&state.config.auth, &request) {
        return Err((
            ApiError::unauthorized("missing or invalid bearer token"),
            Extras::default(),
        ));
    }
    if let Err(error) = state.limiter.check(&client_key(&state, peer, &request)) {
        return Err((error, Extras::default()));
    }

    let segments: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.first().copied() != Some("v1") {
        return Err((ApiError::not_found("unknown path"), Extras::default()));
    }
    let query = query_params(&request);
    let call_from_header = request
        .headers()
        .get("x-legado-call-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| validate_call_id(value).ok());
    let call_from_query = call_id_from_query(&query);

    match (method, segments.as_slice()) {
        (Method::GET, ["v1", "version"]) => Ok(payload_response(
            StatusCode::OK,
            json!({
                "name": "legado-http",
                "version": env!("CARGO_PKG_VERSION"),
                "engine": env!("CARGO_PKG_VERSION"),
                "api": "v1",
            }),
            &Extras::default(),
            request_id,
        )),
        (Method::GET, ["v1", "capabilities"]) => Ok(payload_response(
            StatusCode::OK,
            capabilities(&state),
            &Extras::default(),
            request_id,
        )),
        (Method::GET, ["v1", "sources"]) => list_sources(&state, &query, request_id),
        (Method::POST, ["v1", "sources"]) => add_sources(&state, request, request_id).await,
        (Method::GET, ["v1", "sources", id]) => get_source(&state, id, request_id),
        (Method::DELETE, ["v1", "sources", id]) => delete_source(&state, id, request_id),
        (Method::GET, ["v1", "calls"]) => Ok(payload_response(
            StatusCode::OK,
            json!({ "calls": state.calls.list() }),
            &Extras::default(),
            request_id,
        )),
        (Method::DELETE, ["v1", "calls", id]) => {
            let id = validate_call_id(id).map_err(|error| (error, Extras::default()))?;
            if state.calls.cancel(&id) {
                Ok(payload_response(
                    StatusCode::OK,
                    json!({ "id": id, "cancelled": true }),
                    &Extras::default(),
                    request_id,
                ))
            } else {
                Err((
                    ApiError::not_found(format!("call {id} is not in flight")),
                    Extras::default(),
                ))
            }
        }
        (Method::GET, ["v1", "jobs"]) => {
            let limit = query
                .get("limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(50);
            Ok(payload_response(
                StatusCode::OK,
                json!({ "jobs": state.jobs.list(limit) }),
                &Extras::default(),
                request_id,
            ))
        }
        (Method::GET, ["v1", "jobs", id]) => get_job(&state, id, request_id),
        (Method::GET, ["v1", "jobs", id, "file"]) => job_file(&state, id, request_id).await,
        (Method::POST, ["v1", "import"]) => {
            import_sources(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "search"]) => {
            search(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "explore"]) => {
            explore(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "info"]) => {
            info(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "toc"]) => {
            toc(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "content"]) => {
            content(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "cover"]) => {
            cover(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "image"]) => {
            image(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "replace"]) => replace(&state, request, request_id).await,
        (Method::POST, ["v1", "rss", "articles"]) => {
            rss_articles(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "rss", "content"]) => {
            rss_content(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (Method::POST, ["v1", "download"]) => {
            download(
                &state,
                request,
                request_id,
                call_from_header,
                call_from_query,
            )
            .await
        }
        (method, _) if segments.len() == 2 => Err((
            ApiError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                format!("{method} is not allowed on {path}"),
            ),
            Extras::default(),
        )),
        _ => Err((
            ApiError::not_found(format!("unknown path {path}")),
            Extras::default(),
        )),
    }
}

fn capabilities(state: &AppState) -> Value {
    json!({
        "name": "legado-http",
        "api": "v1",
        "engine": env!("CARGO_PKG_VERSION"),
        "auth": {
            "scheme": if state.config.auth.enabled() { "bearer" } else { "none" },
            "tokenFile": null,
        },
        "features": {
            "cancel": true,
            "jobs": true,
            "import": true,
            "sources": true,
            "images": true,
            "rss": true,
            "replace": true,
            "eval": false,
            "tls": false,
            "cors": !state.config.cors_origins.is_empty(),
        },
        "sourceKinds": ["bookSource", "rssSource", "replaceRule"],
        "sourceTypes": {
            "0": "text",
            "1": "unsupported-audio",
            "2": "comic",
            "3": "file"
        },
        "limits": {
            "maxBodyBytes": state.config.limits.max_body_bytes,
            "maxConcurrency": state.config.limits.max_concurrency,
            "maxDownloads": state.config.limits.max_downloads,
            "maxCalls": state.config.limits.max_calls,
            "callTimeoutSeconds": state.config.limits.call_timeout.as_secs(),
            "downloadTimeoutSeconds": state.config.limits.download_timeout.as_secs(),
            "rateLimitPerSecond": state.config.limits.rate_limit_per_sec,
            "rateBurst": state.config.limits.rate_burst,
            "maxImageBytes": state.config.limits.max_image_bytes,
        },
        "storage": {
            "sources": state.sources.len(),
            "jobs": state.jobs.len(),
            "activeCalls": state.calls.len(),
        },
    })
}

// ---------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
struct SourceRef {
    source: Option<Value>,
    source_id: Option<String>,
    source_url: Option<String>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
struct CallRef {
    call_id: Option<String>,
}

type ResolvedBook = (BookSource, SourceMeta);
type ResolvedRss = (RssSource, SourceMeta);

fn resolve_book(state: &AppState, reference: &SourceRef) -> Result<ResolvedBook, ApiError> {
    if let Some(value) = &reference.source {
        let source = parse_book(value)?;
        ssrf::validate_literal(&source.book_source_url, state.config.allow_private_networks)?;
        let meta = meta_of(SourceKind::BookSource, value, None)?;
        return Ok((source, meta));
    }
    if let Some(id) = &reference.source_id {
        let entry = state
            .sources
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("source {id} is not registered")))?;
        if entry.kind != SourceKind::BookSource {
            return Err(ApiError::bad_request(format!(
                "source {id} is a {}, not a book source",
                entry.kind.as_str()
            )));
        }
        let source = parse_book(&entry.source)?;
        ssrf::validate_literal(&source.book_source_url, state.config.allow_private_networks)?;
        let meta = meta_of(entry.kind, &entry.source, Some(entry.id))?;
        return Ok((source, meta));
    }
    if let Some(url) = &reference.source_url {
        let entry = state
            .sources
            .find(SourceKind::BookSource, url)
            .ok_or_else(|| {
                ApiError::not_found(format!("no book source with bookSourceUrl {url}"))
            })?;
        let source = parse_book(&entry.source)?;
        ssrf::validate_literal(&source.book_source_url, state.config.allow_private_networks)?;
        let meta = meta_of(entry.kind, &entry.source, Some(entry.id))?;
        return Ok((source, meta));
    }
    Err(ApiError::bad_request(
        "pass `sourceId`, `sourceUrl`, or an inline `source` object",
    ))
}

fn resolve_rss(state: &AppState, reference: &SourceRef) -> Result<ResolvedRss, ApiError> {
    if let Some(value) = &reference.source {
        let source = parse_rss(value)?;
        ssrf::validate_literal(&source.source_url, state.config.allow_private_networks)?;
        let meta = meta_of(SourceKind::RssSource, value, None)?;
        return Ok((source, meta));
    }
    if let Some(id) = &reference.source_id {
        let entry = state
            .sources
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("source {id} is not registered")))?;
        if entry.kind != SourceKind::RssSource {
            return Err(ApiError::bad_request(format!(
                "source {id} is a {}, not an RSS source",
                entry.kind.as_str()
            )));
        }
        let source = parse_rss(&entry.source)?;
        ssrf::validate_literal(&source.source_url, state.config.allow_private_networks)?;
        let meta = meta_of(entry.kind, &entry.source, Some(entry.id))?;
        return Ok((source, meta));
    }
    if let Some(url) = &reference.source_url {
        let entry = state
            .sources
            .find(SourceKind::RssSource, url)
            .ok_or_else(|| ApiError::not_found(format!("no RSS source with sourceUrl {url}")))?;
        let source = parse_rss(&entry.source)?;
        ssrf::validate_literal(&source.source_url, state.config.allow_private_networks)?;
        let meta = meta_of(entry.kind, &entry.source, Some(entry.id))?;
        return Ok((source, meta));
    }
    Err(ApiError::bad_request(
        "pass `sourceId`, `sourceUrl`, or an inline `source` object",
    ))
}

fn list_sources(
    state: &AppState,
    query: &HashMap<String, String>,
    request_id: &str,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let kind = match query.get("kind").map(String::as_str) {
        Some(raw) if !raw.trim().is_empty() => Some(SourceKind::parse(raw).ok_or_else(|| {
            (
                ApiError::bad_request(format!("unknown source kind {raw}")),
                Extras::default(),
            )
        })?),
        _ => None,
    };
    let all = state.sources.list(kind, query.get("q").map(String::as_str));
    let total = all.len();
    let offset = query
        .get("offset")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(200)
        .min(2000);
    let sources: Vec<_> = all.into_iter().skip(offset).take(limit).collect();
    Ok(payload_response(
        StatusCode::OK,
        json!({
            "sources": sources,
            "total": total,
            "offset": offset,
            "limit": limit,
        }),
        &Extras::default(),
        request_id,
    ))
}

async fn add_sources(
    state: &AppState,
    request: Request<Incoming>,
    request_id: &str,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_body(request, state.config.limits.max_body_bytes)
        .await
        .map_err(|error| (error, Extras::default()))?;
    let value = parse_json(&body).map_err(|error| (error, Extras::default()))?;
    let (items, update) =
        parse_sources_payload(value).map_err(|error| (error, Extras::default()))?;
    let report = state
        .sources
        .insert_many(items, update)
        .map_err(|error| (ApiError::internal(format!("{error:#}")), Extras::default()))?;
    let status =
        if report.added.is_empty() && report.updated.is_empty() && !report.rejected.is_empty() {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::OK
        };
    Ok(payload_response(
        status,
        report,
        &Extras::default(),
        request_id,
    ))
}

fn parse_sources_payload(value: Value) -> Result<(Vec<NewSource>, bool), ApiError> {
    let mut items = Vec::new();
    let mut update = true;
    match value {
        Value::Array(values) => {
            for (index, value) in values.into_iter().enumerate() {
                let kind = detect_kind(&value).ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "entry {index} is not a book source, RSS source or replace rule"
                    ))
                })?;
                items.push(NewSource {
                    kind,
                    source: value,
                });
            }
        }
        Value::Object(mut object) => {
            if let Some(flag) = object.remove("update") {
                update = flag.as_bool().unwrap_or(true);
            }
            let kind_hint = object
                .remove("kind")
                .and_then(|value| value.as_str().map(str::to_string));
            if let Some(Value::Array(values)) = object.remove("sources") {
                let kind = match kind_hint {
                    Some(raw) => Some(SourceKind::parse(&raw).ok_or_else(|| {
                        ApiError::bad_request(format!("unknown source kind {raw}"))
                    })?),
                    None => None,
                };
                for (index, value) in values.into_iter().enumerate() {
                    let kind = kind.or_else(|| detect_kind(&value)).ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "entry {index} is not a book source, RSS source or replace rule"
                        ))
                    })?;
                    items.push(NewSource {
                        kind,
                        source: value,
                    });
                }
            } else if let Some(value) = object.remove("source") {
                let kind = kind_hint
                    .as_deref()
                    .and_then(SourceKind::parse)
                    .or_else(|| detect_kind(&value))
                    .ok_or_else(|| {
                        ApiError::bad_request("cannot tell what kind of source this is")
                    })?;
                items.push(NewSource {
                    kind,
                    source: value,
                });
            } else {
                let mut found = false;
                for (key, kind) in [
                    ("bookSources", SourceKind::BookSource),
                    ("rssSources", SourceKind::RssSource),
                    ("replaceRules", SourceKind::ReplaceRule),
                ] {
                    if let Some(Value::Array(values)) = object.remove(key) {
                        found = true;
                        for value in values {
                            items.push(NewSource {
                                kind,
                                source: value,
                            });
                        }
                    }
                }
                if !found {
                    let value = Value::Object(object);
                    let kind = detect_kind(&value).ok_or_else(|| {
                        ApiError::bad_request(
                            "expected a source object, an array, or {bookSources, rssSources, replaceRules}",
                        )
                    })?;
                    items.push(NewSource {
                        kind,
                        source: value,
                    });
                }
            }
        }
        _ => return Err(ApiError::bad_request("expected a JSON object or array")),
    }
    Ok((items, update))
}

fn get_source(
    state: &AppState,
    id: &str,
    request_id: &str,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let entry = state.sources.get(id).ok_or_else(|| {
        (
            ApiError::not_found(format!("source {id} is not registered")),
            Extras::default(),
        )
    })?;
    Ok(payload_response(
        StatusCode::OK,
        json!({
            "id": entry.id,
            "kind": entry.kind,
            "name": entry.name,
            "url": entry.url,
            "source": entry.source,
            "addedAt": entry.added_at,
            "updatedAt": entry.updated_at,
        }),
        &Extras::default(),
        request_id,
    ))
}

fn delete_source(
    state: &AppState,
    id: &str,
    request_id: &str,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let removed = state
        .sources
        .remove(id)
        .map_err(|error| (ApiError::internal(format!("{error:#}")), Extras::default()))?
        .ok_or_else(|| {
            (
                ApiError::not_found(format!("source {id} is not registered")),
                Extras::default(),
            )
        })?;
    Ok(payload_response(
        StatusCode::OK,
        json!({ "removed": removed }),
        &Extras::default(),
        request_id,
    ))
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

async fn import_sources(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_body(request, state.config.limits.max_body_bytes)
        .await
        .map_err(|error| (error, Extras::default()))?;
    let (src, save, declared, call_id) =
        parse_import_body(&body).map_err(|error| (error, Extras::default()))?;
    let call_id = pick_call_id(call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;

    if let Some(link) = crate::import::parse_share_text(&src) {
        if crate::import::is_remote(&link.src) {
            ssrf::validate_resolved(&link.src, state.config.allow_private_networks)
                .await
                .map_err(|error| (error, Extras::default()))?;
        }
    }

    let src_for_worker = src.clone();
    let timeout = state.config.limits.call_timeout;
    let done = call_engine(state, "import", call_id, timeout, move |engine| {
        engine.import(&src_for_worker)
    })
    .await;
    let extras = done.extras;
    let call_id = done.call_id;
    let mut response = match done.result {
        Ok(imported) => {
            let mut value = serde_json::to_value(&imported).unwrap_or(Value::Null);
            if save {
                let mut items = Vec::new();
                for source in &imported.book_sources {
                    items.push(NewSource {
                        kind: SourceKind::BookSource,
                        source: source.clone(),
                    });
                }
                for source in &imported.rss_sources {
                    items.push(NewSource {
                        kind: SourceKind::RssSource,
                        source: source.clone(),
                    });
                }
                for source in &imported.replace_rules {
                    items.push(NewSource {
                        kind: SourceKind::ReplaceRule,
                        source: source.clone(),
                    });
                }
                match state.sources.insert_many(items, true) {
                    Ok(report) => {
                        if let Some(object) = value.as_object_mut() {
                            object.insert(
                                "saved".to_string(),
                                serde_json::to_value(report).unwrap_or(Value::Null),
                            );
                        }
                    }
                    Err(error) => {
                        return Err((
                            ApiError::internal(format!("save the imported sources: {error:#}")),
                            extras,
                        ));
                    }
                }
            }
            if !declared.is_empty() {
                if let Some(object) = value.as_object_mut() {
                    object.insert("requestedKind".to_string(), Value::String(declared));
                }
            }
            let value = with_extras(value, &extras);
            let mut value = value;
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "requestId".to_string(),
                    Value::String(request_id.to_string()),
                );
            }
            super::response::json_response(StatusCode::OK, &value)
        }
        Err(error) => error_response(&error, &extras, request_id),
    };
    // `extras` has been folded into the body already; avoid adding it again.
    insert_call_header(&mut response, &call_id);
    Ok(response)
}

fn parse_import_body(body: &Body) -> Result<(String, bool, String, Option<String>), ApiError> {
    let text = std::str::from_utf8(&body.bytes)
        .map_err(|_| ApiError::bad_request("request body is not UTF-8"))?;
    let trimmed = text.trim();
    if body.is_json(trimmed) {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|error| ApiError::bad_request(format!("invalid JSON: {error}")))?;
        return match value {
            Value::String(src) => Ok((src, true, String::new(), None)),
            Value::Object(mut object)
                if object.contains_key("src") || object.contains_key("text") =>
            {
                let src = object
                    .remove("src")
                    .or_else(|| object.remove("text"))
                    .and_then(|value| value.as_str().map(str::to_string))
                    .ok_or_else(|| {
                        ApiError::bad_request("import JSON needs a string `src` field")
                    })?;
                let save = object
                    .remove("save")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(true);
                let declared = object
                    .remove("kind")
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default();
                let call_id = object
                    .remove("callId")
                    .and_then(|value| value.as_str().map(str::to_string));
                Ok((src, save, declared, call_id))
            }
            // A bare source object / array is a valid import payload for the
            // engine; let `Engine::import` parse it.
            _ => Ok((trimmed.to_string(), true, String::new(), None)),
        };
    }
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("the import body is empty"));
    }
    Ok((text.to_string(), true, String::new(), None))
}

// ---------------------------------------------------------------------------
// Book endpoints
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SearchRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    key: String,
    page: Option<i32>,
}

async fn search(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<SearchRequest>(state, request).await?;
    let key = body.key.trim().to_string();
    if key.is_empty() {
        return Err((
            ApiError::bad_request("`key` is required"),
            Extras::default(),
        ));
    }
    let page = body.page.unwrap_or(1).clamp(1, 10_000);
    let (source, meta) =
        resolve_book(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let timeout = state.config.limits.call_timeout;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    let key_for_worker = key.clone();
    call_and_reply(
        state.clone(),
        request_id,
        "search",
        call_id,
        timeout,
        move |_| {
            let books = engine.search(&source_for_worker, &key_for_worker, page)?;
            Ok((books, meta, page, key_for_worker))
        },
        |(books, meta, page, key)| {
            json!({
                "books": books,
                "page": page,
                "key": key,
                "source": meta,
            })
        },
    )
    .await
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ExploreRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    url: Option<String>,
    key: Option<String>,
    page: Option<i32>,
}

async fn explore(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<ExploreRequest>(state, request).await?;
    let (source, meta) =
        resolve_book(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let url = body
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string)
        .or_else(|| {
            source
                .explore_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty() && !url.starts_with('[') && !url.starts_with('{'))
                .map(str::to_string)
        })
        .ok_or_else(|| {
            (
                ApiError::bad_request(
                    "`url` is required; the source's exploreUrl is a category list or missing",
                ),
                Extras::default(),
            )
        })?;
    if url.starts_with("http://") || url.starts_with("https://") {
        ssrf::validate_resolved(&url, state.config.allow_private_networks)
            .await
            .map_err(|error| (error, Extras::default()))?;
    }
    let key = body.key.unwrap_or_default();
    let page = body.page.unwrap_or(1).clamp(1, 10_000);
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let timeout = state.config.limits.call_timeout;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    let url_for_worker = url.clone();
    let key_for_worker = key.clone();
    call_and_reply(
        state.clone(),
        request_id,
        "explore",
        call_id,
        timeout,
        move |_| {
            let books =
                engine.explore_page(&source_for_worker, &url_for_worker, &key_for_worker, page)?;
            Ok((books, meta, page, url_for_worker, key_for_worker))
        },
        |(books, meta, page, url, key)| {
            json!({
                "books": books,
                "page": page,
                "url": url,
                "key": key,
                "source": meta,
            })
        },
    )
    .await
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct InfoRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    book_url: Option<String>,
}

async fn info(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<InfoRequest>(state, request).await?;
    let book_url = body
        .book_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            (
                ApiError::bad_request("`bookUrl` is required"),
                Extras::default(),
            )
        })?
        .to_string();
    ssrf::validate_resolved(&book_url, state.config.allow_private_networks)
        .await
        .map_err(|error| (error, Extras::default()))?;
    let (source, meta) =
        resolve_book(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    let url_for_worker = book_url.clone();
    call_and_reply(
        state.clone(),
        request_id,
        "info",
        call_id,
        state.config.limits.call_timeout,
        move |_| {
            let book = engine.info(&source_for_worker, &url_for_worker)?;
            Ok((book, meta))
        },
        |(book, meta)| json!({ "book": book, "source": meta }),
    )
    .await
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TocRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    book: Option<Book>,
    book_url: Option<String>,
    toc_url: Option<String>,
}

async fn toc(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<TocRequest>(state, request).await?;
    let (source, meta) =
        resolve_book(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let book = book_from_request(body.book, body.book_url, body.toc_url)
        .map_err(|error| (error, Extras::default()))?;
    validate_input_url(&book.book_url, state.config.allow_private_networks)
        .await
        .map_err(|error| (error, Extras::default()))?;
    if let Some(toc_url) = book.toc_url.as_deref() {
        validate_input_url(toc_url, state.config.allow_private_networks)
            .await
            .map_err(|error| (error, Extras::default()))?;
    }
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    call_and_reply(
        state.clone(),
        request_id,
        "toc",
        call_id,
        state.config.limits.call_timeout,
        move |_| {
            let outcome = engine.toc_outcome(&source_for_worker, &book)?;
            Ok((outcome, meta))
        },
        |(outcome, meta)| outcome_value(outcome, meta),
    )
    .await
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ContentRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    book: Option<Book>,
    book_url: Option<String>,
    toc_url: Option<String>,
    chapter: Option<BookChapter>,
    chapter_url: Option<String>,
    chapter_title: Option<String>,
}

async fn content(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<ContentRequest>(state, request).await?;
    let (source, meta) =
        resolve_book(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let book = book_from_request(body.book, body.book_url, body.toc_url)
        .map_err(|error| (error, Extras::default()))?;
    let chapter = chapter_from_request(body.chapter, body.chapter_url, body.chapter_title)
        .map_err(|error| (error, Extras::default()))?;
    validate_input_url(&chapter.url, state.config.allow_private_networks)
        .await
        .map_err(|error| (error, Extras::default()))?;
    validate_input_url(&book.book_url, state.config.allow_private_networks)
        .await
        .map_err(|error| (error, Extras::default()))?;
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    call_and_reply(
        state.clone(),
        request_id,
        "content",
        call_id,
        state.config.limits.call_timeout,
        move |_| {
            let outcome = engine.content_outcome(&source_for_worker, &book, &chapter)?;
            Ok((outcome, meta))
        },
        |(outcome, meta)| outcome_value(outcome, meta),
    )
    .await
}

fn book_from_request(
    book: Option<Book>,
    book_url: Option<String>,
    toc_url: Option<String>,
) -> std::result::Result<Book, ApiError> {
    if let Some(mut book) = book {
        if let Some(url) = book_url {
            if book.book_url.trim().is_empty() {
                book.book_url = url;
            }
        }
        if let Some(url) = toc_url {
            if book
                .toc_url
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                book.toc_url = Some(url);
            }
        }
        if book.book_url.trim().is_empty() {
            return Err(ApiError::bad_request("`book.bookUrl` is required"));
        }
        return Ok(book);
    }
    let book_url = book_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| ApiError::bad_request("pass `book` or `bookUrl`"))?;
    Ok(Book {
        book_url: book_url.to_string(),
        toc_url: toc_url.map(|url| url.trim().to_string()),
        ..Default::default()
    })
}

fn chapter_from_request(
    chapter: Option<BookChapter>,
    chapter_url: Option<String>,
    chapter_title: Option<String>,
) -> std::result::Result<BookChapter, ApiError> {
    if let Some(mut chapter) = chapter {
        if let Some(url) = chapter_url {
            if chapter.url.trim().is_empty() {
                chapter.url = url;
            }
        }
        if let Some(title) = chapter_title {
            if chapter.title.trim().is_empty() {
                chapter.title = title;
            }
        }
        if chapter.url.trim().is_empty() {
            return Err(ApiError::bad_request("`chapter.url` is required"));
        }
        return Ok(chapter);
    }
    let url = chapter_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| ApiError::bad_request("pass `chapter` or `chapterUrl`"))?;
    Ok(BookChapter {
        title: chapter_title.unwrap_or_default(),
        url: url.to_string(),
        ..Default::default()
    })
}

fn outcome_value<T: serde::Serialize>(outcome: T, meta: SourceMeta) -> Value {
    let mut value = serde_json::to_value(outcome).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "source".to_string(),
            serde_json::to_value(meta).unwrap_or(Value::Null),
        );
    }
    value
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct CoverRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    url: Option<String>,
}

async fn cover(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<CoverRequest>(state, request).await?;
    let url = body
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            (
                ApiError::bad_request("`url` is required"),
                Extras::default(),
            )
        })?
        .to_string();
    validate_input_url(&url, state.config.allow_private_networks)
        .await
        .map_err(|error| (error, Extras::default()))?;
    let (source, meta) =
        resolve_book(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    call_and_reply(
        state.clone(),
        request_id,
        "cover",
        call_id,
        state.config.limits.call_timeout,
        move |_| {
            let url = engine.cover(&source_for_worker, &url)?;
            Ok((url, meta))
        },
        |(url, meta)| json!({ "url": url, "source": meta }),
    )
    .await
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ImageRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    url: Option<String>,
    referer: Option<String>,
}

async fn image(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<ImageRequest>(state, request).await?;
    let url = body
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            (
                ApiError::bad_request("`url` is required"),
                Extras::default(),
            )
        })?
        .to_string();
    ssrf::validate_resolved(&url, state.config.allow_private_networks)
        .await
        .map_err(|error| (error, Extras::default()))?;
    let (source, _meta) =
        resolve_book(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    let referer = body.referer;
    let done = call_engine(
        state,
        "image",
        call_id,
        state.config.limits.call_timeout,
        move |_| engine.image(&source_for_worker, &url, referer.as_deref()),
    )
    .await;
    let mut response = match done.result {
        Ok(image) => {
            if image.bytes.len() > state.config.limits.max_image_bytes {
                error_response(
                    &ApiError::payload_too_large(format!(
                        "image is {} bytes, limit is {}",
                        image.bytes.len(),
                        state.config.limits.max_image_bytes
                    )),
                    &done.extras,
                    request_id,
                )
            } else {
                let content_type = if image.content_type.starts_with("image/") {
                    image.content_type
                } else {
                    "application/octet-stream".to_string()
                };
                let mut response = bytes_response(StatusCode::OK, &content_type, image.bytes);
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, max-age=3600"),
                );
                response
            }
        }
        Err(error) => error_response(&error, &done.extras, request_id),
    };
    insert_call_header(&mut response, &done.call_id);
    Ok(response)
}

// ---------------------------------------------------------------------------
// Replace
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ReplaceRequest {
    #[serde(flatten)]
    source: SourceRef,
    text: String,
    target: Option<String>,
    rules: Option<Vec<Value>>,
    rule_ids: Option<Vec<String>>,
    book_name: Option<String>,
    book_url: Option<String>,
    source_url: Option<String>,
}

async fn replace(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<ReplaceRequest>(state, request).await?;
    if body.text.is_empty() {
        return Err((
            ApiError::bad_request("`text` is required"),
            Extras::default(),
        ));
    }
    let target = match body
        .target
        .as_deref()
        .map(|target| target.to_ascii_lowercase())
        .as_deref()
    {
        None | Some("content") => Target::Content,
        Some("title") => Target::Title,
        Some(other) => {
            return Err((
                ApiError::bad_request(format!("unknown target {other}; use content or title")),
                Extras::default(),
            ))
        }
    };
    let rules = match body.rules {
        Some(values) => {
            let mut rules = Vec::with_capacity(values.len());
            for (index, value) in values.into_iter().enumerate() {
                let rule: ReplaceRule = serde_json::from_value(value).map_err(|error| {
                    (
                        ApiError::bad_request(format!("replace rule {index}: {error}")),
                        Extras::default(),
                    )
                })?;
                rules.push(rule);
            }
            rules
        }
        None => state
            .sources
            .replace_rules(body.rule_ids.as_deref())
            .map_err(|error| (error, Extras::default()))?,
    };
    let mut context = ReplaceContext {
        book_name: body.book_name.unwrap_or_default(),
        book_url: body.book_url.unwrap_or_default(),
        source_url: body.source_url.unwrap_or_default(),
    };
    if context.source_url.is_empty() {
        if let Some(value) = &body.source.source {
            if let Ok(source) = parse_book(value) {
                context.source_url = source.book_source_url;
            } else if let Ok(source) = parse_rss(value) {
                context.source_url = source.source_url;
            }
        } else if let Some(id) = &body.source.source_id {
            if let Some(entry) = state.sources.get(id) {
                context.source_url = entry.url;
            }
        }
    }
    let rule_count = rules.len();
    let text = body.text;
    let outcome =
        tokio::task::spawn_blocking(move || replace::apply(&text, &rules, &context, target))
            .await
            .map_err(|error| {
                (
                    ApiError::internal(format!("replace task failed: {error}")),
                    Extras::default(),
                )
            })?;
    let mut value = serde_json::to_value(&outcome).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("ruleCount".to_string(), json!(rule_count));
    }
    Ok(payload_response(
        StatusCode::OK,
        value,
        &Extras::default(),
        request_id,
    ))
}

// ---------------------------------------------------------------------------
// RSS
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RssArticlesRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    url: Option<String>,
    sort_url: Option<String>,
}

async fn rss_articles(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<RssArticlesRequest>(state, request).await?;
    let (source, meta) =
        resolve_rss(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let url = body
        .url
        .or(body.sort_url)
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| source.home_url().to_string());
    if url.starts_with("http://") || url.starts_with("https://") {
        ssrf::validate_resolved(&url, state.config.allow_private_networks)
            .await
            .map_err(|error| (error, Extras::default()))?;
    }
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    let url_for_worker = url.clone();
    call_and_reply(
        state.clone(),
        request_id,
        "rss_articles",
        call_id,
        state.config.limits.call_timeout,
        move |_| {
            let page = engine.rss_articles(&source_for_worker, &url_for_worker)?;
            Ok((page, meta, url_for_worker))
        },
        |(page, meta, url)| {
            json!({
                "articles": page.articles,
                "nextUrl": page.next_url,
                "url": url,
                "source": meta,
            })
        },
    )
    .await
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RssContentRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    article: Option<RssArticle>,
    link: Option<String>,
}

async fn rss_content(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<RssContentRequest>(state, request).await?;
    let (source, meta) =
        resolve_rss(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let mut article = body.article.ok_or_else(|| {
        (
            ApiError::bad_request("`article` is required"),
            Extras::default(),
        )
    })?;
    if let Some(link) = body.link {
        if article.link.trim().is_empty() {
            article.link = link;
        }
    }
    validate_input_url(&article.link, state.config.allow_private_networks)
        .await
        .map_err(|error| (error, Extras::default()))?;
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let engine = state.engine.clone();
    let source_for_worker = source.clone();
    call_and_reply(
        state.clone(),
        request_id,
        "rss_content",
        call_id,
        state.config.limits.call_timeout,
        move |_| {
            let text = engine.rss_content(&source_for_worker, &article)?;
            Ok((text, meta))
        },
        |(text, meta)| json!({ "text": text, "source": meta }),
    )
    .await
}

// ---------------------------------------------------------------------------
// Download jobs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DownloadRequest {
    #[serde(flatten)]
    source: SourceRef,
    #[serde(flatten)]
    call: CallRef,
    url: Option<String>,
    filename: Option<String>,
}

async fn download(
    state: &Arc<AppState>,
    request: Request<Incoming>,
    request_id: &str,
    call_from_header: Option<String>,
    call_from_query: Option<String>,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let body = read_json::<DownloadRequest>(state, request).await?;
    let url = body
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            (
                ApiError::bad_request("`url` is required"),
                Extras::default(),
            )
        })?
        .to_string();
    ssrf::validate_resolved(&url, state.config.allow_private_networks)
        .await
        .map_err(|error| (error, Extras::default()))?;
    let (source, meta) =
        resolve_book(state, &body.source).map_err(|error| (error, Extras::default()))?;
    let call_id = pick_call_id(body.call.call_id, call_from_header, call_from_query)
        .map_err(|error| (error, Extras::default()))?;
    let call_id = call_id.unwrap_or_else(new_call_id);
    let token = state
        .calls
        .register(&call_id, "download")
        .map_err(|error| (error, Extras::default()))?;
    let filename = body
        .filename
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| filename_from_url(&url));
    let filename = safe_filename(&filename);
    let request_summary = json!({
        "url": url,
        "filename": filename,
        "source": meta,
    });
    let job = state
        .jobs
        .create("download", request_summary, call_id.clone());
    let dest = state.downloads_dir.join(&job.id).join(&filename);
    if let Some(parent) = dest.parent() {
        if let Err(error) = ensure_private_dir(parent) {
            state.calls.remove(&call_id);
            state.jobs.finish(
                &job.id,
                Err(ApiError::internal(format!(
                    "create download directory: {error}"
                ))),
            );
            return Err((
                ApiError::internal(format!("create download directory: {error}")),
                Extras::default(),
            ));
        }
    }
    state.jobs.set_path(&job.id, dest.clone());
    spawn_download(
        state.clone(),
        job.id.clone(),
        call_id.clone(),
        token,
        source,
        url,
        dest,
        job.created_at.clone(),
    );
    let mut value = serde_json::to_value(&job).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "statusUrl".to_string(),
            Value::String(format!("/v1/jobs/{}", job.id)),
        );
        object.insert(
            "fileUrl".to_string(),
            Value::String(format!("/v1/jobs/{}/file", job.id)),
        );
    }
    let mut response =
        payload_response(StatusCode::ACCEPTED, value, &Extras::default(), request_id);
    if let Ok(value) = HeaderValue::from_str(&format!("/v1/jobs/{}", job.id)) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    insert_call_header(&mut response, &call_id);
    Ok(response)
}

#[allow(clippy::too_many_arguments)]
fn spawn_download(
    state: Arc<AppState>,
    job_id: String,
    call_id: String,
    token: Arc<CancelToken>,
    source: BookSource,
    url: String,
    dest: PathBuf,
    created_at: String,
) {
    let _ = created_at;
    tokio::spawn(async move {
        let permit = match state.download_slots.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => {
                state.calls.remove(&call_id);
                state.jobs.finish(
                    &job_id,
                    Err(ApiError::internal("the download queue is closed")),
                );
                return;
            }
        };
        if token.is_cancelled() {
            drop(permit);
            state.calls.remove(&call_id);
            state.jobs.finish(
                &job_id,
                Err(ApiError::new(
                    StatusCode::from_u16(499).expect("valid status"),
                    "cancelled",
                    "cancelled before the download started",
                )),
            );
            return;
        }
        state.jobs.mark_running(&job_id);
        let engine = state.engine.clone();
        let calls = state.calls.clone();
        let worker_call_id = call_id.clone();
        let worker_token = token.clone();
        let url_for_worker = url.clone();
        let dest_for_worker = dest.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _guard = CallGuard::new(calls, worker_call_id);
            let _bound = cancel::bind(worker_token);
            run_engine_worker(|| engine.download(&source, &url_for_worker, &dest_for_worker))
        });
        let outcome = tokio::time::timeout(state.config.limits.download_timeout, task).await;
        match outcome {
            Ok(Ok((Ok(download), extras))) => {
                let mut value = serde_json::to_value(&download).unwrap_or(Value::Null);
                if !extras.warnings.is_empty() {
                    if let Some(object) = value.as_object_mut() {
                        object.insert(
                            "warnings".to_string(),
                            serde_json::to_value(&extras.warnings).unwrap_or(Value::Null),
                        );
                    }
                }
                state.jobs.finish(&job_id, Ok(value));
            }
            Ok(Ok((Err(error), extras))) => {
                let error = ApiError::from_engine(error);
                state.jobs.finish(
                    &job_id,
                    Err(ApiError {
                        details: Some(json!({
                            "logs": extras.logs,
                            "explore": extras.explore,
                            "login": extras.login,
                        })),
                        ..error
                    }),
                );
            }
            Ok(Err(join)) => {
                state.jobs.finish(
                    &job_id,
                    Err(ApiError::internal(format!("download task failed: {join}"))),
                );
            }
            Err(_) => {
                token.cancel();
                state.jobs.finish(
                    &job_id,
                    Err(ApiError::timeout("the download exceeded its deadline")),
                );
            }
        }
        state.calls.remove(&call_id);
    });
}

fn get_job(
    state: &AppState,
    id: &str,
    request_id: &str,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let job = state.jobs.get(id).ok_or_else(|| {
        (
            ApiError::not_found(format!("job {id} does not exist")),
            Extras::default(),
        )
    })?;
    Ok(payload_response(
        StatusCode::OK,
        job_value(state, &job),
        &Extras::default(),
        request_id,
    ))
}

fn job_value(state: &AppState, job: &Job) -> Value {
    let mut value = serde_json::to_value(job).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "statusUrl".to_string(),
            Value::String(format!("/v1/jobs/{}", job.id)),
        );
        if job.status == super::jobs::JobStatus::Succeeded && state.jobs.path(&job.id).is_some() {
            object.insert(
                "fileUrl".to_string(),
                Value::String(format!("/v1/jobs/{}/file", job.id)),
            );
        }
    }
    value
}

async fn job_file(
    state: &AppState,
    id: &str,
    _request_id: &str,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)> {
    let job = state.jobs.get(id).ok_or_else(|| {
        (
            ApiError::not_found(format!("job {id} does not exist")),
            Extras::default(),
        )
    })?;
    if !job.status.is_finished() {
        return Err((
            ApiError::conflict(format!("job {id} is still {}", status_name(job.status))),
            Extras::default(),
        ));
    }
    if job.status != super::jobs::JobStatus::Succeeded {
        return Err((
            ApiError::not_found(format!("job {id} produced no file")),
            Extras::default(),
        ));
    }
    let path = state.jobs.path(id).ok_or_else(|| {
        (
            ApiError::not_found(format!("job {id} has no file")),
            Extras::default(),
        )
    })?;
    let metadata = tokio::fs::metadata(&path).await.map_err(|error| {
        (
            ApiError::not_found(format!("download file is missing: {error}")),
            Extras::default(),
        )
    })?;
    if !metadata.is_file() {
        return Err((
            ApiError::not_found("download path is not a file"),
            Extras::default(),
        ));
    }
    let file = tokio::fs::File::open(&path).await.map_err(|error| {
        (
            ApiError::internal(format!("open download: {error}")),
            Extras::default(),
        )
    })?;
    let stream = ReaderStream::new(file)
        .map_ok(Frame::data)
        .map_err(|error| -> BoxError { Box::new(error) });
    let body = StreamBody::new(stream).boxed();
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    let content_type = job
        .result
        .as_ref()
        .and_then(|result| result.get("contentType"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("application/octet-stream");
    if let Ok(value) = HeaderValue::from_str(content_type) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&metadata.len().to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
        let fallback: String = name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let encoded = urlencoding::encode(name);
        let disposition =
            format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}");
        if let Ok(value) = HeaderValue::from_str(&disposition) {
            response
                .headers_mut()
                .insert(header::CONTENT_DISPOSITION, value);
        }
    }
    Ok(response)
}

fn status_name(status: super::jobs::JobStatus) -> &'static str {
    match status {
        super::jobs::JobStatus::Queued => "queued",
        super::jobs::JobStatus::Running => "running",
        super::jobs::JobStatus::Succeeded => "succeeded",
        super::jobs::JobStatus::Failed => "failed",
        super::jobs::JobStatus::Cancelled => "cancelled",
    }
}

// ---------------------------------------------------------------------------
// Engine call plumbing
// ---------------------------------------------------------------------------

/// Runs one engine call on a blocking thread, catching panics so a bad source
/// cannot poison the thread-local JS / warning state for the next request.
fn run_engine_worker<T>(f: impl FnOnce() -> anyhow::Result<T>) -> (anyhow::Result<T>, Extras) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let collected = crate::warning::collect(f);
        (collected.value, collected.warnings)
    }));
    match outcome {
        Ok((value, warnings)) => {
            let extras = Extras::from_thread(warnings);
            (value, extras)
        }
        Err(panic) => {
            let _ = Extras::from_thread(Vec::new());
            let message = panic
                .downcast_ref::<&str>()
                .map(|message| message.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            (
                Err(anyhow::anyhow!("engine panicked: {message}")),
                Extras::default(),
            )
        }
    }
}

struct CallDone<T> {
    result: std::result::Result<T, ApiError>,
    extras: Extras,
    call_id: String,
}

async fn call_engine<T, F>(
    state: &Arc<AppState>,
    kind: &'static str,
    call_id: Option<String>,
    timeout: Duration,
    f: F,
) -> CallDone<T>
where
    T: Send + 'static,
    F: FnOnce(&Engine) -> anyhow::Result<T> + Send + 'static,
{
    let call_id = call_id.unwrap_or_else(new_call_id);
    let permit = match state.calls_slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return CallDone {
                result: Err(ApiError::busy(
                    "all engine slots are busy; retry after a call finishes",
                )),
                extras: Extras::default(),
                call_id,
            }
        }
    };
    let token = match state.calls.register(&call_id, kind) {
        Ok(token) => token,
        Err(error) => {
            return CallDone {
                result: Err(error),
                extras: Extras::default(),
                call_id,
            }
        }
    };
    let cancel_on_drop = CancelOnDrop(token.clone());
    let engine = state.engine.clone();
    let calls = state.calls.clone();
    let worker_call_id = call_id.clone();
    let worker_token = token.clone();
    let task = tokio::task::spawn_blocking(move || {
        let _permit: OwnedSemaphorePermit = permit;
        let _guard = CallGuard::new(calls, worker_call_id);
        let _bound = cancel::bind(worker_token);
        run_engine_worker(|| f(&engine))
    });
    let outcome = tokio::time::timeout(timeout, task).await;
    let done = match outcome {
        Ok(Ok((value, extras))) => CallDone {
            result: value.map_err(ApiError::from_engine),
            extras,
            call_id: call_id.clone(),
        },
        Ok(Err(join)) => CallDone {
            result: Err(ApiError::internal(format!("engine task failed: {join}"))),
            extras: Extras::default(),
            call_id: call_id.clone(),
        },
        Err(_) => {
            token.cancel();
            CallDone {
                result: Err(ApiError::timeout(format!(
                    "the call exceeded {} seconds",
                    timeout.as_secs()
                ))),
                extras: Extras::default(),
                call_id: call_id.clone(),
            }
        }
    };
    drop(cancel_on_drop);
    done
}

async fn call_and_reply<T, F, D>(
    state: Arc<AppState>,
    request_id: &str,
    kind: &'static str,
    call_id: Option<String>,
    timeout: Duration,
    f: F,
    decorate: D,
) -> std::result::Result<Response<RespBody>, (ApiError, Extras)>
where
    T: Send + 'static,
    F: FnOnce(&Engine) -> anyhow::Result<T> + Send + 'static,
    D: FnOnce(T) -> Value,
{
    let done = call_engine(&state, kind, call_id, timeout, f).await;
    let mut response = match done.result {
        Ok(value) => payload_response(StatusCode::OK, decorate(value), &done.extras, request_id),
        Err(error) => error_response(&error, &done.extras, request_id),
    };
    insert_call_header(&mut response, &done.call_id);
    Ok(response)
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

struct Body {
    bytes: Bytes,
    content_type: String,
}

impl Body {
    fn is_json(&self, trimmed: &str) -> bool {
        self.content_type.contains("json")
            || trimmed.starts_with('{')
            || trimmed.starts_with('[')
            || trimmed.starts_with('"')
    }
}

async fn read_body(request: Request<Incoming>, max: usize) -> std::result::Result<Body, ApiError> {
    if let Some(encoding) = request.headers().get(header::CONTENT_ENCODING) {
        let encoding = encoding.to_str().unwrap_or_default();
        if !encoding.is_empty() && !encoding.eq_ignore_ascii_case("identity") {
            return Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_encoding",
                "compressed request bodies are not accepted",
            ));
        }
    }
    if let Some(length) = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
    {
        if length > max {
            return Err(ApiError::payload_too_large(format!(
                "request body is {length} bytes, limit is {max}"
            )));
        }
    }
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let collected = Limited::new(request.into_body(), max).collect().await;
    let bytes = match collected {
        Ok(collected) => collected.to_bytes(),
        Err(error) => {
            let text = error.to_string();
            if text.contains("length limit") {
                return Err(ApiError::payload_too_large(format!(
                    "request body exceeds {max} bytes"
                )));
            }
            return Err(ApiError::bad_request(format!(
                "could not read the request body: {error}"
            )));
        }
    };
    Ok(Body {
        bytes,
        content_type,
    })
}

async fn validate_input_url(url: &str, allow_private: bool) -> std::result::Result<(), ApiError> {
    let url = url.trim();
    if url.starts_with("http://") || url.starts_with("https://") {
        ssrf::validate_resolved(url, allow_private).await?;
    }
    Ok(())
}

async fn read_json<T: serde::de::DeserializeOwned>(
    state: &AppState,
    request: Request<Incoming>,
) -> std::result::Result<T, (ApiError, Extras)> {
    let body = read_body(request, state.config.limits.max_body_bytes)
        .await
        .map_err(|error| (error, Extras::default()))?;
    if body.bytes.is_empty() {
        return Err((
            ApiError::bad_request("a JSON body is required"),
            Extras::default(),
        ));
    }
    serde_json::from_slice(&body.bytes).map_err(|error| {
        (
            ApiError::bad_request(format!("invalid JSON: {error}")),
            Extras::default(),
        )
    })
}

fn parse_json(body: &Body) -> Result<Value, ApiError> {
    if body.bytes.is_empty() {
        return Err(ApiError::bad_request("a JSON body is required"));
    }
    serde_json::from_slice(&body.bytes)
        .map_err(|error| ApiError::bad_request(format!("invalid JSON: {error}")))
}

fn query_params(request: &Request<Incoming>) -> HashMap<String, String> {
    request
        .uri()
        .query()
        .and_then(|query| serde_urlencoded::from_str(query).ok())
        .unwrap_or_default()
}

fn call_id_from_query(query: &HashMap<String, String>) -> Option<String> {
    query
        .get("callId")
        .or_else(|| query.get("call"))
        .and_then(|value| validate_call_id(value).ok())
}

fn pick_call_id(
    body: Option<String>,
    header: Option<String>,
    query: Option<String>,
) -> Result<Option<String>, ApiError> {
    body.or(header)
        .or(query)
        .map(|value| validate_call_id(&value))
        .transpose()
}

fn request_id(request: &Request<Incoming>) -> String {
    request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value.bytes().all(|byte| byte.is_ascii_graphic())
        })
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string())
}

fn authorized(auth: &AuthMode, request: &Request<Incoming>) -> bool {
    if !auth.enabled() {
        return true;
    }
    let header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
        })
        .or_else(|| {
            request
                .headers()
                .get("x-legado-token")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
        })
        .map(str::to_string);
    let query_token = if request.method() == Method::GET || request.method() == Method::HEAD {
        let query = query_params(request);
        query
            .get("token")
            .or_else(|| query.get("access_token"))
            .cloned()
    } else {
        None
    };
    header
        .or(query_token)
        .is_some_and(|candidate| auth.matches(&candidate))
}

fn constant_time_eq(expected: &[u8], actual: &[u8]) -> bool {
    if expected.len() != actual.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in expected.iter().zip(actual.iter()) {
        difference |= left ^ right;
    }
    difference == 0
}

impl AppState {
    fn allowed_origin(&self, origin: Option<&str>) -> Option<String> {
        let origin = origin?;
        if self.config.cors_origins.iter().any(|value| value == "*") {
            return Some("*".to_string());
        }
        if self
            .config
            .cors_origins
            .iter()
            .any(|value| value.eq_ignore_ascii_case(origin))
        {
            return Some(origin.to_string());
        }
        None
    }
}

fn client_key(state: &AppState, peer: SocketAddr, request: &Request<Incoming>) -> String {
    if state.config.trust_proxy {
        for name in ["cf-connecting-ip", "x-real-ip", "x-forwarded-for"] {
            if let Some(value) = request
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(',').next())
                .map(str::trim)
                .and_then(|value| value.parse::<IpAddr>().ok())
            {
                return value.to_string();
            }
        }
    }
    peer.ip().to_string()
}

fn preflight(cors: &Cors) -> Response<RespBody> {
    let mut response = Response::new(full(Vec::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    add_cors_headers(&mut response, cors, true);
    response
}

fn finalize(response: &mut Response<RespBody>, request_id: &str, cors: &Cors) {
    let headers = response.headers_mut();
    headers.insert(
        "x-request-id",
        HeaderValue::from_str(request_id).unwrap_or_else(|_| HeaderValue::from_static("unknown")),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("server", HeaderValue::from_static("legado"));
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    add_cors_headers(response, cors, false);
}

fn add_cors_headers(response: &mut Response<RespBody>, cors: &Cors, preflight: bool) {
    let Some(origin) = &cors.allow_origin else {
        return;
    };
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("origin"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("x-request-id, x-legado-call-id, retry-after, location"),
    );
    if preflight {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(
                "authorization, content-type, x-legado-token, x-legado-call-id, x-request-id",
            ),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
    }
}

fn insert_call_header(response: &mut Response<RespBody>, call_id: &str) {
    if let Ok(value) = HeaderValue::from_str(call_id) {
        response.headers_mut().insert("x-legado-call-id", value);
    }
}

fn safe_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .trim()
        .trim_matches('.');
    let filtered: String = base
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\' | '\0'))
        .take(180)
        .collect();
    let filtered = filtered.trim().trim_matches('.').to_string();
    if filtered.is_empty() || filtered == "." || filtered == ".." {
        "download.bin".to_string()
    } else {
        filtered
    }
}

fn filename_from_url(url: &str) -> String {
    let path = url::Url::parse(url)
        .ok()
        .map(|url| url.path().to_string())
        .unwrap_or_else(|| url.to_string());
    let last = path
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("");
    let decoded = urlencoding::decode(last)
        .map(|value| value.into_owned())
        .unwrap_or_else(|_| last.to_string());
    safe_filename(&decoded)
}

/// A tiny per-client token bucket. Behind a tunnel all peers look like
/// loopback, so `--trust-proxy` (or the default when the peer is loopback) is
/// what makes this useful for cloudflared / tailscale deployments.
struct RateLimiter {
    rate: f64,
    burst: f64,
    buckets: std::sync::Mutex<HashMap<String, Bucket>>,
}

struct Bucket {
    tokens: f64,
    updated: Instant,
}

impl RateLimiter {
    fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst: burst.max(1.0),
            buckets: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn check(&self, key: &str) -> std::result::Result<(), ApiError> {
        if self.rate <= 0.0 {
            return Ok(());
        }
        let now = Instant::now();
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if buckets.len() > 8192 {
            buckets.retain(|_, bucket| bucket.updated.elapsed() < Duration::from_secs(600));
        }
        let bucket = buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: self.burst,
            updated: now,
        });
        let elapsed = now.duration_since(bucket.updated).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.rate).min(self.burst);
        bucket.updated = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let wait = ((1.0 - bucket.tokens) / self.rate).ceil() as u64;
            Err(ApiError::too_many_requests(
                "too many requests; slow down",
                wait.max(1),
            ))
        }
    }
}
