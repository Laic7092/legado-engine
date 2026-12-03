//! A retried POST can submit a login (or a "mark as read") twice, so only
//! idempotent methods are replayed.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use legado_engine::crawler::fetcher::{fetch, HttpMethod, RequestSpec};
use legado_engine::crawler::http_client::HttpClient;

fn server(status: &'static str) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    thread::spawn(move || {
        for stream in listener.incoming().take(16) {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            seen.fetch_add(1, Ordering::SeqCst);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno"
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (port, count)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn a_failed_post_is_not_replayed() {
    let (port, count) = server("500 Internal Server Error");
    let client = HttpClient::new(10, None).expect("client");
    let request = RequestSpec {
        url: format!("http://127.0.0.1:{port}/login"),
        method: HttpMethod::POST,
        body: Some("user=a&password=b".to_string()),
        ..Default::default()
    };

    let response = runtime()
        .block_on(fetch(&client, request))
        .expect("a 500 is still a response");
    assert_eq!(response.status, 500);
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "a POST must not be sent twice"
    );
}

#[test]
fn a_failed_get_is_still_replayed() {
    let (port, count) = server("500 Internal Server Error");
    let client = HttpClient::new(10, None).expect("client");
    let request = RequestSpec {
        url: format!("http://127.0.0.1:{port}/page"),
        ..Default::default()
    };

    let response = runtime()
        .block_on(fetch(&client, request))
        .expect("a 500 is still a response");
    assert_eq!(response.status, 500);
    assert_eq!(
        count.load(Ordering::SeqCst),
        3,
        "two retries on top of the first attempt"
    );
}
