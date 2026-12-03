//! Covers, images and the `imageDecode`/`imageStyle` rules: the parts of a book
//! that are not text and used to be dropped on the floor.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use legado_engine::model::book::Book;
use legado_engine::model::book_chapter::BookChapter;
use legado_engine::model::book_source::BookSource;
use legado_engine::pipeline::{Config, Engine};

const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];

fn serve() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let referers = Arc::new(AtomicUsize::new(0));
    let seen = referers.clone();
    thread::spawn(move || {
        for stream in listener.incoming().take(32) {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_string();
            if request
                .to_lowercase()
                .contains("referer: https://novel.test/read/1")
            {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            let response = if path == "/cover.png" || path == "/img/1.png" {
                let mut head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    PNG.len()
                )
                .into_bytes();
                head.extend_from_slice(PNG);
                head
            } else if path == "/page" {
                let body = r#"<h1 id="t">Title</h1><div id="c">text<img src="/img/1.png"></div>"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            } else {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            };
            let _ = stream.write_all(&response);
        }
    });
    (port, referers)
}

fn engine() -> Engine {
    Engine::new(Config {
        direct: true,
        timeout_secs: Some(5),
        ..Config::default()
    })
    .unwrap()
}

fn source(port: u16, extra: serde_json::Value) -> BookSource {
    let mut value = serde_json::json!({
        "bookSourceName": "image",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
    });
    if let (Some(base), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in extra {
            base.insert(key.clone(), item.clone());
        }
    }
    serde_json::from_value(value).expect("parse the source")
}

#[test]
fn an_image_comes_back_byte_exact_with_the_engines_headers() {
    let (port, referers) = serve();
    let engine = engine();
    let source = source(port, serde_json::json!({}));

    let image = engine
        .image(
            &source,
            &format!("http://127.0.0.1:{port}/cover.png"),
            Some("https://novel.test/read/1"),
        )
        .expect("fetch the image");
    assert_eq!(image.bytes, PNG, "the bytes must not be decoded as text");
    assert!(
        image.content_type.starts_with("image/png"),
        "{}",
        image.content_type
    );
    assert_eq!(
        referers.load(Ordering::SeqCst),
        1,
        "the referer the host passed must reach the server"
    );
}

#[test]
fn a_missing_image_is_an_error_not_an_empty_file() {
    let (port, _) = serve();
    let engine = engine();
    let source = source(port, serde_json::json!({}));
    let error = engine
        .image(&source, &format!("http://127.0.0.1:{port}/nope.png"), None)
        .expect_err("a 404 must not look like success");
    assert!(error.to_string().contains("404"), "{error:#}");
}

#[test]
fn a_cover_without_a_script_is_left_alone() {
    let engine = engine();
    let source = source(1, serde_json::json!({}));
    assert_eq!(
        engine.cover(&source, "https://cdn.test/a.jpg").unwrap(),
        "https://cdn.test/a.jpg"
    );
}

#[test]
fn cover_decode_js_rewrites_the_url() {
    let engine = engine();
    let source = source(
        1,
        serde_json::json!({ "coverDecodeJs": "result.replace('/small/', '/large/')" }),
    );
    assert_eq!(
        engine
            .cover(&source, "https://cdn.test/small/a.jpg")
            .unwrap(),
        "https://cdn.test/large/a.jpg"
    );
}

#[test]
fn a_broken_cover_script_keeps_the_raw_url() {
    let engine = engine();
    let source = source(
        1,
        serde_json::json!({ "coverDecodeJs": "this is not javascript(" }),
    );
    assert_eq!(
        engine.cover(&source, "https://cdn.test/a.jpg").unwrap(),
        "https://cdn.test/a.jpg"
    );
}

#[test]
fn image_decode_and_image_style_reach_the_body() {
    let (port, _) = serve();
    let engine = engine();
    let source = source(
        port,
        serde_json::json!({
            "ruleContent": {
                "content": "#c@html",
                "imageDecode": "@js:'https://cdn.test'+result",
                "imageStyle": "width: 100%",
            }
        }),
    );
    let book = Book {
        book_url: format!("http://127.0.0.1:{port}/page"),
        ..Default::default()
    };
    let chapter = BookChapter {
        url: format!("http://127.0.0.1:{port}/page"),
        ..Default::default()
    };

    let text = engine
        .content(&source, &book, &chapter)
        .expect("read the chapter");
    assert!(
        text.contains(r#"src="https://cdn.test/img/1.png""#),
        "the decoded url is missing: {text}"
    );
    assert!(
        text.contains(r#"style="width: 100%""#),
        "the image style is missing: {text}"
    );
}

#[test]
fn an_image_regex_rule_can_rewrite_the_src() {
    let (port, _) = serve();
    let engine = engine();
    let source = source(
        port,
        serde_json::json!({
            "ruleContent": {
                "content": "#c@html",
                "imageDecode": "##/img/##/static/##",
            }
        }),
    );
    let book = Book {
        book_url: format!("http://127.0.0.1:{port}/page"),
        ..Default::default()
    };
    let chapter = BookChapter {
        url: format!("http://127.0.0.1:{port}/page"),
        ..Default::default()
    };
    let text = engine.content(&source, &book, &chapter).unwrap();
    assert!(text.contains(r#"src="/static/1.png""#), "{text}");
}

fn comic_source(port: u16, extra: serde_json::Value) -> BookSource {
    let mut base = source(port, extra);
    base.book_source_type = Some(2);
    base
}

#[test]
fn a_comic_source_returns_pages_instead_of_prose() {
    let (port, _) = serve();
    let engine = engine();
    let source = comic_source(
        port,
        serde_json::json!({ "ruleContent": { "content": "#c@html" } }),
    );
    let book = Book {
        book_url: format!("http://127.0.0.1:{port}/page"),
        ..Default::default()
    };
    let chapter = BookChapter {
        url: format!("http://127.0.0.1:{port}/page"),
        ..Default::default()
    };

    let outcome = engine
        .content_outcome(&source, &book, &chapter)
        .expect("read the comic page");
    assert_eq!(
        outcome.images,
        vec![format!("http://127.0.0.1:{port}/img/1.png")],
        "the page urls must be resolved against the chapter url"
    );
    assert!(outcome.text.is_empty(), "a comic page has no prose");

    let text = engine.content(&source, &book, &chapter).unwrap();
    assert_eq!(text, format!("http://127.0.0.1:{port}/img/1.png"));
}

#[test]
fn a_comic_rule_that_returns_a_json_array_is_understood() {
    let source = comic_source(
        1,
        serde_json::json!({
            "ruleContent": { "content": "@js:return ['https://cdn.test/1.jpg','/2.jpg'];" }
        }),
    );
    let book = Book {
        book_url: "https://comic.test/book/1".to_string(),
        ..Default::default()
    };
    let chapter = BookChapter {
        url: "https://comic.test/book/1/ch/2".to_string(),
        ..Default::default()
    };
    let images = legado_engine::parser::rule_engine::RuleEngine.content_images(
        &source,
        "<html></html>",
        &chapter.url,
    );
    assert_eq!(
        images,
        vec![
            "https://cdn.test/1.jpg".to_string(),
            "https://comic.test/2.jpg".to_string()
        ]
    );
    let _ = book;
}

#[test]
fn a_comic_source_applies_image_decode_per_page() {
    let (port, _) = serve();
    let source = comic_source(
        port,
        serde_json::json!({
            "ruleContent": {
                "content": "#c@html",
                "imageDecode": "@js:'https://cdn.test'+result",
            }
        }),
    );
    let images = legado_engine::parser::rule_engine::RuleEngine.content_images(
        &source,
        r#"<div id="c"><img src="/img/1.png"></div>"#,
        &format!("http://127.0.0.1:{port}/page"),
    );
    assert_eq!(images, vec!["https://cdn.test/img/1.png".to_string()]);
}
