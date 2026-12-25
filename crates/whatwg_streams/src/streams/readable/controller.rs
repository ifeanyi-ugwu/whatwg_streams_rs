use super::StreamError;
use crate::platform::{BoxedStrategyStatic, MaybeSend, SharedPtr};
use crate::streams::shared::{StreamResult, WakerSet, WakerSlot, remaining_capacity};
use futures::{
    channel::{mpsc::UnboundedSender, oneshot},
    future::poll_fn,
};
use parking_lot::{ReentrantMutex, RwLock};
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll},
};

// ----------- Controller Messages -----------
pub(super) enum ControllerMsg<T> {
    Enqueue { chunk: T, size: usize },
    Close,
    Error(StreamError),
    ErrorOnceDrained(StreamError),
    ReportEnd(oneshot::Sender<Option<StreamEnd>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamEnd {
    /// By its controller, or because nobody was left to read.
    Closed,
    /// By a `cancel()` that has yet to settle.
    Cancelling,
    Errored,
}

/// What the stream task, the controllers and the readers of one default stream all see.
///
/// Only the task moves the stream to closed or errored. Everything here can be read or awaited
/// without the task's help, which is what lets a waiter find out that the task has died.
pub(super) struct SharedState<T> {
    /// Reentrant because `size()` is user code that may hold a controller for this stream and
    /// enqueue on it.
    strategy: ReentrantMutex<BoxedStrategyStatic<T>>,
    high_water_mark: SharedPtr<AtomicUsize>,
    /// Includes chunks `enqueue()` has accepted that the task has not processed yet.
    queue_total_size: SharedPtr<AtomicUsize>,
    /// Chunks a `read()` would get at once. Unlike `queue_total_size`, this leaves out chunks the
    /// task has yet to process, since an earlier read may be waiting for those.
    readable_chunks: AtomicUsize,
    closed: SharedPtr<AtomicBool>,
    errored: SharedPtr<AtomicBool>,
    stored_error: SharedPtr<RwLock<Option<StreamError>>>,
    // Both flags are set synchronously by close()/error() so that enqueue(),
    // close(), and error() can gate on them immediately — before the async
    // task processes the corresponding ControllerMsg. This mirrors the spec's
    // [[closeRequested]] flag and the synchronous state transitions in JS.
    close_requested: AtomicBool,
    error_requested: AtomicBool,
    ready_wakers: WakerSet,
    closed_wakers: WakerSet,
}

impl<T> SharedState<T> {
    pub(super) fn new(
        strategy: BoxedStrategyStatic<T>,
        high_water_mark: SharedPtr<AtomicUsize>,
        queue_total_size: SharedPtr<AtomicUsize>,
        closed: SharedPtr<AtomicBool>,
        errored: SharedPtr<AtomicBool>,
        stored_error: SharedPtr<RwLock<Option<StreamError>>>,
    ) -> Self {
        Self {
            strategy: ReentrantMutex::new(strategy),
            high_water_mark,
            queue_total_size,
            readable_chunks: AtomicUsize::new(0),
            closed,
            errored,
            stored_error,
            close_requested: AtomicBool::new(false),
            error_requested: AtomicBool::new(false),
            ready_wakers: WakerSet::new(),
            closed_wakers: WakerSet::new(),
        }
    }

    /// Measures a chunk and counts it as queued. The caller keeps the size and hands it to
    /// [`uncount`](Self::uncount), because `size()` may answer differently the next time.
    pub(super) fn count(&self, chunk: &T) -> usize {
        let size = self.strategy.lock().size(chunk);
        self.queue_total_size.fetch_add(size, Ordering::AcqRel);
        size
    }

    pub(super) fn uncount(&self, size: usize) {
        self.queue_total_size.fetch_sub(size, Ordering::AcqRel);
    }

    pub(super) fn set_readable_chunks(&self, count: usize) {
        self.readable_chunks.store(count, Ordering::Release);
        if count > 0 {
            self.ready_wakers.wake_all();
        }
    }

    pub(super) fn set_closed(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake_all();
    }

    pub(super) fn set_errored(&self, error: StreamError) {
        // Stored before the flag, so that whoever sees the flag finds the error.
        *self.stored_error.write() = Some(error);
        self.errored.store(true, Ordering::Release);
        self.wake_all();
    }

    /// The stream had ended before an error got to it, and does not report one.
    pub(super) fn error_ignored(&self) {
        self.error_requested.store(false, Ordering::Release);
    }

    fn wake_all(&self) {
        self.closed_wakers.wake_all();
        self.ready_wakers.wake_all();
    }

    /// Called however the stream task ends. One that ends with the stream still open died early:
    /// it panicked, or its runtime dropped it.
    pub(super) fn task_ended(&self) {
        if self.outcome().is_none() {
            self.set_errored(StreamError::TaskDropped);
        }
    }

    pub(super) fn stored_error(&self) -> StreamError {
        self.stored_error
            .read()
            .clone()
            .unwrap_or_else(|| "Stream is errored".into())
    }

    /// `None` while the stream is still readable.
    fn outcome(&self) -> Option<StreamResult<()>> {
        if self.errored.load(Ordering::Acquire) {
            Some(Err(self.stored_error()))
        } else if self.closed.load(Ordering::Acquire) {
            Some(Ok(()))
        } else {
            None
        }
    }

    pub(super) async fn closed(&self) -> StreamResult<()> {
        let waiter = self.closed_wakers.slot();
        poll_fn(|cx| waiter.poll_until(cx, || self.outcome())).await
    }

    pub(super) fn ready_waiter(&self) -> WakerSlot {
        self.ready_wakers.slot()
    }

    pub(super) fn poll_ready(
        &self,
        waiter: &WakerSlot,
        cx: &mut Context<'_>,
    ) -> Poll<StreamResult<()>> {
        waiter.poll_until(cx, || {
            // A stream that errored once drained can still hold a chunk that an abandoned read gave
            // back.
            (self.readable_chunks.load(Ordering::Acquire) > 0)
                .then_some(Ok(()))
                .or_else(|| self.outcome())
        })
    }

    pub(super) fn desired_size(&self) -> Option<isize> {
        // Spec ReadableStreamDefaultControllerGetDesiredSize: errored → null, closed → 0, else
        // HWM − queue size. error()/close() set error_requested/close_requested synchronously, so a
        // read in the same frame (e.g. from start()) reflects the transition before the task commits
        // it. Closing an empty queue is "closed" at once (spec ReadableStreamClose); closing with a
        // queue still draining stays "readable", keeping HWM − queue size until it empties.
        if self.errored.load(Ordering::Acquire) || self.error_requested.load(Ordering::Acquire) {
            return None;
        }
        let queued = self.queue_total_size.load(Ordering::Acquire);
        if self.closed.load(Ordering::Acquire)
            || (self.close_requested.load(Ordering::Acquire) && queued == 0)
        {
            return Some(0);
        }
        let high_water_mark = self.high_water_mark.load(Ordering::Acquire);
        Some(remaining_capacity(high_water_mark, queued as u64))
    }
}

// ----------- Controllers -----------
pub struct ReadableStreamDefaultController<T: MaybeSend + 'static> {
    tx: UnboundedSender<ControllerMsg<T>>,
    pub(super) shared: SharedPtr<SharedState<T>>,
}

impl<T: MaybeSend + 'static> Clone for ReadableStreamDefaultController<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            shared: self.shared.clone(),
        }
    }
}

impl<T: MaybeSend + 'static> ReadableStreamDefaultController<T> {
    pub(super) fn new(
        tx: UnboundedSender<ControllerMsg<T>>,
        shared: SharedPtr<SharedState<T>>,
    ) -> Self {
        Self { tx, shared }
    }

    /// Returns true when the stream is in any terminal or terminal-bound state.
    /// Useful for breaking out of waits (e.g. backpressure loops) early.
    ///
    /// This includes a stream whose reader and stream handles have all been dropped.
    pub fn is_closed_or_errored(&self) -> bool {
        self.is_stream_unusable()
    }

    /// How much more the queue can take before it reaches the high-water mark. Negative when it
    /// is over, `Some(0)` once closed, and `None` once errored.
    ///
    /// A chunk counts from the moment [`enqueue`](Self::enqueue) returns, so a source can fill the
    /// queue with `while controller.desired_size() > Some(0)`. A chunk meant for a `read()` that is
    /// already waiting counts too, until the stream's task delivers it.
    pub fn desired_size(&self) -> Option<isize> {
        self.shared.desired_size()
    }

    fn is_stream_unusable(&self) -> bool {
        self.shared.close_requested.load(Ordering::Acquire)
            || self.shared.closed.load(Ordering::Acquire)
            || self.shared.error_requested.load(Ordering::Acquire)
            || self.shared.errored.load(Ordering::Acquire)
    }

    pub fn close(&self) -> StreamResult<()> {
        if self.is_stream_unusable() {
            return Err(StreamError::from(
                "Cannot close a ReadableStream that is already closed or errored",
            ));
        }
        self.shared.close_requested.store(true, Ordering::Release);
        self.tx
            .unbounded_send(ControllerMsg::Close)
            .map_err(|_| StreamError::from("Failed to close stream"))?;
        Ok(())
    }

    /// Adds a chunk to the stream, for a waiting read or for the queue.
    ///
    /// Fails once the stream is closing, closed or errored. Dropping the reader and every stream
    /// handle closes it too, which is how a source that pushes from outside `pull()` finds out
    /// that nobody is left to read.
    pub fn enqueue(&self, chunk: T) -> StreamResult<()> {
        // Per spec §3.6.4: ReadableStreamDefaultControllerCanCloseOrEnqueue
        // returns false when closeRequested or state is not "readable".
        if self.shared.close_requested.load(Ordering::Acquire)
            || self.shared.closed.load(Ordering::Acquire)
        {
            return Err(StreamError::from(
                "Cannot enqueue a chunk into a closed ReadableStream",
            ));
        }
        if self.shared.error_requested.load(Ordering::Acquire)
            || self.shared.errored.load(Ordering::Acquire)
        {
            return Err(StreamError::from(
                "Cannot enqueue a chunk into an errored ReadableStream",
            ));
        }

        let size = self.shared.count(&chunk);
        self.tx
            .unbounded_send(ControllerMsg::Enqueue { chunk, size })
            .map_err(|_| {
                self.shared.uncount(size);
                StreamError::from("Failed to enqueue chunk")
            })
    }

    pub fn error(&self, error: StreamError) -> StreamResult<()> {
        // Spec §3.6.5: error() takes effect while the state is "readable". A close() whose queue
        // is still draining stays "readable" (closing), so error() must still apply then — hence
        // this does NOT gate on `close_requested` (unlike enqueue/close). Only a closed, errored,
        // or already-erroring stream is a no-op. A close of an *empty* queue is "closed" at once;
        // the message still sends, but the task's Error handler skips it once state is Closed.
        if self.shared.closed.load(Ordering::Acquire)
            || self.shared.errored.load(Ordering::Acquire)
            || self.shared.error_requested.load(Ordering::Acquire)
        {
            return Ok(());
        }
        self.shared.error_requested.store(true, Ordering::Release);
        self.tx
            .unbounded_send(ControllerMsg::Error(error))
            .map_err(|_| StreamError::from("Failed to error stream"))?;
        Ok(())
    }

    /// The error the stream has failed with, if its task has applied one or died.
    pub(crate) fn failure(&self) -> Option<StreamError> {
        self.shared.outcome()?.err()
    }

    /// How the stream ended, once everything asked of it through a controller so far has been
    /// applied. `None` if it is still readable, or if its task is gone.
    ///
    /// Only the task knows which of a `close()`, an `error()` and a `cancel()` came first, because
    /// that depends on the reads it has served and on calls from other threads.
    async fn end(&self) -> Option<StreamEnd> {
        let (tx, rx) = oneshot::channel();
        self.tx.unbounded_send(ControllerMsg::ReportEnd(tx)).ok()?;
        rx.await.ok().flatten()
    }

    /// Whether the stream closed, other than by a `cancel()` in progress, before any error
    /// reached it.
    pub(crate) async fn ended_closed(&self) -> bool {
        self.end().await == Some(StreamEnd::Closed)
    }

    /// Whether a `cancel()` ended the stream and has yet to settle.
    pub(crate) async fn ended_by_cancel(&self) -> bool {
        self.end().await == Some(StreamEnd::Cancelling)
    }

    /// Ends the stream as [`close`](Self::close) does, but with an error in place of the clean
    /// end. [`error`](Self::error) would discard the chunks still queued.
    ///
    /// Does nothing if the stream is already closing, closed or errored.
    pub(crate) fn error_once_drained(&self, error: StreamError) {
        if self.is_stream_unusable() {
            return;
        }
        self.shared.close_requested.store(true, Ordering::Release);
        // A task that is gone has ended the stream already.
        let _ = self
            .tx
            .unbounded_send(ControllerMsg::ErrorOnceDrained(error));
    }
}
