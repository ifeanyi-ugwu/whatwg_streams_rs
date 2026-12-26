use super::super::platform::{BoxedStrategy, MaybeSend, SharedPtr};
use super::super::shared::{StreamResult, WakerSet, WakerSlot, debug_by_name, remaining_capacity};
use super::{CancelRequest, StreamError};
use futures::{channel::oneshot, future::poll_fn, task::AtomicWaker};
use parking_lot::{Mutex, RwLock};
use std::{
    collections::VecDeque,
    mem,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

pub(super) enum ControllerMsg<T> {
    Enqueue {
        chunk: T,
        size: usize,
    },
    Close,
    Error(StreamError),
    ErrorOnceDrained(StreamError),
    /// From a reader. It travels with the controller calls, since a controller that finds the stream
    /// cancelled can ask at once how it ended.
    Cancel(CancelRequest),
    /// From a read that was dropped with its chunk, or from a pipe that could not write the chunk it read
    /// last, which does not know its place.
    Unread {
        chunk: T,
        place: Option<u64>,
    },
    ReportEnd(oneshot::Sender<Option<StreamEnd>>),
    /// From a reader: a `ready()` has started to wait.
    ReadyWaiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamEnd {
    /// By its controller, or because nobody was left to read.
    Closed,
    /// By a `cancel()` that has yet to settle.
    Cancelling,
    Errored,
}

/// Controller calls on their way to the stream task, in the order they took effect.
struct Inbox<T> {
    messages: VecDeque<ControllerMsg<T>>,
    /// Total size of the chunks in the queue and of those in `messages`. Wider than one size, so
    /// the sum stays exact.
    queued_size: u128,
    /// How many chunks `queued_size` covers. A strategy may give a chunk the size 0, so only this
    /// tells whether anything is queued.
    queued_chunks: usize,
    /// How many of `messages` bring a chunk back.
    returning: usize,
    /// How many messages have ever gone into `messages`.
    posted: u64,
    /// The task takes no more messages.
    task_gone: bool,
}

impl<T> Inbox<T> {
    fn count(&mut self, size: usize) {
        self.queued_size += size as u128;
        self.queued_chunks += 1;
    }

    fn uncount(&mut self, size: usize) {
        self.queued_size -= size as u128;
        self.queued_chunks -= 1;
    }
}

/// What the stream task, the controllers and the readers of one default stream all see.
///
/// Only the task moves the stream to closed or errored. Everything here can be read or awaited
/// without the task's help, which is what lets a waiter find out that the task has died.
pub(super) struct SharedState<T> {
    /// No lock is held during `size()`, which is user code and may enqueue on this stream or on
    /// another one.
    strategy: BoxedStrategy<T>,
    high_water_mark: usize,
    /// Chunks a `read()` would get at once. Unlike the inbox's `queued_size`, this leaves out
    /// chunks the task has yet to process, since an earlier read may be waiting for those.
    readable_chunks: AtomicUsize,
    pub(super) closed: AtomicBool,
    pub(super) errored: AtomicBool,
    stored_error: RwLock<Option<StreamError>>,
    /// Held while a call checks that the stream is open and queues its message. If a `close()`
    /// could come in between, the task would discard a chunk that `enqueue()` had accepted.
    ///
    /// Nothing is woken or dropped under this lock, and `size()` is not called. Each can run user
    /// code that comes back here.
    inbox: Mutex<Inbox<T>>,
    task_waker: AtomicWaker,
    // The flags are set under the inbox lock by close()/error()/cancel(), so that enqueue(),
    // close(), and error() can gate on them immediately — before the async
    // task processes the corresponding ControllerMsg. This mirrors the spec's
    // [[closeRequested]] flag and the synchronous state transitions in JS.
    close_requested: AtomicBool,
    error_requested: AtomicBool,
    /// `cancel()` has been called. It says nothing about a stream that had closed or errored before.
    cancel_requested: AtomicBool,
    ready_wakers: WakerSet,
    /// How many `ready()` futures are waiting.
    ready_waiting: AtomicUsize,
    closed_wakers: WakerSet,
    /// Wakes a tee when its branch's queue gets smaller.
    shrink_waker: AtomicWaker,
}

impl<T> SharedState<T> {
    pub(super) fn new(strategy: BoxedStrategy<T>) -> Self {
        Self {
            high_water_mark: strategy.high_water_mark(),
            strategy,
            readable_chunks: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            errored: AtomicBool::new(false),
            stored_error: RwLock::new(None),
            inbox: Mutex::new(Inbox {
                messages: VecDeque::new(),
                queued_size: 0,
                queued_chunks: 0,
                returning: 0,
                posted: 0,
                task_gone: false,
            }),
            task_waker: AtomicWaker::new(),
            close_requested: AtomicBool::new(false),
            error_requested: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            ready_wakers: WakerSet::new(),
            ready_waiting: AtomicUsize::new(0),
            closed_wakers: WakerSet::new(),
            shrink_waker: AtomicWaker::new(),
        }
    }

    /// Queues a message for the task if `admit`, which runs under the inbox lock, returns true.
    /// The message comes back if it does not, or if the task is gone.
    fn post(
        &self,
        msg: ControllerMsg<T>,
        admit: impl FnOnce(&mut Inbox<T>) -> bool,
    ) -> Result<(), ControllerMsg<T>> {
        let mut inbox = self.inbox.lock();
        if inbox.task_gone || !admit(&mut inbox) {
            return Err(msg);
        }
        inbox.messages.push_back(msg);
        inbox.posted += 1;
        drop(inbox);
        self.task_waker.wake();
        Ok(())
    }

    /// How many messages have gone into the inbox. A reader's reads reach the task by another way, and
    /// carry this number to keep their place among the messages.
    pub(super) fn posted(&self) -> u64 {
        self.inbox.lock().posted
    }

    /// Closes the stream to its controllers before the task hears of it. Fails if the task is gone.
    pub(super) fn request_cancel(&self, request: CancelRequest) -> StreamResult<()> {
        self.post(ControllerMsg::Cancel(request), |_| {
            self.cancel_requested.store(true, Ordering::Release);
            true
        })
        .map_err(|_task_gone| StreamError::TaskDropped)
    }

    /// Whether `cancel()` has been called, and possibly not applied yet.
    pub(super) fn is_cancel_requested(&self) -> bool {
        self.cancel_requested.load(Ordering::Acquire)
    }

    /// Puts a chunk back where it was in the queue.
    pub(super) fn unread(&self, chunk: T, place: Option<u64>) {
        let _task_gone = self.post(ControllerMsg::Unread { chunk, place }, |inbox| {
            inbox.returning += 1;
            true
        });
    }

    pub(super) fn is_chunk_returning(&self) -> bool {
        self.inbox.lock().returning > 0
    }

    /// The next controller call for the task to apply. Without one, the task is woken when it
    /// comes.
    pub(super) fn next_message(&self, cx: &mut Context<'_>) -> Option<ControllerMsg<T>> {
        let next = || {
            let mut inbox = self.inbox.lock();
            let message = inbox.messages.pop_front();
            if matches!(message, Some(ControllerMsg::Unread { .. })) {
                inbox.returning -= 1;
            }
            message
        };
        next().or_else(|| {
            self.task_waker.register(cx.waker());
            // Checked again because a message may have come before the waker was in place.
            next()
        })
    }

    /// The caller keeps the size and hands it to [`uncount`](Self::uncount), because `size()` may
    /// answer differently the next time.
    pub(super) fn measure(&self, chunk: &T) -> usize {
        self.strategy.size(chunk)
    }

    /// Whether `error()` has been called, and possibly not applied yet.
    pub(super) fn is_error_requested(&self) -> bool {
        self.error_requested.load(Ordering::Acquire)
    }

    pub(super) fn count(&self, size: usize) {
        self.inbox.lock().count(size);
    }

    pub(super) fn uncount(&self, size: usize) {
        self.inbox.lock().uncount(size);
        self.shrink_waker.wake();
    }

    /// Wakes `waker` once, the next time a chunk stops counting as queued.
    pub(super) fn wake_on_shrink(&self, waker: &Waker) {
        self.shrink_waker.register(waker);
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
        let mut inbox = self.inbox.lock();
        inbox.task_gone = true;
        let unapplied = mem::take(&mut inbox.messages);
        drop(inbox);
        drop(unapplied);
        self.task_waker.take();
    }

    pub(super) fn stored_error(&self) -> StreamError {
        self.stored_error
            .read()
            .clone()
            .unwrap_or(StreamError::Errored)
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

    pub(super) fn closed(
        self: &SharedPtr<Self>,
    ) -> impl Future<Output = StreamResult<()>> + use<T> {
        let state = self.clone();
        let waiter = state.closed_wakers.slot();
        poll_fn(move |cx| waiter.poll_until(cx, || state.outcome()))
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

    /// Makes a waiting `ready()` count as demand, until [`stop_ready_wait`](Self::stop_ready_wait).
    pub(super) fn start_ready_wait(&self) {
        self.ready_waiting.fetch_add(1, Ordering::AcqRel);
        // A task that is gone has ended the stream, which `ready()` finds out by itself.
        let _ignored = self.post(ControllerMsg::ReadyWaiting, |_| true);
    }

    pub(super) fn stop_ready_wait(&self) {
        self.ready_waiting.fetch_sub(1, Ordering::AcqRel);
    }

    pub(super) fn is_ready_awaited(&self) -> bool {
        self.ready_waiting.load(Ordering::Acquire) > 0
    }

    /// Which end the stream has come to or is coming to, as a refused controller call reports it.
    fn ended_with(&self) -> Option<StreamError> {
        // An error can still reach a stream that is closing, so it is looked for first.
        if self.errored.load(Ordering::Acquire) || self.error_requested.load(Ordering::Acquire) {
            Some(StreamError::Errored)
        } else if self.closed.load(Ordering::Acquire)
            || self.cancel_requested.load(Ordering::Acquire)
        {
            Some(StreamError::Closed)
        } else if self.close_requested.load(Ordering::Acquire) {
            // With nothing queued the stream is closed at once, even if its task has yet to run.
            Some(if self.inbox.lock().queued_chunks == 0 {
                StreamError::Closed
            } else {
                StreamError::Closing
            })
        } else {
            None
        }
    }

    pub(super) fn desired_size(&self) -> Option<isize> {
        // Spec ReadableStreamDefaultControllerGetDesiredSize: errored → null, closed → 0, else
        // HWM − queue size. error()/close() set error_requested/close_requested synchronously, so a
        // read in the same frame (e.g. from start()) reflects the transition before the task commits
        // it, and cancel() closes the stream in the same way. Closing an empty queue is "closed" at
        // once (spec ReadableStreamClose); closing with a queue still draining stays "readable",
        // keeping HWM − queue size until it empties.
        if self.errored.load(Ordering::Acquire) || self.error_requested.load(Ordering::Acquire) {
            return None;
        }
        let (queued, queued_chunks) = {
            let inbox = self.inbox.lock();
            (inbox.queued_size, inbox.queued_chunks)
        };
        if self.closed.load(Ordering::Acquire)
            || self.cancel_requested.load(Ordering::Acquire)
            || (self.close_requested.load(Ordering::Acquire) && queued_chunks == 0)
        {
            return Some(0);
        }
        Some(remaining_capacity(self.high_water_mark, queued))
    }
}

/// How a [`ReadableSource`](super::ReadableSource) puts chunks into its stream, and closes or errors
/// it.
///
/// A clone can be kept outside the source, to push chunks without waiting for `pull()`.
pub struct ReadableStreamDefaultController<T: MaybeSend + 'static> {
    pub(super) shared: SharedPtr<SharedState<T>>,
}

debug_by_name!([T: MaybeSend + 'static] ReadableStreamDefaultController<T>);

impl<T: MaybeSend + 'static> Clone for ReadableStreamDefaultController<T> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T: MaybeSend + 'static> ReadableStreamDefaultController<T> {
    pub(super) fn new(shared: SharedPtr<SharedState<T>>) -> Self {
        Self { shared }
    }

    /// Whether the stream is closing, closed or errored, so that [`enqueue`](Self::enqueue) fails.
    /// Useful for breaking out of waits (e.g. backpressure loops) early.
    ///
    /// This includes a stream that has been cancelled. A stream that is dropped, or whose reader is, closes
    /// when its task next runs.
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
            || self.shared.cancel_requested.load(Ordering::Acquire)
            || self.shared.error_requested.load(Ordering::Acquire)
            || self.shared.errored.load(Ordering::Acquire)
    }

    /// Ends the stream once its queue is empty. Until then the chunks in it can still be read, and
    /// [`error`](Self::error) and a reader's `cancel()` still discard them.
    ///
    /// Fails if the stream is already closing, closed or errored.
    pub fn close(&self) -> StreamResult<()> {
        self.request_end(ControllerMsg::Close)
            .map_err(|_refused| self.refusal())
    }

    fn refusal(&self) -> StreamError {
        self.shared.ended_with().unwrap_or(StreamError::TaskDropped)
    }

    /// Queues the message that ends the stream, unless it is ending or has ended.
    fn request_end(&self, msg: ControllerMsg<T>) -> Result<(), ControllerMsg<T>> {
        self.shared.post(msg, |_| {
            let open = !self.is_stream_unusable();
            if open {
                self.shared.close_requested.store(true, Ordering::Release);
            }
            open
        })
    }

    /// Adds a chunk to the stream, for a waiting read or for the queue.
    ///
    /// After `Ok`, only an error or a `cancel()` can discard the chunk. A [`close`](Self::close)
    /// called at the same time on another thread takes effect after it.
    ///
    /// Fails once the stream is closing, closed or errored. Dropping the stream, or the reader it
    /// became, closes it too, which is how a source that pushes from outside `pull()` finds out
    /// that nobody is left to read.
    pub fn enqueue(&self, chunk: T) -> StreamResult<()> {
        // A refused chunk is not measured.
        if let Some(ended) = self.shared.ended_with() {
            return Err(ended);
        }
        let size = self.shared.measure(&chunk);
        self.shared
            .post(ControllerMsg::Enqueue { chunk, size }, |inbox| {
                // Checked again because the stream may have ended meanwhile, even from `size()`.
                let open = !self.is_stream_unusable();
                if open {
                    inbox.count(size);
                }
                open
            })
            .map_err(|_refused| self.refusal())
    }

    /// Errors the stream and discards the queue. Does nothing if it has already closed or errored.
    ///
    /// A [`close`](Self::close) that is still waiting for the queue to drain does not count as closed,
    /// and the error replaces it.
    pub fn error(&self, error: StreamError) {
        // Spec §3.6.5: error() takes effect while the state is "readable". A close() whose queue
        // is still draining stays "readable" (closing), so error() must still apply then — hence
        // this does NOT gate on `close_requested` (unlike enqueue/close). Only a closed, errored,
        // or already-erroring stream is a no-op. A close of an *empty* queue is "closed" at once;
        // the message still sends, but the task's Error handler skips it once state is Closed.
        let _ignored = self.shared.post(ControllerMsg::Error(error), |_| {
            let applies = !self.shared.closed.load(Ordering::Acquire)
                && !self.shared.cancel_requested.load(Ordering::Acquire)
                && !self.shared.errored.load(Ordering::Acquire)
                && !self.shared.error_requested.load(Ordering::Acquire);
            if applies {
                self.shared.error_requested.store(true, Ordering::Release);
            }
            applies
        });
    }

    /// Whether the stream has been cancelled.
    pub(crate) fn is_cancel_requested(&self) -> bool {
        self.shared.is_cancel_requested()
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
        self.shared
            .post(ControllerMsg::ReportEnd(tx), |_| true)
            .ok()?;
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
        let _ignored = self.request_end(ControllerMsg::ErrorOnceDrained(error));
    }
}
