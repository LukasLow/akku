//! Generational slab with separate FIFO chains for queued and granted waiters.
pub(super) use crate::task::{consume_budget, poll_budget, wake_all};
use std::sync::{Mutex, MutexGuard};
use std::task::{Poll, Waker};

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
pub(super) fn ready<T>(v: T) -> Poll<T> {
    consume_budget();
    Poll::Ready(v)
}

#[cfg(not(target_arch = "wasm32"))]
#[track_caller]
pub(super) fn blocking<F: std::future::Future>(future: F) -> F::Output {
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::{Context, Wake},
        thread,
    };
    assert!(
        !crate::task::in_runtime(),
        "blocking operation on a runtime thread"
    );
    struct Parker {
        thread: thread::Thread,
        notified: AtomicBool,
    }
    impl Wake for Parker {
        fn wake(self: Arc<Self>) {
            self.notified.store(true, Ordering::Release);
            self.thread.unpark()
        }
    }
    let parker = Arc::new(Parker {
        thread: thread::current(),
        notified: AtomicBool::new(false),
    });
    let waker = Waker::from(parker.clone());
    let mut cx = Context::from_waker(&waker);
    let mut f = std::pin::pin!(future);
    loop {
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            // Another park during poll may consume the thread's unpark token.
            Poll::Pending => {
                while !parker.notified.swap(false, Ordering::Acquire) {
                    thread::park();
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Queued,
    Granted,
    Closed,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct WaitKey {
    index: usize,
    id: u64,
}
struct Entry<W> {
    id: u64,
    prev: Option<WaitKey>,
    next: Option<WaitKey>,
    phase: Phase,
    waker: Option<Waker>,
    payload: W,
}
struct Chain {
    first: Option<WaitKey>,
    last: Option<WaitKey>,
    len: usize,
}
impl Chain {
    const fn new() -> Self {
        Self {
            first: None,
            last: None,
            len: 0,
        }
    }
}
pub(super) struct WaitList<W> {
    slots: Vec<Option<Entry<W>>>,
    free: Vec<usize>,
    next_id: u64,
    queued: Chain,
    granted: Chain,
}
impl<W> WaitList<W> {
    pub(super) fn len(&self) -> usize {
        self.queued.len
    }
    pub(super) const fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            next_id: 0,
            queued: Chain::new(),
            granted: Chain::new(),
        }
    }
    pub(super) fn front(&self) -> Option<WaitKey> {
        self.queued.first
    }
    pub(super) fn claims(&self) -> usize {
        self.granted.len
    }
    fn entry(&mut self, k: WaitKey) -> &mut Entry<W> {
        self.slots[k.index]
            .as_mut()
            .filter(|e| e.id == k.id)
            .expect("live waiter")
    }
    pub(super) fn phase(&self, k: WaitKey) -> Option<Phase> {
        self.slots
            .get(k.index)?
            .as_ref()
            .filter(|e| e.id == k.id)
            .map(|e| e.phase)
    }
    pub(super) fn payload(&mut self, k: WaitKey) -> &mut W {
        &mut self.entry(k).payload
    }
    fn chain(&mut self, p: Phase) -> &mut Chain {
        if p == Phase::Queued {
            &mut self.queued
        } else {
            &mut self.granted
        }
    }
    fn unlink(&mut self, k: WaitKey) {
        let e = self.entry(k);
        let (p, a, b) = (e.phase, e.prev, e.next);
        if p == Phase::Closed {
            return;
        }
        if let Some(i) = a {
            self.entry(i).next = b
        } else {
            self.chain(p).first = b
        }
        if let Some(i) = b {
            self.entry(i).prev = a
        } else {
            self.chain(p).last = a
        }
        self.chain(p).len -= 1;
    }
    fn link(&mut self, k: WaitKey, p: Phase, front: bool) {
        let c = self.chain(p);
        let (a, b) = if front {
            (None, c.first)
        } else {
            (c.last, None)
        };
        c.len += 1;
        if let Some(i) = a {
            self.entry(i).next = Some(k)
        } else {
            self.chain(p).first = Some(k)
        }
        if let Some(i) = b {
            self.entry(i).prev = Some(k)
        } else {
            self.chain(p).last = Some(k)
        }
        let e = self.entry(k);
        e.prev = a;
        e.next = b;
        e.phase = p;
    }
    pub(super) fn push(&mut self, waker: Option<Waker>, payload: W) -> WaitKey {
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        let index = self.free.pop().unwrap_or_else(|| {
            self.slots.push(None);
            self.slots.len() - 1
        });
        let k = WaitKey { index, id };
        self.slots[index] = Some(Entry {
            id,
            prev: None,
            next: None,
            phase: Phase::Queued,
            waker,
            payload,
        });
        self.link(k, Phase::Queued, false);
        k
    }
    pub(super) fn register(&mut self, k: WaitKey, w: &Waker) -> Option<Waker> {
        let slot = &mut self.entry(k).waker;
        if slot.as_ref().is_some_and(|old| old.will_wake(w)) {
            None
        } else {
            slot.replace(w.clone())
        }
    }
    pub(super) fn grant(&mut self, wakes: &mut Vec<Waker>) {
        let k = self.front().expect("queued waiter");
        self.unlink(k);
        self.link(k, Phase::Granted, false);
        wakes.extend(self.entry(k).waker.take());
    }
    // A rendezvous sender withdrew its offer. Restore the newest claimant's place.
    pub(super) fn revoke(&mut self) {
        let k = self.granted.last.expect("live claim");
        self.unlink(k);
        self.link(k, Phase::Queued, true);
    }
    pub(super) fn close(&mut self, wakes: &mut Vec<Waker>) {
        while let Some(k) = self.front() {
            self.unlink(k);
            let e = self.entry(k);
            e.phase = Phase::Closed;
            wakes.extend(e.waker.take())
        }
    }
    pub(super) fn remove(&mut self, k: WaitKey) -> Option<(Phase, W, Option<Waker>)> {
        self.phase(k)?;
        self.unlink(k);
        let e = self.slots[k.index].take()?;
        self.free.push(k.index);
        if self.free.len() == self.slots.len() && self.slots.capacity() > 64 {
            self.slots = Vec::new();
            self.free = Vec::new()
        }
        Some((e.phase, e.payload, e.waker))
    }
}

/// Own a registration until its poll completes or its future is cancelled.
pub(super) struct Ticket<F: Fn(WaitKey)> {
    pub(super) key: Option<WaitKey>,
    cancel: F,
}
impl<F: Fn(WaitKey)> Ticket<F> {
    pub(super) fn new(cancel: F) -> Self {
        Self { key: None, cancel }
    }
}
impl<F: Fn(WaitKey)> Drop for Ticket<F> {
    fn drop(&mut self) {
        if let Some(k) = self.key.take() {
            (self.cancel)(k)
        }
    }
}

// A callback cannot roll back a completed hand-off. In particular, unwinding
// out of receive would discard a value whose sender already sees success.
pub(super) fn wake_committed(wakers: impl IntoIterator<Item = Waker>) {
    for waker in wakers {
        isolate_waker(|| waker.wake());
    }
}

pub(super) fn isolate_waker(callback: impl FnOnce()) {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    if let Err(payload) = catch_unwind(AssertUnwindSafe(callback)) {
        // Even a panic payload can have a panicking destructor. Only leak
        // the secondary payload if destroying the original one also fails.
        if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
            std::mem::forget(secondary);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_keys_cannot_remove_reused_slots() {
        let mut queue = WaitList::new();
        let stale = queue.push(None, 1);
        assert_eq!(queue.remove(stale).unwrap().1, 1);
        let live = queue.push(None, 2);
        assert_eq!(live.index, stale.index);
        assert!(queue.remove(stale).is_none());
        assert_eq!(queue.remove(live).unwrap().1, 2);
    }

    #[test]
    fn slab_shrinks_only_after_all_grants_and_closed_slots_retire() {
        let mut queue = WaitList::new();
        let keys: Vec<_> = (0..128).map(|i| queue.push(None, i)).collect();
        let mut wakes = Vec::new();
        queue.grant(&mut wakes);
        queue.close(&mut wakes);
        for &key in &keys[2..] {
            queue.remove(key).unwrap();
        }
        assert!(matches!(
            queue.remove(keys[0]),
            Some((Phase::Granted, 0, _))
        ));
        assert!(matches!(queue.remove(keys[1]), Some((Phase::Closed, 1, _))));
        assert!(queue.slots.capacity() <= 64);
        let new = queue.push(None, 128);
        assert!(queue.remove(keys[0]).is_none());
        assert_eq!(queue.remove(new).unwrap().1, 128);
    }
}
