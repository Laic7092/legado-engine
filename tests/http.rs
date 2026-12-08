#![cfg(feature = "http")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use legado_engine::http::{
    ensure_private_dir, AuthMode, Limits, Server, ServerConfig, ShutdownHandle,
};
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// A tiny upstream site used by the engine
// ---------------------------------------------------------------------------

struct Upstream {
    addr: SocketAddr,
}

fn upstream() -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let addr = stream.local_addr().ok();
            thread::spawn(move || {
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let Ok(read) = stream.read(&mut buffer) else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&request);
                let path = text
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path.starts_with("/slow") {
                    thread::sleep(Duration::from_secs(10));
                }
                let (status, content_type, body) =
                    route(path, addr.map(|addr| addr.port()).unwrap_or(0));
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
            });
        }
    });
    Upstream { addr }
}

fn route(path: &str, _port: u16) -> (&'static str, &'static str, Vec<u8>) {
    if path.starts_with("/search") {
        let body = r#"
          <html><body>
            <div class="book">
              <h3>Book One</h3>
              <span class="author">Author One</span>
              <a href="/book/1">details</a>
              <img src="/cover.jpg">
              <p class="intro">Intro one</p>
            </div>
            <div class="book">
              <h3>Book Two</h3>
              <span class="author">Author Two</span>
              <a href="/book/2">details</a>
              <img src="/cover2.jpg">
              <p class="intro">Intro two</p>
            </div>
          </body></html>
        "#;
        return (
            "200 OK",
            "text/html; charset=utf-8",
            body.as_bytes().to_vec(),
        );
    }
    if path == "/book/1" {
        let body = r#"
          <html><body>
            <h1>Book One</h1>
            <span class="author">Author One</span>
            <img src="/cover.jpg">
            <div class="intro">Intro one</div>
            <a class="toc" href="/toc/1">toc</a>
          </body></html>
        "#;
        return (
            "200 OK",
            "text/html; charset=utf-8",
            body.as_bytes().to_vec(),
        );
    }
    if path == "/toc/1" {
        let body = r#"
          <html><body><ul class="chapters">
            <li><a href="/content/1">Chapter 1</a></li>
            <li><a href="/content/2">Chapter 2</a></li>
          </ul></body></html>
        "#;
        return (
            "200 OK",
            "text/html; charset=utf-8",
            body.as_bytes().to_vec(),
        );
    }
    if path == "/content/1" {
        let body = r#"<html><body><div id="content">Hello chapter text.</div></body></html>"#;
        return (
            "200 OK",
            "text/html; charset=utf-8",
            body.as_bytes().to_vec(),
        );
    }
    if path == "/file.bin" {
        return ("200 OK", "application/octet-stream", b"hello file".to_vec());
    }
    ("404 Not Found", "text/plain", b"missing".to_vec())
}

// ---------------------------------------------------------------------------
// Server under test
// ---------------------------------------------------------------------------

struct TestServer {
    addr: SocketAddr,
    token: String,
    storage: PathBuf,
    handle: ShutdownHandle,
    thread: JoinHandle<()>,
}

impl TestServer {
    fn start(allow_private: bool, max_body_bytes: usize) -> Self {
        let unique = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
        let storage = std::env::temp_dir().join(format!("legado-http-test-{unique}"));
        ensure_private_dir(&storage).unwrap();
        let token = format!("test-token-{unique}");
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            storage: storage.clone(),
            auth: AuthMode::Token(token.clone()),
            limits: Limits {
                max_body_bytes,
                call_timeout: Duration::from_secs(30),
                download_timeout: Duration::from_secs(30),
                rate_limit_per_sec: 0.0,
                ..Default::default()
            },
            cors_origins: vec!["http://example.test".to_string()],
            allow_private_networks: allow_private,
            trust_proxy: false,
            proxy: None,
            timeout_secs: Some(10),
            direct: true,
            user_ns: Some(format!("test-{unique}")),
            log_requests: false,
        };
        let (tx, rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
                .unwrap();
            let server = match runtime.block_on(Server::bind(config)) {
                Ok(server) => server,
                Err(error) => {
                    let _ = tx.send(Err(format!("{error:#}")));
                    return;
                }
            };
            let addr = server.local_addr();
            let handle = server.shutdown_handle();
            if tx.send(Ok((addr, handle.clone()))).is_err() {
                return;
            }
            let server = runtime.block_on(server.run()).expect("server run");
            drop(server);
        });
        let (addr, handle) = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("server did not start")
            .expect("server failed to start");
        Self {
            addr,
            token,
            storage,
            handle,
            thread,
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn stop(self) {
        self.handle.shutdown();
        self.thread.join().expect("server thread panicked");
        let _ = std::fs::remove_dir_all(&self.storage);
    }
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

async fn call(
    client: &Client,
    method: Method,
    url: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = client.request(method, url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("request");
    let status = response.status();
    let bytes = response.bytes().await.expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn source(upstream: &Upstream) -> Value {
    let base = format!("http://{}", upstream.addr);
    json!({
        "bookSourceName": "Test Source",
        "bookSourceUrl": base,
        "bookSourceType": 0,
        "searchUrl": "/search?key={{key}}&page={{page}}",
        "ruleSearch": {
            "bookList": "div.book",
            "name": "h3@text",
            "author": "span.author@text",
            "bookUrl": "a@href",
            "coverUrl": "img@src",
            "intro": "p.intro@text"
        },
        "ruleBookInfo": {
            "name": "h1@text",
            "author": "span.author@text",
            "intro": "div.intro@text",
            "coverUrl": "img@src",
            "tocUrl": "a.toc@href"
        },
        "ruleToc": {
            "chapterList": "ul.chapters li",
            "chapterName": "a@text",
            "chapterUrl": "a@href"
        },
        "ruleContent": {
            "content": "div#content@text"
        }
    })
}

fn slow_source(upstream: &Upstream) -> Value {
    let base = format!("http://{}", upstream.addr);
    json!({
        "bookSourceName": "Slow Source",
        "bookSourceUrl": base,
        "bookSourceType": 0,
        "searchUrl": "/slow?key={{key}}",
        "ruleSearch": {
            "bookList": "div.book",
            "name": "h3@text",
            "bookUrl": "a@href"
        }
    })
}

async fn add_source(client: &Client, server: &TestServer, source: Value) -> String {
    let (status, value) = call(
        client,
        Method::POST,
        &format!("{}/v1/sources", server.base()),
        Some(&server.token),
        Some(json!([source])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    value["added"][0]["id"]
        .as_str()
        .expect("added source id")
        .to_string()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn auth_is_required_and_health_is_not() {
    let server = TestServer::start(true, 1024 * 1024);
    let client = Client::new();
    block_on(async {
        let (status, value) = call(
            &client,
            Method::GET,
            &format!("{}/v1/version", server.base()),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(value["code"], "unauthorized");

        let (status, value) = call(
            &client,
            Method::GET,
            &format!("{}/v1/version", server.base()),
            Some(&server.token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["name"], "legado-http");

        let response = client
            .get(format!("{}/health", server.base()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    });
    server.stop();
}

#[test]
fn a_source_runs_through_search_toc_and_content() {
    let upstream = upstream();
    let server = TestServer::start(true, 1024 * 1024);
    let client = Client::new();
    block_on(async {
        let base = server.base();
        let id = add_source(&client, &server, source(&upstream)).await;

        let (status, value) = call(
            &client,
            Method::POST,
            &format!("{base}/v1/search"),
            Some(&server.token),
            Some(json!({ "sourceId": id, "key": "one", "page": 1 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let books = value["books"].as_array().unwrap();
        assert_eq!(books.len(), 2);
        let book = books[0].clone();
        assert_eq!(book["name"], "Book One");
        assert!(book["bookUrl"].as_str().unwrap().ends_with("/book/1"));

        let (status, value) = call(
            &client,
            Method::POST,
            &format!("{base}/v1/info"),
            Some(&server.token),
            Some(json!({ "sourceId": id, "bookUrl": book["bookUrl"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let book = value["book"].clone();
        assert_eq!(book["name"], "Book One");

        let (status, value) = call(
            &client,
            Method::POST,
            &format!("{base}/v1/toc"),
            Some(&server.token),
            Some(json!({ "sourceId": id, "book": book })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let chapters = value["chapters"].as_array().unwrap();
        assert_eq!(chapters.len(), 2);
        assert_eq!(value["truncated"], false);

        let (status, value) = call(
            &client,
            Method::POST,
            &format!("{base}/v1/content"),
            Some(&server.token),
            Some(json!({
                "sourceId": id,
                "book": book,
                "chapter": chapters[0],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(value["text"].as_str().unwrap().contains("Hello chapter"));

        let (status, value) = call(
            &client,
            Method::POST,
            &format!("{base}/v1/replace"),
            Some(&server.token),
            Some(json!({
                "text": "Hello chapter",
                "target": "content",
                "rules": [{
                    "name": "rename",
                    "pattern": "Hello",
                    "replacement": "Hi",
                    "scopeContent": true,
                    "scopeTitle": false,
                    "isEnabled": true,
                    "isRegex": false,
                    "order": 1
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["text"], "Hi chapter");

        let (status, value) = call(
            &client,
            Method::GET,
            &format!("{base}/v1/sources?kind=bookSource"),
            Some(&server.token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["total"], 1);
        assert_eq!(value["sources"][0]["id"], id);
    });
    server.stop();
}

#[test]
fn a_call_can_be_cancelled_by_id() {
    let upstream = upstream();
    let server = TestServer::start(true, 1024 * 1024);
    let client = Client::new();
    block_on(async {
        let base = server.base();
        let id = add_source(&client, &server, slow_source(&upstream)).await;
        let call_id = "cancel-call-01";
        let request = client
            .post(format!("{base}/v1/search"))
            .bearer_auth(&server.token)
            .header("x-legado-call-id", call_id)
            .json(&json!({ "sourceId": id, "key": "slow" }))
            .send();
        let request = tokio::spawn(request);
        let mut cancelled = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let (status, value) = call(
                &client,
                Method::DELETE,
                &format!("{base}/v1/calls/{call_id}"),
                Some(&server.token),
                None,
            )
            .await;
            if status == StatusCode::OK {
                assert_eq!(value["cancelled"], true);
                cancelled = true;
                break;
            }
            assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
        }
        assert!(cancelled, "the call never appeared in the registry");
        let response = request.await.expect("request task").expect("request");
        assert_eq!(response.status(), StatusCode::from_u16(499).unwrap());
        let value: Value = response.json().await.unwrap();
        assert_eq!(value["code"], "cancelled");
        assert_eq!(value["cancelled"], true);
    });
    server.stop();
}

#[test]
fn a_download_is_a_job_with_a_file() {
    let upstream = upstream();
    let server = TestServer::start(true, 1024 * 1024);
    let client = Client::new();
    block_on(async {
        let base = server.base();
        let id = add_source(&client, &server, source(&upstream)).await;
        let (status, value) = call(
            &client,
            Method::POST,
            &format!("{base}/v1/download"),
            Some(&server.token),
            Some(json!({
                "sourceId": id,
                "url": format!("http://{}/file.bin", upstream.addr),
                "filename": "book.bin"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{value}");
        let job_id = value["id"].as_str().unwrap().to_string();
        let call_id = value["callId"].as_str().unwrap().to_string();

        let mut job = Value::Null;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (status, value) = call(
                &client,
                Method::GET,
                &format!("{base}/v1/jobs/{job_id}"),
                Some(&server.token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{value}");
            job = value;
            if job["status"] == "succeeded" || job["status"] == "failed" {
                break;
            }
        }
        assert_eq!(job["status"], "succeeded", "{job}");
        assert_eq!(job["result"]["size"], 10);

        let response = client
            .get(format!("{base}/v1/jobs/{job_id}/file"))
            .bearer_auth(&server.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"hello file");

        let (status, _value) = call(
            &client,
            Method::DELETE,
            &format!("{base}/v1/calls/{call_id}"),
            Some(&server.token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    });
    server.stop();
}

#[test]
fn import_saves_the_sources_it_understood() {
    let upstream = upstream();
    let server = TestServer::start(true, 1024 * 1024);
    let client = Client::new();
    block_on(async {
        let source = source(&upstream);
        let payload = serde_json::to_string(&json!([source])).unwrap();
        let (status, value) = call(
            &client,
            Method::POST,
            &format!("{}/v1/import", server.base()),
            Some(&server.token),
            Some(json!({ "src": payload })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["saved"]["added"].as_array().unwrap().len(), 1);
        assert_eq!(value["bookSources"].as_array().unwrap().len(), 1);

        let (status, value) = call(
            &client,
            Method::GET,
            &format!("{}/v1/sources", server.base()),
            Some(&server.token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["total"], 1);
    });
    server.stop();
}

#[test]
fn request_bodies_are_bounded() {
    let server = TestServer::start(true, 256);
    let client = Client::new();
    block_on(async {
        let response = client
            .post(format!("{}/v1/sources", server.base()))
            .bearer_auth(&server.token)
            .json(
                &json!([{ "bookSourceName": "x".repeat(2048), "bookSourceUrl": "https://x.test" }]),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let value: Value = response.json().await.unwrap();
        assert_eq!(value["code"], "payload_too_large");
    });
    server.stop();
}

#[test]
fn metadata_urls_are_rejected() {
    let server = TestServer::start(false, 1024 * 1024);
    let client = Client::new();
    block_on(async {
        let (status, value) = call(
            &client,
            Method::POST,
            &format!("{}/v1/info", server.base()),
            Some(&server.token),
            Some(json!({
                "source": {
                    "bookSourceName": "example",
                    "bookSourceUrl": "https://example.com"
                },
                "bookUrl": "http://169.254.169.254/latest/meta-data/"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(value["code"], "ssrf_blocked");
    });
    server.stop();
}

#[test]
fn the_token_and_sources_land_in_private_files() {
    let upstream = upstream();
    let server = TestServer::start(true, 1024 * 1024);
    let client = Client::new();
    block_on(async {
        let _ = add_source(&client, &server, source(&upstream)).await;
    });
    let sources = std::fs::read_to_string(server.storage.join("sources.json")).unwrap();
    assert!(sources.contains("Test Source"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::fs::metadata(&server.storage)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir, 0o700);
        let file = std::fs::metadata(server.storage.join("sources.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file, 0o600);
    }
    server.stop();
}
