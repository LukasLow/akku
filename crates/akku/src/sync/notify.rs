//! Single-permit and broadcast async task notification.

use super::wait::*;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use std::task::{Context, Poll};

/// Wakes a single waiting task (storing at most one permit when nobody waits)
/// or all currently waiting tasks.
///
/// [`notify_one`](Self::notify_one) hands a permit to the oldest queued waiter
/// in FIFO order, or stores a single permit if no waiter is queued (repeated
/// calls coalesce to one stored permit). [`notify_waiters`](Self::notify_waiters)
/// completes every [`Notified`] future created before that call and stores no
/// permit.
///
/// Cancellation-safe: dropping a [`Notified`] future that already received a
/// `notify_one` permit forwards that permit to the next queued waiter (or
/// stores it if none remains). A `notify_waiters` wakeup is never forwarded.
pub struct Notify {
    inner: StdMutex<State>,
}

impl Notify {
    /// Creates a new `Notify` with no stored permit.
    ///
    /// This constructor is `const` and performs no heap allocation.
    pub const fn new() -> Self {
        Self {
            inner: StdMutex::new(State {
                stored: false,
                epoch: 0,
                queue: WaitList::new(),
            }),
        }
    }

    /// Creates a [`Notified`] future that completes after receiving a
    /// [`notify_one`](Self::notify_one) permit or a subsequent
    /// [`notify_waiters`](Self::notify_waiters) call.
    ///
    /// The future captures the `notify_waiters` epoch at creation time, before
    /// it is ever polled.
    pub fn notified(&self) -> Notified<'_> {
        Notified {
            notify: self,
            epoch: lock(&self.inner).epoch,
            key: None,
            done: false,
        }
    }

    /// Hands a notification permit to the oldest queued waiter, or stores one
    /// permit if no waiter is currently queued.
    ///
    /// At most one permit is stored; additional calls while a permit is already
    /// stored have no further effect.
    pub fn notify_one(&self) {
        let mut s = lock(&self.inner);
        let mut wakes = Vec::new();
        s.one(&mut wakes);
        drop(s);
        wake_all(wakes)
    }

    /// Completes every [`Notified`] future created before this call.
    ///
    /// Unlike [`notify_one`](Self::notify_one), this method does not store a
    /// permit for futures created afterwards.
    pub fn notify_waiters(&self) {
        let mut s = lock(&self.inner);
        s.epoch = s.epoch.wrapping_add(1);
        let mut wakes = Vec::new();
        s.queue.close(&mut wakes);
        drop(s);
        wake_all(wakes)
    }
}

impl Default for Notify {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Notify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Notify").finish_non_exhaustive()
    }
}

/// Future returned by [`Notify::notified`].
///
/// This future is [`Unpin`], [`Send`], and [`Sync`]. Dropping it before
/// observing a [`Notify::notify_one`] permit forwards that permit to the next
/// waiter (or stores it if no waiter remains).
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Notified<'a> {
    notify: &'a Notify,
    epoch: u64,
    key: Option<WaitKey>,
    done: bool,
}

impl Notified<'_> {
    /// Registers this future in the waiter queue without a waker so a
    /// subsequent [`Notify::notify_one`] is handed to it even before its first
    /// poll.
    ///
    /// Returns `true` if the future is already notified (either by a stored
    /// permit or a `notify_waiters` call after this future was created).
    pub fn enable(&mut self) -> bool {
        self.check(None)
    }
}

impl Future for Notified<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.key.is_none() {
            std::task::ready!(poll_budget(cx));
        }
        if !this.check(Some(cx.waker())) {
            return Poll::Pending;
        }
        if let Some(k) = this.key.take() {
            let removed = lock(&this.notify.inner).queue.remove(k);
            drop(removed)
        }
        this.done = true;
        ready(())
    }
}

impl fmt::Debug for Notified<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Notified")
            .field("done", &self.done)
            .finish()
    }
}

impl Drop for Notified<'_> {
    fn drop(&mut self) {
        if let Some(k) = self.key {
            let mut s = lock(&self.notify.inner);
            let mut wakes = Vec::new();
            let (phase, _, w) = s.queue.remove(k).unwrap();
            if phase == Phase::Granted {
                s.one(&mut wakes)
            }
            drop(s);
            wake_committed(wakes);
            isolate_waker(|| drop(w))
        }
    }
}

struct State {
    stored: bool,
    epoch: u64,
    queue: WaitList<()>,
}
impl State {
    fn one(&mut self, wakes: &mut Vec<std::task::Waker>) {
        if self.queue.front().is_some() {
            self.queue.grant(wakes)
        } else {
            self.stored = true
        }
    }
}
impl Notified<'_> {
    fn check(&mut self, w: Option<&std::task::Waker>) -> bool {
        if self.done {
            return true;
        }
        let mut s = lock(&self.notify.inner);
        if let Some(k) = self.key {
            if s.queue.phase(k) != Some(Phase::Queued) {
                return true;
            }
            let old = w.and_then(|w| s.queue.register(k, w));
            drop(s);
            drop(old);
            return false;
        }
        if s.epoch != self.epoch {
            self.done = true;
            return true;
        }
        if s.stored {
            s.stored = false;
            self.key = Some(s.queue.push(None, ()));
            s.queue.grant(&mut Vec::new());
            return true;
        }
        self.key = Some(s.queue.push(w.cloned(), ()));
        false
    }
}
