//! Two engines in one process must not share anything: HTTP state, storage,
//! variables or QuickJS globals. Before this was fixed the first `legado_open`
//! won and every later handle silently borrowed its client and its JS context.

use std::path::PathBuf;

use legado_engine::model::book_source::BookSource;
use legado_engine::pipeline::{Config, Engine};

fn engine(tag: &str) -> (Engine, PathBuf) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "legado-isolation-{tag}-{}-{stamp}",
        std::process::id()
    ));
    let engine = Engine::new(Config {
        storage_dir: Some(dir.clone()),
        ..Default::default()
    })
    .expect("open the engine");
    (engine, dir)
}

fn source() -> BookSource {
    BookSource {
        book_source_url: "https://example.com/book".to_string(),
        ..Default::default()
    }
}

#[test]
fn source_variables_stay_inside_their_engine() {
    let (first, _first_dir) = engine("vars-first");
    let (second, _second_dir) = engine("vars-second");
    let source = source();

    first
        .eval(&source, "source.setVariable('a')", "", "")
        .expect("set the variable");
    assert_eq!(
        first
            .eval(&source, "source.getVariable()", "", "")
            .expect("read the variable"),
        "a"
    );
    assert_eq!(
        second
            .eval(&source, "source.getVariable()", "", "")
            .expect("read the variable"),
        "",
        "the second engine must not see the first engine's variable"
    );
}

#[test]
fn js_globals_stay_inside_their_engine() {
    let (first, _first_dir) = engine("globals-first");
    let (second, _second_dir) = engine("globals-second");
    let source = source();

    first
        .eval(&source, "globalThis.__leak = 'first'", "", "")
        .expect("write a global");
    assert_eq!(
        first
            .eval(&source, "globalThis.__leak", "", "")
            .expect("read a global"),
        "first",
        "the first engine keeps its own context warm"
    );
    assert_eq!(
        second
            .eval(&source, "typeof globalThis.__leak", "", "")
            .expect("read a global"),
        "undefined",
        "the second engine must get its own QuickJS context, even on the same thread"
    );
}

#[test]
fn the_js_store_follows_the_storage_dir() {
    let (first, first_dir) = engine("store-first");
    let (second, _second_dir) = engine("store-second");
    let source = source();

    first
        .eval(&source, "cache.putFile('k', 'first')", "", "")
        .expect("write the store");
    assert_eq!(
        first
            .eval(&source, "String(cache.getFile('k') || '')", "", "")
            .expect("read the store"),
        "first"
    );
    assert_eq!(
        second
            .eval(&source, "String(cache.getFile('k') || '')", "", "")
            .expect("read the store"),
        "",
        "another storage dir starts empty"
    );

    drop(first);
    let reopened = Engine::new(Config {
        storage_dir: Some(first_dir.clone()),
        ..Default::default()
    })
    .expect("reopen the engine");
    assert_eq!(
        reopened
            .eval(&source, "String(cache.getFile('k') || '')", "", "")
            .expect("read the store"),
        "first",
        "the store is reloaded from that engine's storage dir"
    );

    drop(reopened);
    drop(second);
    let _ = std::fs::remove_dir_all(first_dir);
}
