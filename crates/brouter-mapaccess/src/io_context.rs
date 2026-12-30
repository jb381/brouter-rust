//! Thread-local request I/O context for propagating cancellation, deadlines, and
//! concurrency-permit yielding from blocking workers into synchronous `SegmentSource`
//! implementations (such as on-demand `.rd5` auto-download).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Hook allowing a synchronous `SegmentSource` blocking wait (such as waiting on an
/// on-demand `.rd5` HTTP download) to temporarily yield a concurrency permit during idle
/// I/O wait and re-acquire it before resuming CPU-bound routing.
pub trait BlockingWaitYielder: Send {
    /// Temporarily releases the currently held concurrency permit before an idle wait.
    fn release(&mut self);

    /// Re-acquires the concurrency permit after the wait completes.
    /// Returns `true` if the permit is held again, or `false` if the request was cancelled,
    /// timed out, or the semaphore was closed.
    fn reacquire(&mut self, cancel: &AtomicBool, deadline: Option<Instant>) -> bool;
}

/// A permit for hosts that do not limit concurrency.
impl BlockingWaitYielder for () {
    fn release(&mut self) {}

    fn reacquire(&mut self, _cancel: &AtomicBool, _deadline: Option<Instant>) -> bool {
        true
    }
}

struct RequestIoContext {
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
    yielder: Option<Box<dyn BlockingWaitYielder>>,
}

thread_local! {
    static REQUEST_IO_CTX: RefCell<Option<RequestIoContext>> = const { RefCell::new(None) };
}

/// RAII guard restoring the previous thread-local request I/O context on drop.
pub struct RequestIoGuard {
    prev: Option<RequestIoContext>,
}

impl std::fmt::Debug for RequestIoGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestIoGuard").finish_non_exhaustive()
    }
}

impl Drop for RequestIoGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        let _ = REQUEST_IO_CTX.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = prev;
            }
        });
    }
}

/// Installs a request I/O context on the current blocking worker thread until the returned
/// [`RequestIoGuard`] is dropped.
pub fn enter_request_io_context(
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
    yielder: Option<Box<dyn BlockingWaitYielder>>,
) -> RequestIoGuard {
    let next = RequestIoContext {
        cancel,
        deadline,
        yielder,
    };
    let prev = REQUEST_IO_CTX.with(|cell| cell.borrow_mut().replace(next));
    RequestIoGuard { prev }
}

/// The cancellation flag and deadline of a request, for passing on to a helper thread.
///
/// The helper needs a concurrency permit of its own.
#[derive(Debug, Clone)]
pub struct RequestIoHandle {
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
}

impl RequestIoHandle {
    /// Captures the current thread's request context, if it has one.
    pub fn current() -> Option<Self> {
        REQUEST_IO_CTX.with(|cell| {
            cell.borrow().as_ref().map(|ctx| Self {
                cancel: Arc::clone(&ctx.cancel),
                deadline: ctx.deadline,
            })
        })
    }

    /// Installs `permit` and the captured context, if any, on the current thread until the guard
    /// is dropped, which also gives the permit back.
    pub fn enter(this: Option<&Self>, permit: Box<dyn BlockingWaitYielder>) -> RequestIoGuard {
        let (cancel, deadline) = this.map_or_else(Default::default, |handle| {
            (Arc::clone(&handle.cancel), handle.deadline)
        });
        enter_request_io_context(cancel, deadline, Some(permit))
    }
}

/// Returns `true` if the current thread has an active request context whose cancellation
/// flag has been set.
pub fn current_request_cancelled() -> bool {
    REQUEST_IO_CTX
        .try_with(|cell| {
            cell.try_borrow()
                .ok()
                .and_then(|slot| slot.as_ref().map(|ctx| ctx.cancel.load(Ordering::Relaxed)))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// Returns the deadline of the current thread's request context, if any.
pub fn current_request_deadline() -> Option<Instant> {
    REQUEST_IO_CTX
        .try_with(|cell| {
            cell.try_borrow()
                .ok()
                .and_then(|slot| slot.as_ref().and_then(|ctx| ctx.deadline))
        })
        .ok()
        .flatten()
}

/// Returns `true` if the current request context has a deadline that has already elapsed.
pub fn current_request_expired() -> bool {
    current_request_deadline().is_some_and(|d| Instant::now() >= d)
}

/// Marks the current thread's request context as cancelled so every subsequent cancellation
/// check and upstream caller aborts promptly.
pub fn signal_request_cancelled() {
    let _ = REQUEST_IO_CTX.try_with(|cell| {
        if let Ok(slot) = cell.try_borrow()
            && let Some(ctx) = slot.as_ref()
        {
            ctx.cancel.store(true, Ordering::Relaxed);
        }
    });
}

/// Returns `true` when the current request has been cancelled or its deadline has elapsed.
pub fn current_request_aborted() -> bool {
    current_request_cancelled() || current_request_expired()
}

/// Executes `f` while temporarily releasing any concurrency permit held by the current
/// thread's [`BlockingWaitYielder`], then re-acquires the permit before returning unless
/// the request was cancelled or its deadline expired.
///
/// Returns `(output, permit_active)`. When `permit_active` is `false`, the request's cancel
/// flag is set so upstream callers abort promptly without performing unpermitted CPU work.
pub fn with_yielded_permit<R>(f: impl FnOnce() -> R) -> (R, bool) {
    let taken = REQUEST_IO_CTX
        .try_with(|cell| {
            let Ok(mut slot) = cell.try_borrow_mut() else {
                return None;
            };
            slot.as_mut().and_then(|ctx| {
                let yielder = ctx.yielder.take()?;
                Some((Arc::clone(&ctx.cancel), ctx.deadline, yielder))
            })
        })
        .ok()
        .flatten();

    let Some((cancel, deadline, mut yielder)) = taken else {
        let out = f();
        let active = !current_request_cancelled() && !current_request_expired();
        if !active {
            signal_request_cancelled();
        }
        return (out, active);
    };

    struct RestoreGuard {
        yielder: Option<Box<dyn BlockingWaitYielder>>,
    }

    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            if let Some(y) = self.yielder.take() {
                let _ = REQUEST_IO_CTX.try_with(|cell| {
                    if let Ok(mut slot) = cell.try_borrow_mut()
                        && let Some(ctx) = slot.as_mut()
                    {
                        ctx.yielder = Some(y);
                    }
                });
            }
        }
    }

    yielder.release();
    let mut restore = RestoreGuard {
        yielder: Some(yielder),
    };

    let out = f();

    let already_cancelled = cancel.load(Ordering::Relaxed);
    let expired = deadline.is_some_and(|d| Instant::now() >= d);
    let active = if already_cancelled || expired {
        cancel.store(true, Ordering::Relaxed);
        false
    } else if let Some(y) = restore.yielder.as_mut() {
        let ok = y.reacquire(&cancel, deadline);
        if !ok {
            cancel.store(true, Ordering::Relaxed);
        }
        ok
    } else {
        false
    };

    drop(restore);
    (out, active)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_threads_share_cancellation_and_deadline() {
        assert!(RequestIoHandle::current().is_none());
        let cancel = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let _guard = enter_request_io_context(Arc::clone(&cancel), Some(deadline), None);
        let handle = RequestIoHandle::current().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                {
                    let _guard = RequestIoHandle::enter(Some(&handle), Box::new(()));
                    assert_eq!(current_request_deadline(), Some(deadline));
                    signal_request_cancelled();
                }
                assert!(!current_request_cancelled());
            });
        });
        assert!(current_request_cancelled());
    }
}
