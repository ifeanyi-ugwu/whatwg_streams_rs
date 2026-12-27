use super::error::StreamError;
use super::platform::SharedPtr;
use futures::future::{Either, FutureExt, poll_fn, select};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll, Waker, ready};

/// What a call on a stream, or a hook of a source, sink or transformer, returns.
pub type StreamResult<T> = Result<T, StreamError>;

/// How much more a queue can take before it reaches its high-water mark, or the nearest value to
/// that which an `isize` can hold.
pub fn remaining_capacity(high_water_mark: usize, queued: u128) -> isize {
    let queued = i128::try_from(queued).unwrap_or(i128::MAX);
    let remaining = high_water_mark as i128 - queued;
    remaining.clamp(isize::MIN as i128, isize::MAX as i128) as isize
}

/// How many requests a task handles, and how many reads in a row a byte stream serves at once, before
/// the other tasks of the thread get their turn. Another thread can make requests as fast as they are
/// handled, so there may be no end to wait for.
pub const REQUESTS_PER_POLL: usize = 128;

/// The wakers of everyone waiting for the same change.
///
/// No waker is woken or dropped while the set is locked: either can run the waiting task, or its
/// destructor, on the spot, and that may come back to this set.
#[derive(Clone, Default)]
pub struct WakerSet(SharedPtr<parking_lot::Mutex<Wakers>>);

#[derive(Default)]
struct Wakers {
    next_key: u64,
    by_key: BTreeMap<u64, Waker>,
}

impl Wakers {
    fn new_key(&mut self) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        key
    }
}

impl WakerSet {
    /// Creates a new, empty `WakerSet`.
    pub fn new() -> Self {
        Self::default()
    }

    /// A place in the set for one waiter.
    pub fn slot(&self) -> WakerSlot {
        WakerSlot {
            key: self.0.lock().new_key(),
            set: self.clone(),
        }
    }

    /// Wake all registered wakers and clear the set.
    pub fn wake_all(&self) {
        let wakers = std::mem::take(&mut self.0.lock().by_key);
        for waker in wakers.into_values() {
            waker.wake();
        }
    }
}

/// One waiter's place in a [`WakerSet`]. Dropping it takes the waiter's waker out of the set.
pub struct WakerSlot {
    set: WakerSet,
    key: u64,
}

impl WakerSlot {
    /// Puts a waker in the slot, in place of the one registered there before.
    pub fn register(&self, waker: &Waker) {
        let waker = waker.clone();
        // Bound to a name so that the old waker drops after the lock is released.
        let _replaced = self.set.0.lock().by_key.insert(self.key, waker);
    }

    /// Resolves with what `check` returns. Until that is something, the waker stays in the slot,
    /// and whoever changes the outcome has to wake the set.
    pub fn poll_until<T>(&self, cx: &mut Context<'_>, check: impl Fn() -> Option<T>) -> Poll<T> {
        if let Some(result) = check() {
            return Poll::Ready(result);
        }
        self.register(cx.waker());
        // Checked again because the state may have changed before the waker was in place.
        check().map_or(Poll::Pending, Poll::Ready)
    }
}

impl Drop for WakerSlot {
    fn drop(&mut self) {
        let _removed = self.set.0.lock().by_key.remove(&self.key);
    }
}

/// Settles the futures that wait on behalf of a reader or a writer when it goes.
#[derive(Clone, Default)]
pub(crate) struct Release(SharedPtr<(OnceLock<StreamResult<()>>, WakerSet)>);

impl Release {
    /// The waits report this, whatever becomes of the stream. The caller holds the state that it depends
    /// on still until this returns, and calls [`wake`](Self::wake) afterwards.
    pub(crate) fn settle(&self, outcome: StreamResult<()>) {
        let _settled_before = self.0.0.set(outcome);
    }

    pub(crate) fn wake(&self) {
        self.0.1.wake_all();
    }

    /// Resolves with what the release [settled](Self::settle), or else with `wait`.
    pub(crate) fn or_else<F>(&self, mut wait: F) -> impl Future<Output = StreamResult<()>> + use<F>
    where
        F: Future<Output = StreamResult<()>> + Unpin,
    {
        let state = self.0.clone();
        let waiter = state.1.slot();
        poll_fn(move |cx| {
            let settled = || state.0.get().cloned();
            if let Poll::Ready(released) = waiter.poll_until(cx, settled) {
                return Poll::Ready(released);
            }
            let result = ready!(wait.poll_unpin(cx));
            // What the wait has found can have come after the release, or because of it.
            Poll::Ready(settled().unwrap_or(result))
        })
    }
}

/// What a stream fails with when its strategy's `size()` panics.
#[derive(Debug)]
pub(crate) struct SizePanicked;

impl fmt::Display for SizePanicked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the queuing strategy's size() panicked")
    }
}

impl std::error::Error for SizePanicked {}

/// Implements `Debug` with the name of the type alone. A derive would ask for `Debug` of the chunk, the
/// source or the sink, and few of those have it.
macro_rules! debug_by_name {
    ($([$($generics:tt)*])? $name:ident $($rest:tt)*) => {
        impl $(<$($generics)*>)? std::fmt::Debug for $name $($rest)* {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }
    };
}
pub(crate) use debug_by_name;

#[derive(Default)]
struct AbortInner {
    aborted: AtomicBool,
    reason: parking_lot::Mutex<Option<StreamError>>,
    wakers: WakerSet,
}

/// Read-only side of an abort, handed to whoever needs to react to it.
///
/// A sink gets one from [`WritableStreamDefaultController::signal`]. Pass one to [`pipe_to`] via
/// [`StreamPipeOptions::signal`] to make the pipe abortable.
///
/// Unlike `futures::future::AbortRegistration`, the reason supplied to
/// [`AbortController::abort`] survives here: [`pipe_to`] reads it back with
/// [`reason()`], passes it to the source's `cancel()` and the destination's
/// `abort()`, and returns it as its own error.
///
/// Clones share one abort state, so a signal can be observed from several
/// places at once.
///
/// [`pipe_to`]: super::ReadableStream::pipe_to
/// [`StreamPipeOptions::signal`]: super::StreamPipeOptions::signal
/// [`reason()`]: AbortSignal::reason
/// [`WritableStreamDefaultController::signal`]: super::WritableStreamDefaultController::signal
#[derive(Clone, Default)]
pub struct AbortSignal {
    inner: SharedPtr<AbortInner>,
}

impl AbortSignal {
    /// Whether the signal has been aborted.
    pub fn aborted(&self) -> bool {
        self.inner.aborted.load(Ordering::Acquire)
    }

    /// The reason passed to [`AbortController::abort`], if the signal has fired
    /// and a reason was given. `None` while not yet aborted, or when aborted
    /// without a reason.
    pub fn reason(&self) -> Option<StreamError> {
        self.inner.reason.lock().clone()
    }

    /// A future that resolves once the signal is aborted (immediately if it
    /// already has been).
    pub fn aborted_future(&self) -> impl Future<Output = ()> + use<> {
        let inner = self.inner.clone();
        let waiter = inner.wakers.slot();
        poll_fn(move |cx| {
            if inner.aborted.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            waiter.register(cx.waker());
            // Re-check after registering: an abort between the first load and
            // registration would otherwise leave this waker un-woken.
            if inner.aborted.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
    }

    /// Races a future against the signal.
    ///
    /// If the signal fires first, drops the future and returns the reason, or
    /// [`StreamError::Aborted`] if there is none. Otherwise returns what the future does, in an `Ok`. A
    /// future that is ready at once wins, even if the signal has fired already.
    ///
    /// The result does not borrow the signal, and can move into a task of its own.
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// use whatwg_streams::{AbortController, StreamError};
    ///
    /// # futures::executor::block_on(async {
    /// let controller = AbortController::new();
    /// let answer = controller.signal().with_abort(std::future::pending::<u32>());
    /// controller.abort(None);
    ///
    /// assert_eq!(answer.await, Err(StreamError::Aborted));
    /// # });
    /// ```
    pub fn with_abort<F: Future>(
        &self,
        fut: F,
    ) -> impl Future<Output = StreamResult<F::Output>> + use<F> {
        let signal = self.clone();
        async move {
            match select(pin!(fut), pin!(signal.aborted_future())).await {
                Either::Left((output, _)) => Ok(output),
                Either::Right(((), _)) => Err(signal.reason().unwrap_or(StreamError::Aborted)),
            }
        }
    }

    /// First abort wins; later calls are no-ops so the reason can't be
    /// overwritten once observers have acted on it.
    fn trigger(&self, reason: Option<StreamError>) {
        // Hold the reason lock across the flag store so a later trigger can't
        // race in between, and so any reader taking the lock sees the final
        // reason paired with `aborted == true`.
        let mut guard = self.inner.reason.lock();
        if self.inner.aborted.load(Ordering::Acquire) {
            return;
        }
        *guard = reason;
        self.inner.aborted.store(true, Ordering::Release);
        drop(guard);
        self.inner.wakers.wake_all();
    }
}

impl fmt::Debug for AbortSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AbortSignal")
            .field("aborted", &self.aborted())
            .field("reason", &self.reason())
            .finish()
    }
}

/// Trigger side of an abort.
///
/// Hand the paired [`AbortSignal`] (from [`signal()`]) to an abortable
/// operation, then call [`abort()`] to stop it, optionally with a reason that
/// the operation can recover.
///
/// [`signal()`]: AbortController::signal
/// [`abort()`]: AbortController::abort
#[derive(Debug, Clone, Default)]
pub struct AbortController {
    signal: AbortSignal,
}

impl AbortController {
    pub fn new() -> Self {
        Self::default()
    }

    /// The signal to pass to the operation being controlled. Clones observe the
    /// same abort state.
    pub fn signal(&self) -> AbortSignal {
        self.signal.clone()
    }

    /// Abort the paired signal, optionally recording a reason. Idempotent: the
    /// first call's reason is the one observers see.
    pub fn abort(&self, reason: Option<StreamError>) {
        self.signal.trigger(reason);
    }
}
