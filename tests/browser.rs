//! Host-driven browser flow: challenge/login detection, `webView` requests,
//! `startBrowserAwait` completion and cookie injection.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use legado_engine::error::{classify, Code};
use legado_engine::model::book::Book;
use legado_engine::model::book_chapter::BookChapter;
use legado_engine::model::book_source::BookSource;
use legado_engine::pipeline::{Config, Engine};
use legado_engine::service::book_service::take_show_browser_requests;
use legado_engine::service::source_browser::WebViewResult;
use legado_engine::service::webview_cookies::CookieRecord;

fn serve() -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for stream in listener.incoming().take(24) {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, extra, content_type, body) = match path.split('?').next().unwrap_or("/") {
                "/gated" => (
                    "403 Forbidden",
                    "",
                    "application/json",
                    r#"{"code":401,"message":"login required"}"#.to_string(),
                ),
                "/challenge" => (
                    "403 Forbidden",
                    "cf-mitigated: challenge\r\n",
                    "text/html; charset=utf-8",
                    "<title>Just a moment...</title><script src=\"/cdn-cgi/challenge-platform/x.js\"></script>"
                        .to_string(),
                ),
                "/plain" => (
                    "200 OK",
                    "",
                    "text/html; charset=utf-8",
                    "<div id=\"c\">plain network response</div>".to_string(),
                ),
                _ => ("404 Not Found", "", "text/plain", "not found".to_string()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\n{extra}Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (port, handle)
}

fn engine() -> Engine {
    Engine::new(Config::default()).expect("open the engine")
}

fn source(port: u16, json: serde_json::Value) -> BookSource {
    let mut value = serde_json::json!({
        "bookSourceName": "browser-test",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
    });
    for (key, item) in json.as_object().unwrap() {
        value[key] = item.clone();
    }
    serde_json::from_value(value).expect("parse source")
}

fn chapter(port: u16, path: &str) -> BookChapter {
    BookChapter {
        title: "c".to_string(),
        url: format!("http://127.0.0.1:{port}{path}"),
        ..Default::default()
    }
}

#[test]
fn login_check_js_sees_a_403_before_status_is_rejected() {
    let (port, _server) = serve();
    let engine = engine();
    let source = source(
        port,
        serde_json::json!({
            "ruleContent": { "content": "$.content" },
            "loginCheckJs": "var d=JSON.parse(result.body()); if(d.code===401){result=new Packages.io.legado.app.help.http.StrResponse(result.url(), JSON.stringify({content:'rewritten'}));} result",
        }),
    );
    let outcome = engine
        .content_outcome(&source, &Book::default(), &chapter(port, "/gated"))
        .expect("the 403 body must reach loginCheckJs");
    assert!(outcome.text.contains("rewritten"), "{:?}", outcome.text);
}

#[test]
fn a_file_source_reports_type_3_and_no_toc() {
    let engine = engine();
    let source: BookSource = serde_json::from_value(serde_json::json!({
        "bookSourceName": "file",
        "bookSourceUrl": "https://example.test",
        "bookSourceType": 3,
        "ruleBookInfo": { "name": "h1@text" },
    }))
    .unwrap();
    let book = Book {
        book_url: "https://example.test/book/1".to_string(),
        source_type: Some(3),
        ..Default::default()
    };
    let error = engine.toc(&source, &book).unwrap_err();
    assert_eq!(classify(&error), Code::Config);
    assert!(format!("{error:#}").contains("downloadUrls"));
}

#[test]
fn a_challenge_returns_a_browser_request_and_the_captured_page_is_used_on_retry() {
    let (port, _server) = serve();
    let engine = engine();
    let source = source(
        port,
        serde_json::json!({
            "ruleContent": { "content": "#c@text" },
        }),
    );
    let book = Book::default();
    let first = engine
        .content_outcome(&source, &book, &chapter(port, "/challenge"))
        .unwrap_err();
    assert_eq!(classify(&first), Code::Browser, "{first:#}");
    let requests = take_show_browser_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].reason.as_deref(), Some("challenge"));
    assert!(requests[0].url.ends_with("/challenge"));
    assert_eq!(
        requests[0].book_source_url.as_deref(),
        Some(source.book_source_url.as_str())
    );

    engine
        .provide_webview(
            &source,
            WebViewResult {
                request_url: requests[0].url.clone(),
                final_url: Some(requests[0].url.clone()),
                body: "<div id=\"c\">from browser</div>".to_string(),
                status: Some(200),
                headers: Default::default(),
                cookies: vec![CookieRecord {
                    name: "cf_clearance".to_string(),
                    value: "abc".to_string(),
                    domain: String::new(),
                    path: "/".to_string(),
                    secure: false,
                    http_only: true,
                }],
            },
        )
        .expect("provide webview result");

    let second = engine
        .content_outcome(&source, &book, &chapter(port, "/challenge"))
        .expect("the captured page must be parsed on retry");
    assert_eq!(second.text, "from browser");
    let cookie = engine
        .cookie_header(&source, &format!("http://127.0.0.1:{port}/"))
        .unwrap();
    assert!(cookie.contains("cf_clearance=abc"), "{cookie}");
}

#[test]
fn a_webview_url_option_asks_the_host_for_the_page() {
    let (port, _server) = serve();
    let engine = engine();
    let source = source(
        port,
        serde_json::json!({
            "ruleContent": { "content": "#c@text" },
        }),
    );
    let chapter = BookChapter {
        url: format!(
            "http://127.0.0.1:{port}/plain,{{\"webView\":true,\"webJs\":\"document.title\"}}"
        ),
        ..Default::default()
    };
    let error = engine
        .content_outcome(&source, &Book::default(), &chapter)
        .unwrap_err();
    assert_eq!(classify(&error), Code::Browser, "{error:#}");
    let requests = take_show_browser_requests();
    assert_eq!(requests[0].reason.as_deref(), Some("webView"));
    assert_eq!(requests[0].web_js.as_deref(), Some("document.title"));
    assert!(requests[0].url.ends_with("/plain"));
}

#[test]
fn start_browser_await_completes_on_retry() {
    let engine = engine();
    let source: BookSource = serde_json::from_value(serde_json::json!({
        "bookSourceName": "login-flow",
        "bookSourceUrl": "https://example.test",
    }))
    .unwrap();
    let script = "java.startBrowserAwait('https://login.example.test/form', '登录', false)";
    let error = engine
        .eval(&source, script, "", "https://example.test")
        .unwrap_err();
    assert_eq!(classify(&error), Code::Browser, "{error:#}");
    let requests = take_show_browser_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://login.example.test/form");

    engine
        .provide_webview(
            &source,
            WebViewResult {
                request_url: requests[0].url.clone(),
                final_url: Some(requests[0].url.clone()),
                body: String::new(),
                status: Some(200),
                headers: Default::default(),
                cookies: vec![],
            },
        )
        .unwrap();
    let out = engine
        .eval(&source, script, "", "https://example.test")
        .expect("completed browser flow returns on retry");
    assert!(out.contains("login.example.test"), "{out}");
    assert!(take_show_browser_requests().is_empty());
}
