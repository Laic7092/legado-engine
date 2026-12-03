//! Things the caller should know about but that did not stop the call: a rule
//! regex the Rust engine cannot run, a toc that hit the page cap, a
//! `loginCheckJs` that rewrote the response.
//!
//! They surface as `warnings` in the `*_ex` results instead of being logged
//! into the void, so a host can tell "this page really is short" from "we
//! stopped early".

use std::cell::RefCell;

thread_local! {
    static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

const MAX_WARNINGS: usize = 64;

pub fn push(message: impl Into<String>) {
    let message = message.into();
    if message.trim().is_empty() {
        return;
    }
    tracing::debug!(target: "reader::warning", "{message}");
    WARNINGS.with(|warnings| {
        let mut warnings = warnings.borrow_mut();
        if warnings.len() >= MAX_WARNINGS {
            return;
        }
        if warnings.last().is_some_and(|last| last == &message) {
            return;
        }
        warnings.push(message);
    });
}

pub fn take() -> Vec<String> {
    WARNINGS.with(|warnings| std::mem::take(&mut *warnings.borrow_mut()))
}

pub fn clear() {
    take();
}

pub struct Collected<T> {
    pub value: T,
    pub warnings: Vec<String>,
}

/// Runs `f` and returns whatever it warned about. Nested calls are fine: the
/// outermost one drains, inner ones see an empty sink afterwards.
pub fn collect<T>(f: impl FnOnce() -> T) -> Collected<T> {
    clear();
    let value = f();
    Collected {
        value,
        warnings: take(),
    }
}
