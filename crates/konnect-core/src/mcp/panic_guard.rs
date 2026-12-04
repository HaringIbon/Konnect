//! Panics stop at the tool-call boundary (review F-PANIC1).
//!
//! The stdio transport awaits each message inline on the main task, and a
//! tool call awaits its handler inline, so an unwinding panic in any handler
//! (an overflow in a debug build, an `expect` on input nobody foresaw) ended
//! the whole server: no reply, and the in-memory state (DRC cache, editor
//! observations that gate file fallbacks, call history) lost. [`CatchUnwind`]
//! polls a future inside `std::panic::catch_unwind` and turns a panic into a
//! value, so the caller can answer with an error and keep serving.
//!
//! What a caught panic leaves behind:
//! - `tokio` locks (router, observability) do not poison; their guards drop
//!   during unwinding.
//! - The `std::sync::Mutex`es that live for the server's lifetime
//!   (`QueryCache`, `BoardSessionMemory`) recover a poisoned lock instead of
//!   panicking on every later call: each critical section is a single map
//!   insert, lookup or removal, so the map is whole whichever way it ended.
//! - File locks Konnect takes (the route log's `*.json.lock`) are RAII guards
//!   and are removed during unwinding. Konnect never creates KiCad's own
//!   `~*.lck` editor locks.
//! - Writes go through temporary files and a rename, so a panic leaves the
//!   old file or the new one, never half of one; but a tool that panicked
//!   after one write and before another may have changed some files (or the
//!   live board) and not others. The reply says so.
//! - Out-of-memory aborts and panics with `panic = "abort"` cannot be caught.

use std::any::Any;
use std::cell::RefCell;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Once;
use std::task::{Context, Poll};

thread_local! {
    /// Where the last panic on this thread happened, set by the hook below.
    static LAST_PANIC_AT: RefCell<Option<String>> = const { RefCell::new(None) };
}

static HOOK: Once = Once::new();

/// Records each panic's location for [`describe`], then runs the hook that
/// was installed before (by default: the message on stderr).
fn install_location_hook() {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let at = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
            LAST_PANIC_AT.with(|cell| *cell.borrow_mut() = at);
            previous(info);
        }));
    });
}

/// A future whose panics come back as `Err(payload)`.
pub struct CatchUnwind<F> {
    inner: F,
}

impl<F: Future + Unpin> CatchUnwind<F> {
    pub fn new(inner: F) -> Self {
        install_location_hook();
        CatchUnwind { inner }
    }
}

impl<F: Future + Unpin> Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        LAST_PANIC_AT.with(|cell| *cell.borrow_mut() = None);
        let inner = &mut self.inner;
        match catch_unwind(AssertUnwindSafe(|| Pin::new(inner).poll(cx))) {
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

/// The panic message (a `&str` or `String` payload) and, when the hook saw
/// it on this thread, where it happened.
pub fn describe(payload: &(dyn Any + Send)) -> String {
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic with a non-text payload".to_string());
    match LAST_PANIC_AT.with(|cell| cell.borrow_mut().take()) {
        Some(at) => format!("{message} (at {at})"),
        None => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicking_future_becomes_an_error_with_its_message_and_place() {
        let ok = CatchUnwind::new(Box::pin(async { 7 })).await;
        assert_eq!(ok.unwrap(), 7);
        let fut: Pin<Box<dyn Future<Output = u32> + Send>> = Box::pin(async {
            tokio::task::yield_now().await;
            let v: Vec<u32> = Vec::new();
            v[3]
        });
        let err = CatchUnwind::new(fut).await.unwrap_err();
        let text = describe(err.as_ref());
        assert!(text.contains("index out of bounds") && text.contains("panic_guard.rs"), "{text}");
        let err = CatchUnwind::new(Box::pin(async { std::panic::panic_any(5u8) })).await.unwrap_err();
        assert!(describe(err.as_ref()).starts_with("a panic with a non-text payload"));
    }
}
