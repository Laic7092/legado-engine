#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;

use serde::Deserialize;

use crate::model::book::Book;
use crate::model::book_chapter::BookChapter;
use crate::model::book_source::BookSource;
use crate::model::rss::{rss_source_from_value, RssArticle, RssSource};
use crate::parser::replace::{ReplaceContext, Target};
use crate::pipeline::{Config, Engine};

pub struct LegadoEngine {
    inner: Engine,
}

thread_local! {
    static ERROR: RefCell<String> = const { RefCell::new(String::new()) };
    /// `crate::error::Code::as_str` of the last failure, `""` after a success.
    static ERROR_CODE: RefCell<String> = const { RefCell::new(String::new()) };
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OpenConfig {
    storage_dir: Option<String>,
    proxy: Option<String>,
    timeout_secs: Option<u64>,
    user_ns: Option<String>,
    direct: bool,
}

fn text<'a>(p: *const c_char, what: &str) -> anyhow::Result<&'a str> {
    if p.is_null() {
        anyhow::bail!("{what} is NULL");
    }
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .map_err(|_| anyhow::anyhow!("{what} is not UTF-8"))
}

fn clear_error() {
    ERROR.with(|cell| cell.borrow_mut().clear());
    ERROR_CODE.with(|cell| cell.borrow_mut().clear());
}

/// Hands the host a string it owns. `legado_free` releases it; the previous
/// contract (a thread-local buffer that died on the next call) is gone, so two
/// answers can be held at once.
fn owned(value: String) -> *mut c_char {
    match CString::new(value.replace('\0', "")) {
        Ok(text) => text.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn answer(value: String) -> *mut c_char {
    clear_error();
    owned(value)
}

fn source(json: &str) -> anyhow::Result<BookSource> {
    serde_json::from_str(json).map_err(|error| anyhow::anyhow!("source JSON: {error}"))
}

fn error_message(error: &anyhow::Error) -> String {
    if crate::cancel::is_cancelled(error) {
        crate::cancel::CANCELLED.to_string()
    } else {
        format!("{error:#}")
    }
}

fn set_error(message: impl std::fmt::Display) {
    set_error_with_code(message, crate::error::Code::Internal);
}

fn set_error_with_code(message: impl std::fmt::Display, code: crate::error::Code) {
    ERROR.with(|cell| *cell.borrow_mut() = message.to_string().replace('\0', ""));
    ERROR_CODE.with(|cell| *cell.borrow_mut() = code.as_str().to_string());
}

fn set_error_from(error: &anyhow::Error) {
    set_error_with_code(error_message(error), crate::error::classify(error));
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

fn settled<T: serde::Serialize>(result: std::thread::Result<anyhow::Result<T>>) -> *mut c_char {
    match result {
        Ok(Ok(value)) => match serde_json::to_string(&value) {
            Ok(json) => answer(json),
            Err(error) => {
                set_error(format!("serialize the result: {error}"));
                std::ptr::null_mut()
            }
        },
        Ok(Err(error)) => {
            set_error_from(&error);
            std::ptr::null_mut()
        }
        Err(panic) => {
            set_error(format!("engine panic: {}", panic_message(&*panic)));
            std::ptr::null_mut()
        }
    }
}

fn settled_text(result: std::thread::Result<anyhow::Result<String>>) -> *mut c_char {
    match result {
        Ok(Ok(value)) => answer(value),
        Ok(Err(error)) => {
            set_error_from(&error);
            std::ptr::null_mut()
        }
        Err(panic) => {
            set_error(format!("engine panic: {}", panic_message(&*panic)));
            std::ptr::null_mut()
        }
    }
}

fn run_json<T, F>(engine: *mut LegadoEngine, f: F) -> *mut c_char
where
    T: serde::Serialize,
    F: FnOnce(&LegadoEngine) -> anyhow::Result<T>,
{
    if engine.is_null() {
        set_error("the engine handle is NULL");
        return std::ptr::null_mut();
    }
    let engine = unsafe { &*engine };
    settled(catch_unwind(AssertUnwindSafe(|| f(engine))))
}

fn run_text<F>(engine: *mut LegadoEngine, f: F) -> *mut c_char
where
    F: FnOnce(&LegadoEngine) -> anyhow::Result<String>,
{
    if engine.is_null() {
        set_error("the engine handle is NULL");
        return std::ptr::null_mut();
    }
    let engine = unsafe { &*engine };
    settled_text(catch_unwind(AssertUnwindSafe(|| f(engine))))
}

#[no_mangle]
pub extern "C" fn legado_cancel(engine: *mut LegadoEngine) {
    if engine.is_null() {
        return;
    }
    unsafe { &*engine }.inner.cancel();
}

/// A copy the host owns, like every other string this library returns.
/// A cancellation scope for one call. Create it on the thread that will run the
/// call, cancel it from any thread, free it on the thread that created it.
pub struct LegadoCancel {
    token: std::sync::Arc<crate::cancel::CancelToken>,
    _bound: crate::cancel::Bound,
}

/// Binds a fresh token to the calling thread. Every call started on this thread
/// until `legado_cancel_scope_free` watches it too, so
/// `legado_cancel_scope_cancel` stops exactly those calls and leaves the rest of
/// the engine alone. The engine-wide `legado_cancel` still stops them as well.
#[no_mangle]
pub extern "C" fn legado_cancel_scope_new(engine: *mut LegadoEngine) -> *mut LegadoCancel {
    if engine.is_null() {
        return std::ptr::null_mut();
    }
    let token = crate::cancel::CancelToken::new();
    let bound = crate::cancel::bind(token.clone());
    Box::into_raw(Box::new(LegadoCancel {
        token,
        _bound: bound,
    }))
}

/// Stops the calls bound to this scope. Safe to call while they run, and from
/// another thread. One-shot, like `legado_cancel`.
#[no_mangle]
pub extern "C" fn legado_cancel_scope_cancel(scope: *mut LegadoCancel) {
    if scope.is_null() {
        return;
    }
    unsafe { &*scope }.token.cancel();
}

#[no_mangle]
pub extern "C" fn legado_cancel_scope_free(scope: *mut LegadoCancel) {
    if scope.is_null() {
        return;
    }
    unsafe { drop(Box::from_raw(scope)) };
}

#[no_mangle]
pub extern "C" fn legado_version() -> *mut c_char {
    owned(concat!("legado-engine ", env!("CARGO_PKG_VERSION")).to_string())
}

/// Releases a string returned by this library. `NULL` is a no-op, so hosts can
/// call it unconditionally.
///
/// # Safety
///
/// `text` must be a pointer this library handed out and not freed yet. Freeing
/// it twice, or freeing a string literal, is undefined behaviour.
#[no_mangle]
pub unsafe extern "C" fn legado_free(text: *mut c_char) {
    if text.is_null() {
        return;
    }
    drop(unsafe { CString::from_raw(text) });
}

/// Releases a byte buffer returned by `legado_image`.
///
/// # Safety
///
/// `data`/`len` must be exactly the pair `legado_image` produced, and freed
/// once. A different `len` corrupts the heap.
#[no_mangle]
pub unsafe extern "C" fn legado_free_bytes(data: *mut u8, len: usize) {
    if data.is_null() {
        return;
    }
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(data, len)) });
}

#[no_mangle]
pub extern "C" fn legado_open(config_json: *const c_char) -> *mut LegadoEngine {
    let parsed = catch_unwind(AssertUnwindSafe(|| {
        let config = if config_json.is_null() {
            OpenConfig::default()
        } else {
            let text = unsafe { CStr::from_ptr(config_json) }
                .to_str()
                .map_err(|_| "config JSON is not UTF-8".to_string())?;
            serde_json::from_str::<OpenConfig>(text)
                .map_err(|error| format!("config JSON: {error}"))?
        };
        let config = Config {
            storage_dir: config.storage_dir.as_deref().map(PathBuf::from),
            proxy: config.proxy,
            timeout_secs: config.timeout_secs,
            user_ns: config.user_ns,
            direct: config.direct,
        };
        Engine::new(config).map_err(|error| format!("{error:#}"))
    }));
    match parsed {
        Ok(Ok(inner)) => Box::into_raw(Box::new(LegadoEngine { inner })),
        Ok(Err(error)) => {
            set_error(error);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_error("panic while opening the engine");
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn legado_close(engine: *mut LegadoEngine) {
    if engine.is_null() {
        return;
    }
    unsafe { drop(Box::from_raw(engine)) };
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceSummary {
    name: String,
    url: String,
    group: String,
    kind: i32,
    enabled: bool,
    comment: String,
    search_url: String,
    explore_url: String,
    /// The discover page's filter panel (`exploreScreen`), so a host can draw it
    /// without re-implementing Legado's schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    explore_screen: Option<serde_json::Value>,
    has_js: bool,
}

#[no_mangle]
pub extern "C" fn legado_sources(json: *const c_char) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let text = text(json, "json")?;
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|error| anyhow::anyhow!("source JSON: {error}"))?;
        let values: Vec<serde_json::Value> = match value {
            serde_json::Value::Array(values) => values,
            other => vec![other],
        };
        let mut out = Vec::new();
        for value in values {
            let source = match crate::model::book_source::book_source_from_value(value) {
                Ok(source) => source,
                Err(_) => continue,
            };
            let url = source.book_source_url.trim().to_string();
            if url.is_empty() {
                continue;
            }
            let has_js = source
                .js_lib
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || serde_json::to_string(&source)
                    .map(|json| {
                        let lower = json.to_lowercase();
                        lower.contains("@js:") || lower.contains("<js>")
                    })
                    .unwrap_or(false);
            out.push(SourceSummary {
                name: if source.book_source_name.trim().is_empty() {
                    url.clone()
                } else {
                    source.book_source_name.clone()
                },
                url,
                group: source.book_source_group.clone().unwrap_or_default(),
                kind: source.book_source_type.unwrap_or(0),
                enabled: source.is_enabled(),
                comment: source.book_source_comment.clone().unwrap_or_default(),
                search_url: source.search_url.clone().unwrap_or_default(),
                explore_url: source.explore_url.clone().unwrap_or_default(),
                explore_screen: source
                    .explore_screen
                    .as_deref()
                    .map(str::trim)
                    .filter(|screen| !screen.is_empty())
                    .map(|screen| {
                        serde_json::from_str(screen)
                            .unwrap_or_else(|_| serde_json::Value::String(screen.to_string()))
                    }),
                has_js,
            });
        }
        if out.is_empty() {
            anyhow::bail!("this JSON has no book sources");
        }
        Ok(out)
    }));
    match result {
        Ok(Ok(values)) => {
            answer(serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_string()))
        }
        Ok(Err(error)) => {
            set_error(error);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_error("panic while parsing sources");
            std::ptr::null_mut()
        }
    }
}

/// The last failure on this thread, empty after a successful call. Owned: free it.
#[no_mangle]
pub extern "C" fn legado_last_error(_engine: *const LegadoEngine) -> *mut c_char {
    owned(ERROR.with(|cell| cell.borrow().clone()))
}

/// `{"supported": bool, "issues": [...], "warnings": [...]}` for one source or
/// an array of sources: what this engine can and cannot do with them.
#[no_mangle]
pub extern "C" fn legado_validate_source(json: *const c_char) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let text = text(json, "json")?;
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|error| anyhow::anyhow!("source JSON: {error}"))?;
        let values: Vec<serde_json::Value> = match value {
            serde_json::Value::Array(values) => values,
            other => vec![other],
        };
        let mut out = Vec::new();
        for value in values {
            let source = crate::model::book_source::book_source_from_value(value)?;
            out.push(source.check_support());
        }
        anyhow::ensure!(!out.is_empty(), "this JSON has no book sources");
        Ok(out)
    }));
    match result {
        Ok(Ok(values)) => {
            answer(serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_string()))
        }
        Ok(Err(error)) => {
            set_error_from(&error);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_error("panic while validating sources");
            std::ptr::null_mut()
        }
    }
}

/// `cancelled` / `timeout` / `network` / `http_status` / `rule` / `login` /
/// `config` / `unsupported` / `internal`, or `""` after a successful call.
/// Hosts use it instead of pattern-matching `legado_last_error` prose.
#[no_mangle]
pub extern "C" fn legado_last_error_code(_engine: *const LegadoEngine) -> *mut c_char {
    owned(ERROR_CODE.with(|cell| cell.borrow().clone()))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct EventIntent {
    kind: String,
    value: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Events {
    logs: Vec<String>,
    login: crate::parser::js::LoginEffects,
    explore: Vec<EventIntent>,
    warnings: Vec<String>,
}

/// Everything the engine wanted to tell the host but had no channel for:
/// `java.log` output, login and refresh intents (`source.login()`,
/// `java.reLoginView()`, `java.refreshExplore()`), explore actions
/// (`java.open`, `java.searchBook`, `java.openBook`) and warnings.
///
/// Taking them clears them. Reads this thread's state like every other call.
#[no_mangle]
pub extern "C" fn legado_take_events(engine: *mut LegadoEngine) -> *mut c_char {
    if engine.is_null() {
        set_error("the engine handle is NULL");
        return std::ptr::null_mut();
    }
    let events = Events {
        logs: crate::parser::js::take_js_logs(),
        login: crate::parser::js::take_login_effects(),
        explore: crate::parser::js::take_explore_intents()
            .into_iter()
            .map(|(kind, value)| EventIntent { kind, value })
            .collect(),
        warnings: crate::warning::take(),
    };
    match serde_json::to_string(&events) {
        Ok(json) => answer(json),
        Err(error) => {
            set_error(format!("serialize the events: {error}"));
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn legado_search(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    key: *const c_char,
    page: i32,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let key = text(key, "key")?;
        engine.inner.search(&source, key, page.max(1))
    })
}

#[no_mangle]
pub extern "C" fn legado_explore(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    url: *const c_char,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let url = text(url, "url")?;
        engine.inner.explore(&source, url)
    })
}

#[no_mangle]
pub extern "C" fn legado_explore_page(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    url: *const c_char,
    key: *const c_char,
    page: i32,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let url = text(url, "url")?;
        let key = if key.is_null() { "" } else { text(key, "key")? };
        engine.inner.explore_page(&source, url, key, page)
    })
}

#[no_mangle]
pub extern "C" fn legado_info(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    book_url: *const c_char,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let book_url = text(book_url, "book_url")?;
        engine.inner.info(&source, book_url)
    })
}

#[no_mangle]
pub extern "C" fn legado_toc(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    book_json: *const c_char,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let book: Book = serde_json::from_str(text(book_json, "book_json")?)
            .map_err(|error| anyhow::anyhow!("book JSON: {error}"))?;
        engine.inner.toc(&source, &book)
    })
}

/// `{"chapters": [...], "truncated": bool, "warnings": [...]}` — the shape
/// `legado_toc` cannot express: it stops at its page cap and says nothing.
#[no_mangle]
pub extern "C" fn legado_toc_ex(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    book_json: *const c_char,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let book: Book = serde_json::from_str(text(book_json, "book_json")?)
            .map_err(|error| anyhow::anyhow!("book JSON: {error}"))?;
        engine.inner.toc_outcome(&source, &book)
    })
}

#[no_mangle]
pub extern "C" fn legado_content(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    book_json: *const c_char,
    chapter_json: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let book: Book = serde_json::from_str(text(book_json, "book_json")?)
            .map_err(|error| anyhow::anyhow!("book JSON: {error}"))?;
        let chapter: BookChapter = serde_json::from_str(text(chapter_json, "chapter_json")?)
            .map_err(|error| anyhow::anyhow!("chapter JSON: {error}"))?;
        engine.inner.content(&source, &book, &chapter)
    })
}

/// `{"text": ..., "title": ..., "images": [...], "nextUrl": ...,
/// "truncated": bool, "warnings": [...]}` — `nextUrl` is the page the cap
/// stopped at, empty when the chapter ended; `images` is filled for comic
/// sources (`bookSourceType: 2`).
#[no_mangle]
pub extern "C" fn legado_content_ex(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    book_json: *const c_char,
    chapter_json: *const c_char,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let book: Book = serde_json::from_str(text(book_json, "book_json")?)
            .map_err(|error| anyhow::anyhow!("book JSON: {error}"))?;
        let chapter: BookChapter = serde_json::from_str(text(chapter_json, "chapter_json")?)
            .map_err(|error| anyhow::anyhow!("chapter JSON: {error}"))?;
        engine.inner.content_outcome(&source, &book, &chapter)
    })
}

/// `coverDecodeJs` applied to a cover URL: encrypted, signed and CDN-rewritten
/// covers come back as the URL an image loader can actually use.
#[no_mangle]
pub extern "C" fn legado_cover(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    cover_url: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        engine.inner.cover(&source, text(cover_url, "cover_url")?)
    })
}

/// The image's bytes, fetched with the source's headers, cookies and proxy.
/// `out_len` receives the length; release the buffer with
/// `legado_free_bytes(ptr, len)`. Returns NULL on failure (and sets `out_len`
/// to 0), so a host never has to guess whether it owns anything.
#[no_mangle]
pub extern "C" fn legado_image(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    url: *const c_char,
    referer: *const c_char,
    out_len: *mut usize,
) -> *mut u8 {
    if !out_len.is_null() {
        unsafe { *out_len = 0 };
    }
    if engine.is_null() {
        set_error("the engine handle is NULL");
        return std::ptr::null_mut();
    }
    let handle = unsafe { &*engine };
    let result = catch_unwind(AssertUnwindSafe(|| {
        let source = source(text(source_json, "source_json")?)?;
        let url = text(url, "url")?;
        let referer = if referer.is_null() {
            None
        } else {
            Some(text(referer, "referer")?)
        };
        handle.inner.image(&source, url, referer)
    }));
    match result {
        Ok(Ok(image)) => {
            clear_error();
            let bytes = image.bytes.into_boxed_slice();
            let len = bytes.len();
            let data = Box::into_raw(bytes) as *mut u8;
            if !out_len.is_null() {
                unsafe { *out_len = len };
            }
            data
        }
        Ok(Err(error)) => {
            set_error_from(&error);
            std::ptr::null_mut()
        }
        Err(panic) => {
            set_error(format!("engine panic: {}", panic_message(&*panic)));
            std::ptr::null_mut()
        }
    }
}

/// Renders an HTTP TTS engine for a piece of text:
/// `{"url": ..., "method": ..., "headers": {...}, "body": ..., "charset": ...}`.
/// The host fetches that URL and plays the audio; `speed` is `speakSpeed`
/// (Legado's default is 5). Requires `engine` for the script sandbox.
#[no_mangle]
pub extern "C" fn legado_tts_request(
    engine: *mut LegadoEngine,
    tts_json: *const c_char,
    spoken: *const c_char,
    speed: i32,
) -> *mut c_char {
    run_json(engine, |engine| {
        let tts: crate::model::http_tts::HttpTts =
            serde_json::from_str(text(tts_json, "tts_json")?)
                .map_err(|error| anyhow::anyhow!("tts JSON: {error}"))?;
        let speak_text = text(spoken, "text")?;
        engine.inner.tts_request(&tts, speak_text, speed as i64)
    })
}

#[no_mangle]
pub extern "C" fn legado_download(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    url: *const c_char,
    dest_path: *const c_char,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let url = text(url, "url")?;
        let dest = text(dest_path, "dest_path")?;
        if dest.trim().is_empty() {
            anyhow::bail!("dest_path is empty");
        }
        engine
            .inner
            .download(&source, url, std::path::Path::new(dest))
    })
}

/// Browser work requested on this thread (also carries the request descriptor
/// when a call failed with `browser_required`). Owned JSON array; free it.
#[no_mangle]
pub extern "C" fn legado_take_browser_requests() -> *mut c_char {
    let requests: Vec<crate::service::source_browser::BrowserRequest> =
        crate::service::book_service::take_show_browser_requests()
            .into_iter()
            .map(Into::into)
            .collect();
    match serde_json::to_string(&requests) {
        Ok(json) => owned(json),
        Err(_) => owned("[]".to_string()),
    }
}

/// Feeds a page captured by the host WebView back to the engine. Writes its
/// cookies into the source's cookie jar, remembers the rendered body for the
/// next retry of `requestUrl`, and marks `await_browser`/`startBrowserAwait`
/// completed so the source script can continue on retry.
#[no_mangle]
pub extern "C" fn legado_webview_result(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    result_json: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let result: crate::service::source_browser::WebViewResult =
            serde_json::from_str(text(result_json, "result_json")?)
                .map_err(|error| anyhow::anyhow!("webView result JSON: {error}"))?;
        engine.inner.provide_webview(&source, result)?;
        Ok(String::new())
    })
}

/// The source cookie jar as a JSON array of `CookieRecord`.
#[no_mangle]
pub extern "C" fn legado_cookies(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        engine.inner.cookies(&source)
    })
}

#[no_mangle]
pub extern "C" fn legado_clear_cookies(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        engine.inner.clear_cookies(&source)?;
        Ok(String::new())
    })
}

#[no_mangle]
pub extern "C" fn legado_eval(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    script: *const c_char,
    input: *const c_char,
    base_url: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let script = text(script, "script")?;
        let input = if input.is_null() {
            ""
        } else {
            text(input, "input")?
        };
        let base_url = if base_url.is_null() {
            ""
        } else {
            text(base_url, "base_url")?
        };
        engine.inner.eval(&source, script, input, base_url)
    })
}

#[no_mangle]
pub extern "C" fn legado_cookie_header(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    url: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let url = text(url, "url")?;
        engine.inner.cookie_header(&source, url)
    })
}

#[no_mangle]
pub extern "C" fn legado_set_cookie(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    url: *const c_char,
    cookie: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let url = text(url, "url")?;
        let cookie = text(cookie, "cookie")?;
        engine.inner.set_cookie(&source, url, cookie)?;
        Ok(String::new())
    })
}

#[no_mangle]
pub extern "C" fn legado_eval_rule(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    rule: *const c_char,
    body: *const c_char,
    base_url: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source = source(text(source_json, "source_json")?)?;
        let rule = text(rule, "rule")?;
        let body = text(body, "body")?;
        let base_url = text(base_url, "base_url")?;
        engine.inner.eval_rule(&source, rule, body, base_url)
    })
}

#[no_mangle]
pub extern "C" fn legado_import(engine: *mut LegadoEngine, raw: *const c_char) -> *mut c_char {
    let handle = if engine.is_null() {
        None
    } else {
        Some(unsafe { &*engine })
    };
    settled(catch_unwind(AssertUnwindSafe(|| {
        let body = text(raw, "text")?;
        match handle {
            Some(handle) => handle.inner.import(body),
            None => crate::import::import_text(body),
        }
    })))
}

#[no_mangle]
pub extern "C" fn legado_replace(
    rules_json: *const c_char,
    body: *const c_char,
    context_json: *const c_char,
    target: *const c_char,
) -> *mut c_char {
    settled(catch_unwind(AssertUnwindSafe(|| {
        let rules: Vec<crate::model::replace_rule::ReplaceRule> =
            serde_json::from_str(text(rules_json, "rules_json")?)
                .map_err(|error| anyhow::anyhow!("rules JSON: {error}"))?;
        let body = text(body, "text")?;
        let raw_context = if context_json.is_null() {
            ""
        } else {
            text(context_json, "context_json")?
        };
        let context = if raw_context.trim().is_empty() {
            ReplaceContext::default()
        } else {
            serde_json::from_str::<ReplaceContext>(raw_context)
                .map_err(|error| anyhow::anyhow!("context JSON: {error}"))?
        };
        let target = if target.is_null() {
            Target::Content
        } else {
            match text(target, "target")?.trim() {
                "" | "content" => Target::Content,
                "title" => Target::Title,
                other => anyhow::bail!("target must be \"title\" or \"content\", not {other:?}"),
            }
        };
        Ok(crate::parser::replace::apply(
            body, &rules, &context, target,
        ))
    })))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RssSourceSummary {
    name: String,
    url: String,
    group: String,
    enabled: bool,
    comment: String,
    sort_url: String,
    single_url: bool,
    has_js: bool,
}

#[no_mangle]
pub extern "C" fn legado_rss_sources(json: *const c_char) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let body = text(json, "json")?;
        let value: serde_json::Value =
            serde_json::from_str(body).map_err(|error| anyhow::anyhow!("source JSON: {error}"))?;
        let values = match value {
            serde_json::Value::Array(values) => values,
            other => vec![other],
        };
        let mut out = Vec::new();
        for value in values {
            let Ok(source) = rss_source_from_value(value) else {
                continue;
            };
            let url = source.source_url.trim().to_string();
            if url.is_empty() {
                continue;
            }
            let has_js = serde_json::to_string(&source)
                .map(|json| {
                    let lower = json.to_lowercase();
                    lower.contains("@js:") || lower.contains("<js>")
                })
                .unwrap_or(false);
            out.push(RssSourceSummary {
                name: if source.source_name.trim().is_empty() {
                    url.clone()
                } else {
                    source.source_name.clone()
                },
                url,
                group: source.source_group.clone().unwrap_or_default(),
                enabled: source.is_enabled(),
                comment: source.source_comment.clone().unwrap_or_default(),
                sort_url: source.sort_url.clone().unwrap_or_default(),
                single_url: source.single_url.unwrap_or(false),
                has_js,
            });
        }
        if out.is_empty() {
            anyhow::bail!("this JSON has no RSS sources");
        }
        Ok(out)
    }));
    match result {
        Ok(Ok(values)) => answer(serde_json::to_string(&values).unwrap_or_else(|_| "[]".into())),
        Ok(Err(error)) => {
            set_error(error);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_error("panic while parsing RSS sources");
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn legado_rss_articles(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    sort_url: *const c_char,
) -> *mut c_char {
    run_json(engine, |engine| {
        let source: RssSource = serde_json::from_str(text(source_json, "source_json")?)
            .map_err(|error| anyhow::anyhow!("source JSON: {error}"))?;
        let sort_url = if sort_url.is_null() {
            ""
        } else {
            text(sort_url, "sort_url")?
        };
        engine.inner.rss_articles(&source, sort_url)
    })
}

#[no_mangle]
pub extern "C" fn legado_rss_content(
    engine: *mut LegadoEngine,
    source_json: *const c_char,
    article_json: *const c_char,
) -> *mut c_char {
    run_text(engine, |engine| {
        let source: RssSource = serde_json::from_str(text(source_json, "source_json")?)
            .map_err(|error| anyhow::anyhow!("source JSON: {error}"))?;
        let article: RssArticle = serde_json::from_str(text(article_json, "article_json")?)
            .map_err(|error| anyhow::anyhow!("article JSON: {error}"))?;
        engine.inner.rss_content(&source, &article)
    })
}
