use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

pub const CANCELLED: &str = "cancelled";

#[derive(Debug, Default)]
pub struct CancelToken {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelToken {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(CANCELLED)
    }
}

impl std::error::Error for Cancelled {}

pub fn error() -> anyhow::Error {
    anyhow::Error::new(Cancelled)
}

pub fn is_cancelled(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Cancelled>().is_some()
}

thread_local! {
    static CURRENT: RefCell<Vec<Arc<CancelToken>>> = const { RefCell::new(Vec::new()) };
    /// Tokens a host bound to this thread (`legado_cancel_scope_new`). Calls pick
    /// them up so one call can be cancelled without touching its neighbours.
    static BOUND: RefCell<Vec<Arc<CancelToken>>> = const { RefCell::new(Vec::new()) };
}

pub struct Scope(());

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

pub fn scope(token: Arc<CancelToken>) -> Scope {
    CURRENT.with(|stack| stack.borrow_mut().push(token));
    Scope(())
}

/// Binds `token` to this thread until the guard drops. Every call started on the
/// thread then also watches the token, so cancelling it stops just those calls.
pub fn bind(token: Arc<CancelToken>) -> Bound {
    BOUND.with(|stack| stack.borrow_mut().push(token));
    Bound(())
}

pub struct Bound(());

impl Drop for Bound {
    fn drop(&mut self) {
        BOUND.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// The token bound to this thread, if any.
pub fn bound() -> Option<Arc<CancelToken>> {
    BOUND.with(|stack| stack.borrow().last().cloned())
}

/// Pushes the thread's bound token, if there is one, for the duration of a call.
pub fn bound_scope() -> Option<Scope> {
    bound().map(scope)
}

pub fn current() -> Option<Arc<CancelToken>> {
    CURRENT.with(|stack| stack.borrow().last().cloned())
}

fn tokens() -> Vec<Arc<CancelToken>> {
    CURRENT.with(|stack| stack.borrow().clone())
}

pub fn requested() -> bool {
    CURRENT.with(|stack| stack.borrow().iter().any(|token| token.is_cancelled()))
}

pub fn check() -> anyhow::Result<()> {
    if requested() {
        return Err(error());
    }
    Ok(())
}

const OUTER_POLL: std::time::Duration = std::time::Duration::from_millis(50);

pub async fn wait() {
    if tokens().is_empty() {
        return std::future::pending().await;
    }
    loop {
        if requested() {
            return;
        }
        let poll = tokio::time::sleep(OUTER_POLL);
        match current() {
            Some(token) => tokio::select! {
                biased;
                _ = token.cancelled() => {}
                _ = poll => {}
            },
            None => poll.await,
        }
    }
}

pub async fn guard<F: std::future::Future>(future: F) -> anyhow::Result<F::Output> {
    if requested() {
        return Err(error());
    }
    tokio::select! {
        biased;
        _ = wait() => Err(error()),
        value = future => Ok(value),
    }
}

#[derive(Debug, Clone)]
pub struct Canceller {
    current: Arc<Mutex<Arc<CancelToken>>>,
}

impl Canceller {
    pub fn new() -> Self {
        Self {
            current: Arc::new(Mutex::new(CancelToken::new())),
        }
    }

    pub fn token(&self) -> Arc<CancelToken> {
        self.lock().clone()
    }

    pub fn cancel(&self) {
        let fresh = CancelToken::new();
        let old = {
            let mut slot = self.lock();
            std::mem::replace(&mut *slot, fresh)
        };
        old.cancel();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Arc<CancelToken>> {
        self.current
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

impl Default for Canceller {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outer_cancel_stops_an_inner_scope() {
        let outer = CancelToken::new();
        let inner = CancelToken::new();
        let _outer = scope(outer.clone());
        let _inner = scope(inner.clone());
        assert!(!requested());
        outer.cancel();
        assert!(requested(), "the outer scope must not be shadowed");
        assert!(!inner.is_cancelled());
    }

    #[test]
    fn a_scope_is_the_token_of_this_thread() {
        let token = CancelToken::new();
        assert!(!requested());
        {
            let _scope = scope(token.clone());
            assert!(!requested());
            token.cancel();
            assert!(requested());
            assert!(check().is_err());
        }
        assert!(!requested(), "the token must be dropped with the scope");
    }

    #[test]
    fn an_outer_scope_comes_back_after_an_inner_one() {
        let outer = CancelToken::new();
        let inner = CancelToken::new();
        let guard = scope(outer.clone());
        {
            let _inner = scope(inner.clone());
            inner.cancel();
            assert!(requested());
        }
        assert!(!requested(), "the inner token must not leak outwards");
        outer.cancel();
        assert!(requested());
        drop(guard);
        assert!(!requested());
    }

    #[test]
    fn a_cancel_error_survives_context_layers() {
        let error = error().context("request the source");
        assert!(is_cancelled(&error));
        assert_eq!(format!("{error:#}"), "request the source: cancelled");
        let real = anyhow::anyhow!("the source answered 404");
        assert!(!is_cancelled(&real));
    }

    #[test]
    fn cancelling_is_one_shot_and_affects_calls_in_flight() {
        let canceller = Canceller::new();
        let running = canceller.token();
        canceller.cancel();
        assert!(running.is_cancelled(), "the call in flight is cancelled");
        let next = canceller.token();
        assert!(!next.is_cancelled(), "the next call starts clean");
        canceller.cancel();
        assert!(next.is_cancelled());
        assert!(!canceller.token().is_cancelled());
    }

    #[test]
    fn a_bound_token_cancels_only_its_own_thread() {
        let mine = CancelToken::new();
        let _bound = bind(mine.clone());
        assert!(bound().is_some());
        let other = std::thread::spawn(|| {
            let _scope = bound_scope();
            _scope.is_some()
        });
        assert!(
            !other.join().unwrap(),
            "this thread's binding must not follow it into another thread"
        );

        mine.cancel();
        assert!(!requested(), "a binding alone must not cancel ambient work");
        let call = bound_scope().expect("this thread still has its binding");
        assert!(requested(), "a call on this thread sees the bound cancel");
        drop(call);
    }

    #[test]
    fn a_bound_token_stops_the_call_it_is_bound_to() {
        let engine = CancelToken::new();
        let bound_token = CancelToken::new();
        let _bound = bind(bound_token.clone());
        let _engine_scope = scope(engine.clone());
        let _bound_scope = bound_scope();
        bound_token.cancel();
        assert!(requested(), "the bound token must stop the call");
        assert!(!engine.is_cancelled(), "the engine itself stays usable");
    }

    #[test]
    fn an_engine_cancel_reaches_a_call_with_a_bound_token() {
        let engine = CancelToken::new();
        let bound_token = CancelToken::new();
        let _bound = bind(bound_token.clone());
        let _engine_scope = scope(engine.clone());
        let _bound_scope = bound_scope();
        engine.cancel();
        assert!(requested(), "legado_cancel must not miss bound calls");
        assert!(!bound_token.is_cancelled());
    }

    #[test]
    fn a_token_that_is_already_cancelled_wakes_immediately() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let token = CancelToken::new();
        token.cancel();
        let fired = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_millis(200), token.cancelled())
                .await
                .is_ok()
        });
        assert!(fired, "a cancelled token must not make its waiter wait");
    }

    #[test]
    fn cancelling_from_another_thread_wakes_the_waiter() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let token = CancelToken::new();
        let _scope = scope(token.clone());
        let waiter = token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            waiter.cancel();
        });
        let started = std::time::Instant::now();
        let error = runtime
            .block_on(guard(std::future::pending::<()>()))
            .unwrap_err();
        assert!(is_cancelled(&error));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the waiter was not woken up"
        );
    }
}
