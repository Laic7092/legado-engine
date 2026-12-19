//! The C ABI contract the hosts actually use: `_ex` shapes, error codes, and
//! two engines not sharing variables.

use std::ffi::{c_char, CStr, CString};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use legado_engine::abi::{
    legado_cancel_scope_cancel, legado_cancel_scope_free, legado_cancel_scope_new,
    legado_clear_cookies, legado_close, legado_content, legado_content_ex, legado_cookie_header,
    legado_cookies, legado_cover, legado_eval, legado_free, legado_free_bytes, legado_image,
    legado_last_error, legado_last_error_code, legado_open, legado_search, legado_sources,
    legado_take_browser_requests, legado_take_events, legado_toc_ex, legado_tts_request,
    legado_validate_source, legado_version, legado_webview_result, LegadoCancel, LegadoEngine,
};

fn c(value: &str) -> CString {
    CString::new(value).expect("no NUL")
}

/// Copies an owned answer out and releases it, the way a host should.
fn take(ptr: *mut c_char) -> String {
    assert!(!ptr.is_null(), "the call failed: {}", last_error());
    let text = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().to_string();
    unsafe { legado_free(ptr) };
    text
}

fn text(ptr: *mut c_char) -> String {
    take(ptr)
}

fn last_error() -> String {
    take(legado_last_error(std::ptr::null()))
}

fn last_code() -> String {
    take(legado_last_error_code(std::ptr::null()))
}

fn server(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().take(8) {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    port
}

fn open() -> *mut LegadoEngine {
    let engine = legado_open(std::ptr::null());
    assert!(!engine.is_null(), "open failed: {}", last_error());
    engine
}

#[test]
fn content_ex_reports_text_next_url_and_warnings() {
    let port = server(r#"<h1 id="t">Real Title</h1><div id="content"><p>Hello</p></div>"#);
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "abi",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
        "ruleContent": { "content": "#content@text##Hello##Hi##", "title": "#t@text" },
    })
    .to_string());
    let book =
        c(&serde_json::json!({ "bookUrl": format!("http://127.0.0.1:{port}/book") }).to_string());
    let chapter =
        c(&serde_json::json!({ "url": format!("http://127.0.0.1:{port}/c/1") }).to_string());

    let raw = text(legado_content_ex(
        engine,
        source.as_ptr(),
        book.as_ptr(),
        chapter.as_ptr(),
    ));
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("content_ex returns JSON");
    assert_eq!(parsed["text"], "Hi");
    assert_eq!(parsed["title"], "Real Title");
    assert_eq!(parsed["nextUrl"], "");
    assert_eq!(parsed["truncated"], false);
    assert!(
        parsed.get("warnings").is_none(),
        "nothing to warn about here: {raw}"
    );
    assert_eq!(last_code(), "", "a successful call clears the error code");
    assert_eq!(last_error(), "");
    legado_close(engine);
}

#[test]
fn toc_ex_returns_the_same_chapters_as_toc() {
    let port = server(r#"<div id="list"><a href="/c/1">One</a><a href="/c/2">Two</a></div>"#);
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "abi",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
        "ruleToc": { "chapterList": "#list@a", "chapterName": "text", "chapterUrl": "href" },
    })
    .to_string());
    let book =
        c(&serde_json::json!({ "bookUrl": format!("http://127.0.0.1:{port}/toc") }).to_string());

    let raw = text(legado_toc_ex(engine, source.as_ptr(), book.as_ptr()));
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("toc_ex returns JSON");
    let chapters = parsed["chapters"].as_array().expect("chapters array");
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[1]["title"], "Two");
    assert_eq!(parsed["truncated"], false);
    legado_close(engine);
}

#[test]
fn a_failed_call_reports_a_machine_readable_code() {
    let port = server(r#"<div id="content">unused</div>"#);
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "abi",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
        "ruleContent": { "content": "#missing@text" },
    })
    .to_string());
    let book =
        c(&serde_json::json!({ "bookUrl": format!("http://127.0.0.1:{port}/book") }).to_string());
    let chapter =
        c(&serde_json::json!({ "url": format!("http://127.0.0.1:{port}/c/1") }).to_string());

    let raw = legado_content(engine, source.as_ptr(), book.as_ptr(), chapter.as_ptr());
    assert!(raw.is_null(), "an empty rule result is an error");
    assert_eq!(last_code(), "rule", "error: {}", last_error());
    legado_close(engine);
}

#[test]
fn events_carry_logs_login_and_explore_intents() {
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "abi",
        "bookSourceUrl": "https://example.test",
    })
    .to_string());
    let empty = c("");
    text(legado_eval(
        engine,
        source.as_ptr(),
        c("java.log('hello'); source.login(); java.reLoginView(); java.openBook('/b/1'); java.searchBook('key', 'src'); 1")
            .as_ptr(),
        empty.as_ptr(),
        empty.as_ptr(),
    ));

    let raw = text(legado_take_events(engine));
    let events: serde_json::Value = serde_json::from_str(&raw).expect("events are JSON");
    assert!(
        events["logs"][0]
            .as_str()
            .unwrap_or_default()
            .contains("hello"),
        "events: {raw}"
    );
    assert_eq!(events["login"]["login"], true, "events: {raw}");
    assert_eq!(events["login"]["refresh"], true, "events: {raw}");
    let explore = events["explore"].as_array().expect("explore array");
    assert_eq!(explore.len(), 2);
    assert_eq!(explore[0]["kind"], "openBook");
    assert_eq!(explore[0]["value"], "/b/1");
    assert_eq!(explore[1]["kind"], "search");

    let again = text(legado_take_events(engine));
    let again: serde_json::Value = serde_json::from_str(&again).unwrap();
    assert_eq!(again["logs"].as_array().map(Vec::len), Some(0));
    assert_eq!(again["explore"].as_array().map(Vec::len), Some(0));
    assert_eq!(again["login"]["login"], false);
    legado_close(engine);
}

#[test]
fn two_handles_keep_their_variables_apart() {
    let first = open();
    let second = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "abi",
        "bookSourceUrl": "https://example.test",
    })
    .to_string());
    let empty = c("");

    text(legado_eval(
        first,
        source.as_ptr(),
        c("source.setVariable('token')").as_ptr(),
        empty.as_ptr(),
        empty.as_ptr(),
    ));
    let read_second = text(legado_eval(
        second,
        source.as_ptr(),
        c("source.getVariable()").as_ptr(),
        empty.as_ptr(),
        empty.as_ptr(),
    ));
    assert_eq!(
        read_second, "",
        "the second handle must not inherit the first handle's variables"
    );
    let read_first = text(legado_eval(
        first,
        source.as_ptr(),
        c("source.getVariable()").as_ptr(),
        empty.as_ptr(),
        empty.as_ptr(),
    ));
    assert_eq!(read_first, "token");
    legado_close(first);
    legado_close(second);
}

#[test]
fn validate_source_says_what_will_be_ignored() {
    let sources = c(&serde_json::json!([
        {
            "bookSourceName": "text",
            "bookSourceUrl": "https://example.test/a",
            "ruleContent": { "content": "#c@text", "payAction": "js:0" },
            "ruleReview": { "reviewUrl": "https://example.test/r" },
        },
        {
            "bookSourceName": "audio",
            "bookSourceUrl": "https://example.test/b",
            "bookSourceType": 1,
        }
    ])
    .to_string());
    let raw = text(legado_validate_source(sources.as_ptr()));
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("validate returns JSON");
    let checks = parsed.as_array().expect("one check per source");
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["supported"], true);
    let warnings = checks[0]["warnings"].as_array().expect("warnings array");
    assert!(warnings
        .iter()
        .any(|warning| warning.as_str().unwrap_or_default().contains("payAction")));
    assert!(warnings
        .iter()
        .any(|warning| warning.as_str().unwrap_or_default().contains("ruleReview")));
    assert_eq!(checks[1]["supported"], false);
    assert!(checks[1]["issues"][0]
        .as_str()
        .unwrap_or_default()
        .contains("audio"));
}

#[test]
fn an_audio_source_is_refused_instead_of_returning_empty_text() {
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "audio",
        "bookSourceUrl": "https://example.test",
        "bookSourceType": 1,
        "ruleContent": { "content": "#c@text" },
    })
    .to_string());
    let book = c(&serde_json::json!({ "bookUrl": "https://example.test/book" }).to_string());
    let chapter = c(&serde_json::json!({ "url": "https://example.test/c/1" }).to_string());
    let raw = legado_content(engine, source.as_ptr(), book.as_ptr(), chapter.as_ptr());
    assert!(
        raw.is_null(),
        "an audio source must not pretend to have text"
    );
    assert_eq!(last_code(), "unsupported", "error: {}", last_error());
    legado_close(engine);
}

#[test]
fn answers_are_owned_so_two_of_them_can_live_at_once() {
    let first = legado_version();
    let second = legado_version();
    assert!(!first.is_null() && !second.is_null());
    assert_ne!(first, second, "each answer needs its own buffer");
    let both = format!("{} / {}", take(first), take(second));
    assert!(both.starts_with("legado-engine "), "{both}");
}

#[test]
fn freeing_null_is_allowed() {
    unsafe {
        legado_free(std::ptr::null_mut());
        legado_free_bytes(std::ptr::null_mut(), 0);
    }
}

#[test]
fn a_failed_call_leaves_the_previous_answer_intact() {
    let engine = open();
    let answer = legado_version();
    let source = c(&serde_json::json!({
        "bookSourceName": "x",
        "bookSourceUrl": "https://example.test",
    })
    .to_string());
    let key = c("k");
    let failed = legado_search(engine, source.as_ptr(), key.as_ptr(), 1);
    assert!(failed.is_null());
    assert_eq!(
        take(answer),
        format!("legado-engine {}", env!("CARGO_PKG_VERSION")),
        "the earlier answer must survive the failure"
    );
    legado_close(engine);
}

fn hanging_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().take(8) {
            let Ok(mut stream) = stream else { continue };
            thread::spawn(move || {
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                thread::sleep(std::time::Duration::from_secs(30));
            });
        }
    });
    port
}

#[test]
fn a_cancel_scope_stops_its_call_without_poisoning_the_engine() {
    let port = hanging_server();
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "slow",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
        "searchUrl": "/s?q={{key}},{\"retry\":0}",
        "ruleSearch": { "bookList": "div.row", "name": "a@text" },
    })
    .to_string());
    let key = c("x");

    let scope = legado_cancel_scope_new(engine);
    assert!(!scope.is_null());
    let scope_addr = scope as usize;
    let canceller = thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(200));
        legado_cancel_scope_cancel(scope_addr as *mut LegadoCancel);
    });

    let answer = legado_search(engine, source.as_ptr(), key.as_ptr(), 1);
    assert!(answer.is_null(), "the cancelled call must not answer");
    assert_eq!(last_code(), "cancelled", "error: {}", last_error());
    canceller.join().unwrap();

    // The scope is spent; a new one (or none at all) starts clean.
    legado_cancel_scope_free(scope);
    let scope = legado_cancel_scope_new(engine);
    legado_cancel_scope_free(scope);
    let suspicious = c(&serde_json::json!({
        "bookSourceName": "slow",
        "bookSourceUrl": "https://example.test",
    })
    .to_string());
    let checked = legado_validate_source(suspicious.as_ptr());
    assert!(!checked.is_null());
    take(checked);
    assert_eq!(last_code(), "", "a successful call clears the last error");
    legado_close(engine);
}

#[test]
fn a_cancelled_scope_reports_cancelled_not_a_network_error() {
    let port = hanging_server();
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "slow",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
        "searchUrl": "/s?q={{key}},{\"retry\":0}",
        "ruleSearch": { "bookList": "div.row", "name": "a@text" },
    })
    .to_string());
    let key = c("x");
    let scope = legado_cancel_scope_new(engine);
    legado_cancel_scope_cancel(scope);
    let answer = legado_search(engine, source.as_ptr(), key.as_ptr(), 1);
    assert!(answer.is_null(), "error: {}", last_error());
    assert_eq!(last_code(), "cancelled", "error: {}", last_error());
    legado_cancel_scope_free(scope);
    legado_close(engine);
}

const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];

fn image_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().take(8) {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                PNG.len()
            )
            .into_bytes();
            response.extend_from_slice(PNG);
            let _ = stream.write_all(&response);
        }
    });
    port
}

#[test]
fn image_bytes_come_with_their_length_and_are_the_hosts_to_free() {
    let port = image_server();
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "images",
        "bookSourceUrl": format!("http://127.0.0.1:{port}"),
    })
    .to_string());
    let url = c(&format!("http://127.0.0.1:{port}/cover.png"));

    let mut len = 12345usize;
    let data = legado_image(
        engine,
        source.as_ptr(),
        url.as_ptr(),
        std::ptr::null(),
        &mut len,
    );
    assert!(!data.is_null(), "image failed: {}", last_error());
    assert_eq!(len, PNG.len());
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    assert_eq!(bytes, PNG, "the bytes must survive the trip unchanged");
    unsafe { legado_free_bytes(data, len) };

    let mut len = 7usize;
    let data = legado_image(
        engine,
        source.as_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        &mut len,
    );
    assert!(data.is_null());
    assert_eq!(len, 0, "a failed image must not leave a length behind");
    legado_close(engine);
}

#[test]
fn cover_decode_js_is_reachable_from_c() {
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "covers",
        "bookSourceUrl": "https://novel.test",
        "coverDecodeJs": "result.replace('small', 'large')",
    })
    .to_string());
    let url = c("https://cdn.test/small/1.jpg");
    let decoded = legado_cover(engine, source.as_ptr(), url.as_ptr());
    assert_eq!(take(decoded), "https://cdn.test/large/1.jpg");
    legado_close(engine);
}

#[test]
fn a_null_engine_is_reported_instead_of_failing_silently() {
    let source = c("{\"bookSourceUrl\":\"https://example.test\"}");
    let key = c("k");
    let answer = legado_search(std::ptr::null_mut(), source.as_ptr(), key.as_ptr(), 1);
    assert!(answer.is_null());
    let error = last_error();
    assert!(error.contains("NULL"), "{error}");
    assert_eq!(last_code(), "internal");
}

#[test]
fn an_http_tts_engine_renders_to_a_request_the_host_can_play() {
    let engine = open();
    let tts = c(&serde_json::json!({
        "name": "test-tts",
        "url": "https://tts.test/speak?t={{encodeURIComponent(speakText)}}&speed={{speakSpeed}}",
        "header": "{\"X-Token\":\"abc\"}",
        "contentType": "audio/mpeg",
    })
    .to_string());
    let text = c("第一章 你好");
    let rendered = legado_tts_request(engine, tts.as_ptr(), text.as_ptr(), 5);
    let parsed: serde_json::Value =
        serde_json::from_str(&take(rendered)).expect("tts returns JSON");
    assert_eq!(parsed["method"], "GET");
    let url = parsed["url"].as_str().unwrap_or_default();
    assert!(url.starts_with("https://tts.test/speak?t="), "{url}");
    assert!(url.contains("speed=5"), "{url}");
    assert!(
        url.contains("%E4%BD%A0%E5%A5%BD"),
        "the text must be encoded exactly once: {url}"
    );
    assert_eq!(parsed["headers"]["X-Token"], "abc");

    let empty = c("   ");
    assert!(legado_tts_request(engine, tts.as_ptr(), empty.as_ptr(), 5).is_null());
    assert_eq!(last_code(), "config", "error: {}", last_error());
    legado_close(engine);
}

#[test]
fn the_discover_filter_panel_is_handed_to_the_host() {
    let sources = c(&serde_json::json!([{
        "bookSourceName": "filters",
        "bookSourceUrl": "https://example.test/f",
        "exploreUrl": "https://example.test/list?cat={{key}}",
        "exploreScreen": "[{\"title\":\"分类\",\"url\":\"https://example.test/c/{{key}}\"}]",
    }])
    .to_string());
    let raw = take(legado_sources(sources.as_ptr()));
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("sources returns JSON");
    let screen = &parsed[0]["exploreScreen"];
    assert_eq!(screen[0]["title"], "分类", "{raw}");
    assert!(screen[0]["url"]
        .as_str()
        .unwrap_or_default()
        .contains("{{key}}"));
}

#[test]
fn browser_requests_and_webview_results_round_trip_through_c_abi() {
    let engine = open();
    let source = c(&serde_json::json!({
        "bookSourceName": "login-flow",
        "bookSourceUrl": "https://example.test",
    })
    .to_string());
    let script = c("java.startBrowserAwait('https://login.test/form', '登录', false)");
    let empty = c("");
    let first = legado_eval(
        engine,
        source.as_ptr(),
        script.as_ptr(),
        empty.as_ptr(),
        empty.as_ptr(),
    );
    assert!(first.is_null());
    assert_eq!(last_code(), "browser_required", "error: {}", last_error());
    let requests: serde_json::Value =
        serde_json::from_str(&take(legado_take_browser_requests())).expect("request JSON");
    assert_eq!(requests[0]["url"], "https://login.test/form");
    assert_eq!(requests[0]["reason"], "browser");

    let result = c(&serde_json::json!({
        "requestUrl": "https://login.test/form",
        "finalUrl": "https://login.test/form",
        "body": "",
        "status": 200,
        "cookies": [{
            "name": "sid",
            "value": "1",
            "domain": "login.test",
            "path": "/",
            "secure": true,
            "httpOnly": true
        }]
    })
    .to_string());
    let wrote = legado_webview_result(engine, source.as_ptr(), result.as_ptr());
    assert!(!wrote.is_null(), "error: {}", last_error());
    assert_eq!(take(wrote), "");

    let second = legado_eval(
        engine,
        source.as_ptr(),
        script.as_ptr(),
        empty.as_ptr(),
        empty.as_ptr(),
    );
    assert!(!second.is_null(), "error: {}", last_error());
    let output = take(second);
    assert!(output.contains("login.test/form"), "{output}");
    assert!(take(legado_take_browser_requests()).contains("[]"));

    let cookie_url = c("https://login.test/");
    let header = take(legado_cookie_header(
        engine,
        source.as_ptr(),
        cookie_url.as_ptr(),
    ));
    assert!(header.contains("sid=1"), "{header}");
    let stored: serde_json::Value =
        serde_json::from_str(&take(legado_cookies(engine, source.as_ptr()))).expect("cookies JSON");
    assert_eq!(stored[0]["name"], "sid");

    let cleared = legado_clear_cookies(engine, source.as_ptr());
    assert!(!cleared.is_null(), "error: {}", last_error());
    assert_eq!(take(cleared), "");
    let after = take(legado_cookie_header(
        engine,
        source.as_ptr(),
        cookie_url.as_ptr(),
    ));
    assert!(after.is_empty(), "{after}");
    legado_close(engine);
}
