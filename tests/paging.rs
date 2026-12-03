//! The page caps are still there, but hitting one is reported instead of
//! silently truncating a toc or a chapter.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use legado_engine::model::book::Book;
use legado_engine::model::book_chapter::BookChapter;
use legado_engine::model::book_source::BookSource;
use legado_engine::pipeline::{Config, Engine};

fn serve() -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for stream in listener.incoming().take(200) {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let body = if let Some(page) = path.strip_prefix("/toc?page=") {
                let next = page.parse::<u32>().unwrap_or(1) + 1;
                format!(
                    r#"<a id="c" href="/c/{page}">Chapter {page}</a><a id="n" href="/toc?page={next}">next</a>"#
                )
            } else if path == "/short" {
                r#"<a id="c" href="/c/1">Only</a>"#.to_string()
            } else if let Some(page) = path.strip_prefix("/c/") {
                let next = page.parse::<u32>().unwrap_or(1) + 1;
                format!(r#"<div id="c">page {page}</div><a id="n" href="/c/{next}">next</a>"#)
            } else {
                String::new()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

fn source(port: u16) -> BookSource {
    serde_json::from_value(serde_json::json!({
        "bookSourceName": "paging",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
        "ruleToc": {
            "chapterList": "#c",
            "chapterName": "text",
            "chapterUrl": "href",
            "nextTocUrl": "#n@href"
        },
        "ruleContent": { "content": "#c@text", "nextContentUrl": "#n@href" },
    }))
    .expect("parse the source")
}

#[test]
fn a_toc_that_hits_the_page_cap_says_so() {
    let (port, _server) = serve();
    let engine = engine();
    let source = source(port);
    let book = Book {
        book_url: format!("http://127.0.0.1:{port}/toc?page=1"),
        ..Default::default()
    };

    let outcome = engine.toc_outcome(&source, &book).expect("read the toc");
    assert_eq!(
        outcome.chapters.len(),
        40,
        "the cap must still hold, otherwise a broken rule loops forever"
    );
    assert!(
        outcome.truncated,
        "the host must be told the toc was cut at the cap"
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("stopped after 40 pages")),
        "warnings: {:?}",
        outcome.warnings
    );
}

#[test]
fn a_chapter_with_more_pages_than_the_cap_reports_the_next_url() {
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
    assert!(outcome.text.contains("page 1"));
    assert!(outcome.text.contains("page 10"));
    assert!(!outcome.text.contains("page 11"));
    assert!(outcome.truncated);
    assert_eq!(
        outcome.next_url,
        format!("http://127.0.0.1:{port}/c/11"),
        "the caller needs the page it stopped at to continue"
    );
}

#[test]
fn a_short_book_is_not_reported_as_truncated() {
    let (port, _server) = serve();
    let engine = engine();
    let source = source(port);
    let book = Book {
        book_url: format!("http://127.0.0.1:{port}/short"),
        ..Default::default()
    };

    let outcome = engine.toc_outcome(&source, &book).expect("read the toc");
    assert_eq!(outcome.chapters.len(), 1);
    assert!(!outcome.truncated);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
}
