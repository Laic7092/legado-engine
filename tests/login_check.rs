//! `loginCheckJs` runs after every fetch, `*_ex` reports what the old API hid,
//! and `##` rules that the Rust regex engine rejects still work.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use legado_engine::model::book::Book;
use legado_engine::model::book_chapter::BookChapter;
use legado_engine::model::book_source::BookSource;
use legado_engine::pipeline::{Config, Engine};
use legado_engine::warning;

fn serve() -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for stream in listener.incoming().take(16) {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            eprintln!("test server: {path}");
            let (status, content_type, body) = match path.split('?').next().unwrap_or("/") {
                // Login-gated JSON API: the body is a 401 envelope, the real
                // content only appears once loginCheckJs rewrites it.
                "/c/1" => (
                    "200 OK",
                    "application/json",
                    r#"{"code":401,"message":"login required"}"#.to_string(),
                ),
                "/toc" => (
                    "200 OK",
                    "text/html; charset=utf-8",
                    r#"<div id="list"><a href="/c/1">Chapter 1</a></div>"#.to_string(),
                ),
                _ => ("404 Not Found", "text/html", "not found".to_string()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

fn source_with(port: u16, content_rule: &str, login_check: &str) -> BookSource {
    serde_json::from_value(serde_json::json!({
        "bookSourceName": "login",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
        "ruleContent": { "content": content_rule },
        "loginCheckJs": login_check,
    }))
    .expect("parse the source")
}

const REWRITE_LOGIN: &str = r#"
    var data = JSON.parse(result.body());
    if (data.code === 401) {
        result = new Packages.io.legado.app.help.http.StrResponse(
            result.url(),
            JSON.stringify({ content: '<p>Logged in</p>' })
        );
    }
    result
"#;

fn source(port: u16) -> BookSource {
    source_with(port, "$.content", REWRITE_LOGIN)
}

#[test]
fn login_check_js_replaces_a_login_gated_response() {
    let (port, _server) = serve();
    let engine = engine();
    let source = source(port);
    let book = Book::default();
    let chapter = BookChapter {
        url: format!("http://127.0.0.1:{port}/c/1"),
        ..Default::default()
    };

    let outcome = engine
        .content_outcome(&source, &book, &chapter)
        .expect("read the chapter");
    assert!(
        outcome.text.contains("Logged in"),
        "loginCheckJs must replace the 401 envelope: {}",
        outcome.text
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("loginCheckJs")),
        "the host must be told the body was replaced: {:?}",
        outcome.warnings
    );
}

#[test]
fn login_check_js_errors_do_not_lose_the_content() {
    let (port, _server) = serve();
    let engine = engine();
    // A login script that throws must not cost the caller the response.
    let source = source_with(port, "$.message", "throw new Error('boom')");
    let book = Book::default();
    let chapter = BookChapter {
        url: format!("http://127.0.0.1:{port}/c/1"),
        ..Default::default()
    };

    let outcome = engine
        .content_outcome(&source, &book, &chapter)
        .expect("the chapter is still readable");
    assert!(
        outcome.text.contains("login required"),
        "the raw body must survive a broken loginCheckJs: {}",
        outcome.text
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("loginCheckJs failed")),
        "the failure must surface as a warning: {:?}",
        outcome.warnings
    );
}

#[test]
fn a_java_regex_the_rust_engine_rejects_still_runs() {
    warning::clear();
    let replaced = legado_engine::util::text::apply_regex_replace("abc", "(?<=a)b", "X");
    assert_eq!(
        replaced, "aXc",
        "the JavaScript fallback must replace the match"
    );
    let warnings = warning::take();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("JavaScript")),
        "falling back must be reported: {warnings:?}"
    );
}
