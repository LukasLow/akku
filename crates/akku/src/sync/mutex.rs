//! Async FIFO mutual-exclusion lock without poisoning.

use super::{wait::*, Semaphore};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex as StdMutex};

/// An async mutual-exclusion lock with strict FIFO hand-off and no poisoning.
///
/// Waiters are served in arrival order: releasing a guard hands ownership
/// directly to the oldest queued waiter, and [`try_lock`](Self::try_lock)
/// cannot barge past queued waiters.
///
/// # Lock convoys
///
/// Because ownership is handed directly to the next queued waiter, a released
/// lock stays reserved for that waiter until its task is scheduled and polled.
/// Under heavy contention throughput is bounded by scheduler latency, and a
/// task that re-locks in a tight loop always moves to the back of the queue.
/// Keep critical sections short and avoid holding a guard across slow `.await`
/// points.
///
/// # Poisoning and cancellation
///
/// This lock does not poison: if a task panics while holding a guard, dropping
/// the guard releases the lock normally. Dropping a [`lock`](Self::lock) or
/// [`lock_owned`](Self::lock_owned) future at any point is cancellation-safe;
/// if ownership had already been handed to the dropped future, it passes
/// immediately to the next waiter (or frees the lock).
///
/// # Address stability and `mem::forget`
///
/// The protected value lives inline until the first lock acquisition, which
/// moves it into a single `Box<T>` whose address remains stable for every
/// subsequent lock. Leaking a guard with [`std::mem::forget`] keeps the lock
/// permanently locked and causes [`get_mut`](Self::get_mut) and
/// [`into_inner`](Self::into_inner) to panic.
pub struct AsyncMutex<T> {
    gate: Semaphore,
    inner: StdMutex<Option<Storage<T>>>,
}

impl<T> AsyncMutex<T> {
    /// Creates a new unlocked `AsyncMutex` holding `value`.
    ///
    /// This constructor is `const` and performs no heap allocation.
    pub const fn new(value: T) -> Self {
        Self {
            gate: Semaphore::new(1),
            inner: StdMutex::new(Some(Storage::Inline(value))),
        }
    }

    /// Waits in FIFO order until the lock is acquired, then returns a guard.
    ///
    /// Participates in the `akku::task` cooperative budget when polled inside
    /// an `akku::task` runtime. Cancellation-safe.
    pub async fn lock(&self) -> AsyncMutexGuard<'_, T> {
        self.gate.take(1).await.expect("private gate");
        let value = self.extract();
        AsyncMutexGuard {
            mutex: self,
            value: Some(value),
        }
    }

    /// Waits in FIFO order until the lock is acquired, returning an owned
    /// `'static` guard that holds an [`Arc`] clone of the mutex.
    ///
    /// Cancellation-safe.
    pub async fn lock_owned(self: Arc<Self>) -> AsyncMutexOwnedGuard<T> {
        self.gate.take(1).await.expect("private gate");
        let value = self.extract();
        AsyncMutexOwnedGuard {
            mutex: self,
            value: Some(value),
        }
    }

    /// Attempts to acquire the lock immediately without waiting.
    ///
    /// Returns `None` if the lock is currently held or if any waiter is queued.
    /// Never touches the cooperative budget.
    pub fn try_lock(&self) -> Option<AsyncMutexGuard<'_, T>> {
        self.gate.try_take(1).ok()?;
        let value = self.extract();
        Some(AsyncMutexGuard {
            mutex: self,
            value: Some(value),
        })
    }

    /// Attempts to acquire the lock immediately without waiting, returning an
    /// owned guard on success.
    ///
    /// Returns `None` if the lock is currently held or if any waiter is queued.
    /// Never touches the cooperative budget.
    pub fn try_lock_owned(self: Arc<Self>) -> Option<AsyncMutexOwnedGuard<T>> {
        self.gate.try_take(1).ok()?;
        let value = self.extract();
        Some(AsyncMutexOwnedGuard {
            mutex: self,
            value: Some(value),
        })
    }

    /// Blocks the current OS thread until the lock is acquired.
    ///
    /// # Panics
    ///
    /// Panics if called from a thread currently driving an `akku::task`
    /// runtime (`block_on` or a spawned task poll).
    ///
    /// Note that `akku::task` has no background worker threads (so blocking on
    /// a plain thread while waiting for an undriven runtime will hang), foreign
    /// executors are not detected by this check, and calling this method inside
    /// a `Drop` impl while already unwinding on a runtime thread will abort the
    /// process.
    #[cfg(not(target_arch = "wasm32"))]
    #[track_caller]
    pub fn blocking_lock(&self) -> AsyncMutexGuard<'_, T> {
        blocking(self.lock())
    }

    /// Blocks the current OS thread until the lock is acquired, returning an
    /// owned guard.
    ///
    /// # Panics
    ///
    /// Panics if called from a thread currently driving an `akku::task`
    /// runtime. See [`blocking_lock`](Self::blocking_lock) for the non-detected
    /// deadlock and unwinding-abort cases.
    #[cfg(not(target_arch = "wasm32"))]
    #[track_caller]
    pub fn blocking_lock_owned(self: Arc<Self>) -> AsyncMutexOwnedGuard<T> {
        blocking(self.lock_owned())
    }

    /// Returns a mutable reference to the underlying data.
    ///
    /// Since this call borrows the mutex mutably, no locking is required.
    ///
    /// # Panics
    ///
    /// Panics if a guard was previously leaked with [`std::mem::forget`].
    #[track_caller]
    pub fn get_mut(&mut self) -> &mut T {
        match self
            .inner
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .expect("guard forgotten")
        {
            Storage::Inline(v) => v,
            Storage::Heap(v) => v,
        }
    }

    /// Consumes the mutex and returns the underlying value.
    ///
    /// # Panics
    ///
    /// Panics if a guard was previously leaked with [`std::mem::forget`].
    #[track_caller]
    pub fn into_inner(self) -> T {
        match self
            .inner
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .expect("guard forgotten")
        {
            Storage::Inline(v) => v,
            Storage::Heap(v) => *v,
        }
    }
}

impl<T: Default> Default for AsyncMutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for AsyncMutex<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: fmt::Debug> fmt::Debug for AsyncMutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_lock() {
            Some(g) => f.debug_struct("AsyncMutex").field("data", &*g).finish(),
            None => f.write_str("AsyncMutex { data: <locked> }"),
        }
    }
}

/// RAII guard for a borrowed [`AsyncMutex`].
///
/// Dropping the guard unlocks the mutex and hands ownership directly to the
/// next queued waiter, if any.
pub struct AsyncMutexGuard<'a, T> {
    mutex: &'a AsyncMutex<T>,
    value: Option<Box<T>>,
}

impl<T> Deref for AsyncMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value.as_deref().unwrap()
    }
}

impl<T> DerefMut for AsyncMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value.as_deref_mut().unwrap()
    }
}

impl<T: fmt::Debug> fmt::Debug for AsyncMutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: fmt::Display> fmt::Display for AsyncMutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl<T> Drop for AsyncMutexGuard<'_, T> {
    fn drop(&mut self) {
        *lock(&self.mutex.inner) = self.value.take().map(Storage::Heap);
        self.mutex.gate.release(1)
    }
}

/// RAII guard for an [`Arc`]-owned [`AsyncMutex`].
///
/// Dropping the guard unlocks the mutex and hands ownership directly to the
/// next queued waiter, if any.
pub struct AsyncMutexOwnedGuard<T> {
    mutex: Arc<AsyncMutex<T>>,
    value: Option<Box<T>>,
}

impl<T> Deref for AsyncMutexOwnedGuard<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value.as_deref().unwrap()
    }
}

impl<T> DerefMut for AsyncMutexOwnedGuard<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value.as_deref_mut().unwrap()
    }
}

impl<T: fmt::Debug> fmt::Debug for AsyncMutexOwnedGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: fmt::Display> fmt::Display for AsyncMutexOwnedGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl<T> Drop for AsyncMutexOwnedGuard<T> {
    fn drop(&mut self) {
        *lock(&self.mutex.inner) = self.value.take().map(Storage::Heap);
        self.mutex.gate.release(1)
    }
}

enum Storage<T> {
    Inline(T),
    Heap(Box<T>),
}
impl<T> AsyncMutex<T> {
    // The private one-permit gate grants exclusive ownership before storage is touched.
    fn extract(&self) -> Box<T> {
        let value = lock(&self.inner).take().expect("gate held");
        match value {
            Storage::Inline(v) => Box::new(v),
            Storage::Heap(v) => v,
        }
    }
}
