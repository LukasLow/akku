//! Async FIFO counting semaphore with close support.

use super::wait::*;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};

/// An async counting semaphore with strict FIFO hand-off and [`close`](Self::close).
///
/// Permits are handed to queued waiters in arrival order. If the head waiter
/// requests more permits than are currently available, it receives the
/// available permits as a partial grant and blocks every waiter behind it until
/// its request is satisfied, cancelled, or closed.
///
/// # Unsatisfiable head requests and lock convoys
///
/// Requesting more permits than will ever be added (for example,
/// `acquire_many(5)` on a semaphore created with `4` permits and no subsequent
/// [`add_permits`](Self::add_permits)) stalls the head waiter and every waiter
/// behind it until [`add_permits`](Self::add_permits) supplies enough permits,
/// the head future is dropped (returning its partial grant to later waiters),
/// or [`close`](Self::close) is called.
///
/// Because released permits are handed directly to the next queued waiter,
/// throughput under heavy contention is bounded by scheduler wake/poll latency;
/// keep permit hold times short.
pub struct Semaphore {
    inner: StdMutex<State>,
}

impl Semaphore {
    /// Maximum number of permits a semaphore may hold or a single request may
    /// ask for.
    ///
    /// [`new`](Self::new), [`add_permits`](Self::add_permits), and
    /// [`acquire_many`](Self::acquire_many) panic if a count exceeds this limit.
    pub const MAX_PERMITS: usize = usize::MAX >> 3;

    /// Creates a new semaphore with `permits` initial permits.
    ///
    /// # Panics
    ///
    /// Panics if `permits > Self::MAX_PERMITS`.
    #[track_caller]
    pub const fn new(permits: usize) -> Self {
        assert!(permits <= Self::MAX_PERMITS, "exceeds MAX_PERMITS");
        Self {
            inner: StdMutex::new(State {
                available: permits,
                total: permits,
                closed: false,
                queue: WaitList::new(),
            }),
        }
    }

    /// Returns the number of unassigned permits currently available.
    ///
    /// Permits partially assigned to a waiting head request are not counted as
    /// available.
    pub fn available_permits(&self) -> usize {
        lock(&self.inner).available
    }

    /// Adds `n` permits to the semaphore, handing them to queued waiters first.
    ///
    /// # Panics
    ///
    /// Panics if adding `n` would cause the total permit count to exceed
    /// [`Self::MAX_PERMITS`].
    #[track_caller]
    pub fn add_permits(&self, n: usize) {
        let mut s = lock(&self.inner);
        assert!(n <= Self::MAX_PERMITS - s.total, "exceeds MAX_PERMITS");
        s.total += n;
        s.available += n;
        Self::dispatch(s)
    }

    /// Removes up to `n` currently available permits and returns how many were
    /// actually removed.
    pub fn forget_permits(&self, n: usize) -> usize {
        let mut s = lock(&self.inner);
        let n = n.min(s.available);
        s.available -= n;
        s.total -= n;
        n
    }

    /// Waits in FIFO order to acquire one permit.
    ///
    /// Returns [`AcquireError`] if the semaphore is closed before the permit is
    /// acquired. Cancellation-safe: dropping the future returns any assigned
    /// permit to the next waiter or the pool.
    pub async fn acquire(&self) -> Result<SemaphorePermit<'_>, AcquireError> {
        self.acquire_many(1).await
    }

    /// Waits in FIFO order to acquire `n` permits.
    ///
    /// `n == 0` returns a zero-permit guard immediately unless the semaphore is
    /// closed. Cancellation-safe: dropping the future returns any partial or
    /// full grant to subsequent waiters or the pool.
    ///
    /// # Panics
    ///
    /// Panics if `n > Self::MAX_PERMITS`.
    pub async fn acquire_many(&self, n: usize) -> Result<SemaphorePermit<'_>, AcquireError> {
        self.take(n).await?;
        Ok(SemaphorePermit { sem: self, n })
    }

    /// Waits in FIFO order to acquire one owned `'static` permit.
    ///
    /// Returns [`AcquireError`] if the semaphore is closed before the permit is
    /// acquired. Cancellation-safe.
    pub async fn acquire_owned(self: Arc<Self>) -> Result<SemaphoreOwnedPermit, AcquireError> {
        self.acquire_many_owned(1).await
    }

    /// Waits in FIFO order to acquire `n` owned `'static` permits.
    ///
    /// `n == 0` returns a zero-permit guard immediately unless closed.
    /// Cancellation-safe.
    ///
    /// # Panics
    ///
    /// Panics if `n > Self::MAX_PERMITS`.
    pub async fn acquire_many_owned(
        self: Arc<Self>,
        n: usize,
    ) -> Result<SemaphoreOwnedPermit, AcquireError> {
        self.take(n).await?;
        Ok(SemaphoreOwnedPermit { sem: self, n })
    }

    /// Attempts to acquire one permit immediately without waiting.
    ///
    /// Returns [`TryAcquireError::Closed`] if closed, or
    /// [`TryAcquireError::NoPermits`] if no unassigned permits are available or
    /// other waiters are queued ahead.
    pub fn try_acquire(&self) -> Result<SemaphorePermit<'_>, TryAcquireError> {
        self.try_acquire_many(1)
    }

    /// Attempts to acquire `n` permits immediately without waiting.
    ///
    /// Returns [`TryAcquireError::Closed`] if closed, or
    /// [`TryAcquireError::NoPermits`] if fewer than `n` unassigned permits are
    /// available or other waiters are queued ahead.
    #[track_caller]
    pub fn try_acquire_many(&self, n: usize) -> Result<SemaphorePermit<'_>, TryAcquireError> {
        self.try_take(n)?;
        Ok(SemaphorePermit { sem: self, n })
    }

    /// Attempts to acquire one owned permit immediately without waiting.
    pub fn try_acquire_owned(self: Arc<Self>) -> Result<SemaphoreOwnedPermit, TryAcquireError> {
        self.try_acquire_many_owned(1)
    }

    /// Attempts to acquire `n` owned permits immediately without waiting.
    #[track_caller]
    pub fn try_acquire_many_owned(
        self: Arc<Self>,
        n: usize,
    ) -> Result<SemaphoreOwnedPermit, TryAcquireError> {
        self.try_take(n)?;
        Ok(SemaphoreOwnedPermit { sem: self, n })
    }

    /// Blocks the current OS thread until one permit is acquired or the
    /// semaphore is closed.
    ///
    /// # Panics
    ///
    /// Panics if called from a thread currently driving an `akku::task`
    /// runtime (`block_on` or a spawned task poll). Note that `akku::task` has
    /// no background worker threads, foreign executors are not detected, and
    /// calling this from a `Drop` impl during unwinding on a runtime thread
    /// aborts the process.
    #[cfg(not(target_arch = "wasm32"))]
    #[track_caller]
    pub fn blocking_acquire(&self) -> Result<SemaphorePermit<'_>, AcquireError> {
        blocking(self.acquire())
    }

    /// Blocks the current OS thread until `n` permits are acquired or the
    /// semaphore is closed.
    ///
    /// # Panics
    ///
    /// Panics if `n > Self::MAX_PERMITS`, or if called from a thread currently
    /// driving an `akku::task` runtime. See
    /// [`blocking_acquire`](Self::blocking_acquire) for the non-detected
    /// deadlock and unwinding-abort cases.
    #[cfg(not(target_arch = "wasm32"))]
    #[track_caller]
    pub fn blocking_acquire_many(&self, n: usize) -> Result<SemaphorePermit<'_>, AcquireError> {
        blocking(self.acquire_many(n))
    }

    /// Closes the semaphore.
    ///
    /// Every queued and future `acquire*` call fails with [`AcquireError`], and
    /// every `try_acquire*` call fails with [`TryAcquireError::Closed`]. Any
    /// partial permits assigned to the head waiter are returned to the pool
    /// immediately. Held permits remain valid and return their permits when
    /// dropped. Idempotent.
    pub fn close(&self) {
        let mut s = lock(&self.inner);
        s.closed = true;
        if let Some(k) = s.queue.front() {
            let partial = s.queue.payload(k).held;
            s.available += partial;
        }
        let mut wakes = Vec::new();
        s.queue.close(&mut wakes);
        drop(s);
        wake_all(wakes)
    }

    /// Returns `true` if [`close`](Self::close) has been called.
    pub fn is_closed(&self) -> bool {
        lock(&self.inner).closed
    }
}

impl fmt::Debug for Semaphore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Semaphore")
            .field("available", &self.available_permits())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// A borrowed permit guard from a [`Semaphore`].
///
/// Dropping the guard returns its permits to the semaphore, handing them to
/// queued waiters first.
pub struct SemaphorePermit<'a> {
    sem: &'a Semaphore,
    n: usize,
}

impl SemaphorePermit<'_> {
    /// Returns the number of permits held by this guard.
    pub fn num_permits(&self) -> usize {
        self.n
    }

    /// Drops this guard without returning its permits to the semaphore.
    pub fn forget(mut self) {
        lock(&self.sem.inner).total -= self.n;
        self.n = 0
    }
}

impl fmt::Debug for SemaphorePermit<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SemaphorePermit")
            .field("permits", &self.n)
            .finish()
    }
}

impl Drop for SemaphorePermit<'_> {
    fn drop(&mut self) {
        self.sem.release(self.n)
    }
}

/// An [`Arc`]-owned permit guard from a [`Semaphore`].
///
/// Dropping the guard returns its permits to the semaphore, handing them to
/// queued waiters first.
pub struct SemaphoreOwnedPermit {
    sem: Arc<Semaphore>,
    n: usize,
}

impl SemaphoreOwnedPermit {
    /// Returns the number of permits held by this guard.
    pub fn num_permits(&self) -> usize {
        self.n
    }

    /// Drops this guard without returning its permits to the semaphore.
    pub fn forget(mut self) {
        lock(&self.sem.inner).total -= self.n;
        self.n = 0
    }

    /// Returns a reference to the underlying [`Arc<Semaphore>`].
    pub fn semaphore(&self) -> &Arc<Semaphore> {
        &self.sem
    }
}

impl fmt::Debug for SemaphoreOwnedPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SemaphoreOwnedPermit")
            .field("permits", &self.n)
            .finish()
    }
}

impl Drop for SemaphoreOwnedPermit {
    fn drop(&mut self) {
        self.sem.release(self.n)
    }
}

/// Error returned when acquiring permits from a closed [`Semaphore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcquireError(());

impl fmt::Display for AcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("semaphore closed")
    }
}

impl Error for AcquireError {}

/// Error returned by non-blocking [`Semaphore`] acquisition methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryAcquireError {
    /// The semaphore was closed.
    Closed,
    /// Not enough unassigned permits are available, or other tasks are queued ahead.
    NoPermits,
}

impl fmt::Display for TryAcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Closed => "semaphore closed",
            Self::NoPermits => "no permits available",
        })
    }
}

impl Error for TryAcquireError {}

struct Request {
    need: usize,
    held: usize,
}
struct State {
    available: usize,
    total: usize,
    closed: bool,
    queue: WaitList<Request>,
}
impl Semaphore {
    fn dispatch(mut s: std::sync::MutexGuard<'_, State>) {
        let mut wakes = Vec::new();
        while let Some(k) = s.queue.front() {
            let available = s.available;
            let req = s.queue.payload(k);
            let n = available.min(req.need - req.held);
            req.held += n;
            let done = req.held == req.need;
            s.available -= n;
            if !done {
                break;
            }
            s.queue.grant(&mut wakes);
        }
        drop(s);
        wake_committed(wakes)
    }
    pub(super) fn release(&self, n: usize) {
        let mut s = lock(&self.inner);
        s.available += n;
        Self::dispatch(s)
    }
    #[track_caller]
    pub(super) fn try_take(&self, n: usize) -> Result<(), TryAcquireError> {
        assert!(n <= Self::MAX_PERMITS, "exceeds MAX_PERMITS");
        let mut s = lock(&self.inner);
        if s.closed {
            return Err(TryAcquireError::Closed);
        }
        if s.available < n {
            return Err(TryAcquireError::NoPermits);
        }
        s.available -= n;
        Ok(())
    }
    pub(super) async fn take(&self, n: usize) -> Result<(), AcquireError> {
        assert!(n <= Self::MAX_PERMITS, "exceeds MAX_PERMITS");
        let mut ticket = Ticket::new(|k| {
            let mut s = lock(&self.inner);
            let (phase, r, w) = s.queue.remove(k).unwrap();
            if phase != Phase::Closed {
                s.available += r.held
            }
            Self::dispatch(s);
            isolate_waker(|| drop(w))
        });
        std::future::poll_fn(|cx| {
            if ticket.key.is_none() {
                std::task::ready!(poll_budget(cx));
            }
            let mut s = lock(&self.inner);
            if let Some(k) = ticket.key {
                if s.queue.phase(k) == Some(Phase::Queued) {
                    let old = s.queue.register(k, cx.waker());
                    drop(s);
                    drop(old);
                    return std::task::Poll::Pending;
                }
                ticket.key = None;
                let (phase, _, _) = s.queue.remove(k).unwrap();
                return ready(if phase == Phase::Granted {
                    Ok(())
                } else {
                    Err(AcquireError(()))
                });
            }
            if s.closed {
                return ready(Err(AcquireError(())));
            }
            if s.available >= n {
                s.available -= n;
                return ready(Ok(()));
            }
            let w = cx.waker().clone();
            let held = std::mem::take(&mut s.available);
            ticket.key = Some(s.queue.push(Some(w), Request { need: n, held }));
            std::task::Poll::Pending
        })
        .await
    }
}
