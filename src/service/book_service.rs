use std::cell::RefCell;

#[derive(Debug, Clone, Default)]
pub struct ShowBrowserRequest {
    pub url: String,
    pub html: Option<String>,
    pub preload_js: Option<String>,
    pub options: Option<serde_json::Value>,
    pub title: Option<String>,
    pub await_result: bool,
    pub panel_id: Option<String>,
    pub external_window: bool,
    pub book_source_url: Option<String>,
    pub await_panel_id: Option<String>,
    /// HTTP method a URL-option `webView` request needs (empty means GET).
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub web_js: Option<String>,
    pub delay_ms: u64,
    /// `webView`, `challenge`, `login` or `browser`.
    pub reason: Option<String>,
}

thread_local! {
    static PENDING: RefCell<Vec<ShowBrowserRequest>> = const { RefCell::new(Vec::new()) };
}

pub fn set_show_browser_request(request: ShowBrowserRequest) {
    PENDING.with(|pending| pending.borrow_mut().push(request));
}

pub fn has_show_browser_request() -> bool {
    PENDING.with(|pending| !pending.borrow().is_empty())
}

pub fn take_show_browser_request() -> Option<ShowBrowserRequest> {
    PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        if pending.is_empty() {
            None
        } else {
            Some(pending.remove(0))
        }
    })
}

pub fn take_show_browser_requests() -> Vec<ShowBrowserRequest> {
    PENDING.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}
