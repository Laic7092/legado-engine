use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

use crate::crawler::fetcher::{FetchResponse, RequestSpec};
use crate::model::book_source::BookSource;
use crate::service::book_service::{set_show_browser_request, ShowBrowserRequest};
use crate::service::webview_cookies::CookieRecord;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPage {
    pub url: String,
    pub body: String,
}

/// A request the host should carry out in its platform WebView. The engine
/// never blocks on the browser: it returns `browser_required` and the host
/// feeds the resulting page/cookies back with `provide_webview`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowserRequest {
    pub url: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub title: Option<String>,
    pub html: Option<String>,
    pub preload_js: Option<String>,
    pub web_js: Option<String>,
    pub delay_ms: u64,
    pub await_result: bool,
    pub reason: String,
    pub book_source_url: Option<String>,
}

impl BrowserRequest {
    pub fn from_spec(source: &BookSource, spec: &RequestSpec, reason: &str) -> Self {
        let mut headers = BTreeMap::new();
        for (key, value) in &spec.headers {
            headers.insert(key.clone(), value.clone());
        }
        Self {
            url: spec.url.clone(),
            method: format!("{:?}", spec.method),
            headers,
            body: spec.body.clone(),
            title: None,
            html: None,
            preload_js: None,
            web_js: spec.web_js.clone(),
            delay_ms: spec.web_view_delay_time,
            await_result: true,
            reason: reason.to_string(),
            book_source_url: Some(source.book_source_url.clone())
                .filter(|url| !url.trim().is_empty()),
        }
    }
}

impl From<ShowBrowserRequest> for BrowserRequest {
    fn from(request: ShowBrowserRequest) -> Self {
        let mut headers = BTreeMap::new();
        for (key, value) in request.headers {
            headers.insert(key, value);
        }
        let method = if request.method.trim().is_empty() {
            "GET".to_string()
        } else {
            request.method.trim().to_ascii_uppercase()
        };
        let reason = request.reason.unwrap_or_else(|| "browser".to_string());
        Self {
            url: request.url,
            method,
            headers,
            body: request.body,
            title: request.title,
            html: request.html,
            preload_js: request.preload_js,
            web_js: request.web_js,
            delay_ms: request.delay_ms,
            await_result: request.await_result,
            reason,
            book_source_url: request.book_source_url,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WebViewResult {
    pub request_url: String,
    pub final_url: Option<String>,
    pub body: String,
    pub status: Option<u16>,
    pub headers: BTreeMap<String, String>,
    pub cookies: Vec<CookieRecord>,
}

/// The engine failed because the host must open a browser page. The message
/// starts with `browser_required` so hosts that only see prose can classify it.
#[derive(Debug, Clone)]
pub struct BrowserRequired {
    pub message: String,
}

impl BrowserRequired {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BrowserRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "browser_required: {}", self.message)
    }
}

impl std::error::Error for BrowserRequired {}

pub fn browser_required(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(BrowserRequired::new(message))
}

pub fn queue_for_spec(source: &BookSource, spec: &RequestSpec, reason: &str) {
    let request = BrowserRequest::from_spec(source, spec, reason);
    set_show_browser_request(ShowBrowserRequest {
        url: request.url,
        html: request.html,
        preload_js: request.preload_js,
        options: None,
        title: request.title,
        await_result: request.await_result,
        panel_id: None,
        external_window: false,
        book_source_url: request.book_source_url,
        await_panel_id: None,
        method: request.method,
        headers: request.headers.into_iter().collect(),
        body: request.body,
        web_js: request.web_js,
        delay_ms: request.delay_ms,
        reason: Some(request.reason),
    });
}

fn completion_key(source_url: &str, url: &str) -> String {
    format!("{}\n{}", source_url.trim(), url.trim())
}

static COMPLETED: OnceLock<Mutex<HashMap<String, BrowserPage>>> = OnceLock::new();

fn completed() -> &'static Mutex<HashMap<String, BrowserPage>> {
    COMPLETED.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn mark_completed(source_url: &str, url: &str, page: BrowserPage) {
    completed()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(completion_key(source_url, url), page);
}

pub fn is_completed(source_url: &str, url: &str) -> bool {
    completed()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains_key(&completion_key(source_url, url))
}

pub fn take_completed(source_url: &str, url: &str) -> Option<BrowserPage> {
    completed()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&completion_key(source_url, url))
}

pub fn await_browser(request: ShowBrowserRequest) -> Result<serde_json::Value, String> {
    let source_url = request.book_source_url.clone().unwrap_or_default();
    if let Some(page) = take_completed(&source_url, &request.url) {
        return Ok(serde_json::json!({ "url": page.url, "body": page.body }));
    }
    set_show_browser_request(ShowBrowserRequest {
        reason: Some("browser".to_string()),
        await_result: true,
        ..request
    });
    Err("browser_required".to_string())
}

pub fn await_external_window(request: ShowBrowserRequest) -> Result<BrowserPage, String> {
    let source_url = request.book_source_url.clone().unwrap_or_default();
    if let Some(page) = take_completed(&source_url, &request.url) {
        return Ok(page);
    }
    set_show_browser_request(ShowBrowserRequest {
        reason: Some("browser".to_string()),
        await_result: true,
        external_window: true,
        ..request
    });
    Err("browser_required".to_string())
}

pub fn request_external_window(request: ShowBrowserRequest) -> Result<(), String> {
    let source_url = request.book_source_url.clone().unwrap_or_default();
    if is_completed(&source_url, &request.url) {
        return Ok(());
    }
    set_show_browser_request(ShowBrowserRequest {
        reason: Some("browser".to_string()),
        await_result: false,
        external_window: true,
        ..request
    });
    Ok(())
}

/// Detects common interactive browser challenges (Cloudflare and similar)
/// without hard-coding any book source. A source's own `webView` flag still
/// takes precedence; this only lets ordinary sources recover when a response
/// is a JS challenge page instead of the expected HTML.
pub fn looks_like_challenge(response: &FetchResponse) -> bool {
    let cf_header = response.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("cf-mitigated")
            && value.to_ascii_lowercase().contains("challenge")
    });
    if cf_header {
        return true;
    }
    if response.status < 400 && response.body.len() > 60_000 {
        return false;
    }
    let lower = response.body.to_ascii_lowercase();
    let title_marker = lower.contains("<title>just a moment...</title>")
        || lower.contains("<title>just a moment</title>")
        || lower.contains("<title>attention required!")
        || lower.contains("checking your browser before accessing")
        || lower.contains("please wait... | cloudflare")
        || lower.contains("cf-browser-verification");
    let script_marker = lower.contains("/cdn-cgi/challenge-platform/")
        || lower.contains("cf-chl-")
        || lower.contains("__cf_chl_opt");
    let challenge_title = title_marker
        && (response.status >= 400
            || lower.contains("challenge-platform")
            || lower.contains("cf-chl")
            || lower.contains("cloudflare"));
    challenge_title || (script_marker && response.status >= 400)
}

/// A password form returned with 401/403 is a login wall rather than a
/// content page. Anything more site-specific belongs in `loginCheckJs`.
pub fn looks_like_login_page(response: &FetchResponse) -> bool {
    if !matches!(response.status, 401 | 403) {
        return false;
    }
    let lower = response.body.to_ascii_lowercase();
    (lower.contains("type=\"password\"")
        || lower.contains("type='password'")
        || lower.contains("name=\"password\"")
        || lower.contains("name='password'")
        || lower.contains("type=password"))
        && (lower.contains("<form") || lower.contains("<input"))
}

pub fn login_browser_url(source: &BookSource, response_url: &str) -> String {
    let raw = source.login_url.as_deref().unwrap_or_default().trim();
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return raw.to_string();
    }
    if raw.starts_with("//") {
        return format!("https:{raw}");
    }
    if raw.starts_with('/') {
        if let Ok(base) =
            url::Url::parse(response_url).or_else(|_| url::Url::parse(&source.book_source_url))
        {
            if let Ok(url) = base.join(raw) {
                return url.to_string();
            }
        }
    }
    if source.book_source_url.trim().starts_with("http") {
        source.book_source_url.trim().to_string()
    } else {
        response_url.to_string()
    }
}
