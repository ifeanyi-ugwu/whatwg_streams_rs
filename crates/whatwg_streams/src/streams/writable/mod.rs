mod builder;
mod controller;
mod io;
mod task;
mod writer;

pub use self::{
    builder::WritableStreamBuilder,
    controller::WritableStreamDefaultController,
    writer::{TryEnqueueError, WritableStreamDefaultWriter},
};

use self::controller::{Failure, Requests};
use self::task::{StreamTask, stream_task};
use super::error::StreamError;
use super::platform::{BoxedStrategy, MaybeSend, SharedPtr};
use super::shared::{
    Release, SizePanicked, StreamResult, WakerSet, WakerSlot, debug_by_name, remaining_capacity,
};
use futures::channel::mpsc::{UnboundedSender, unbounded};
use futures::channel::oneshot;
use futures::future::{self, poll_fn};
use parking_lot::Mutex;
use pin_project::pin_project;
use std::future::Future;
use std::mem;
use std::task::{Context, Poll};

type Completion = oneshot::Sender<StreamResult<()>>;

#[derive(Debug, Clone)]
enum StreamState {
    Writable,
    Closed,
    /// The stream has failed and takes no more chunks, but the sink still has a call running:
    /// the one that was in progress, or the `abort()` that follows it. A `close()` that was
    /// running and succeeds still closes the stream.
    Erroring(StreamError),
    /// The stream has failed and the sink is finished with.
    Errored(StreamError),
}

impl StreamState {
    fn error(&self) -> Option<&StreamError> {
        match self {
            Self::Erroring(error) | Self::Errored(error) => Some(error),
            Self::Writable | Self::Closed => None,
        }
    }
}

/// The part of the stream that its handles read directly.
struct Shared<T> {
    status: Mutex<Status>,
    requests: Requests,
    /// Handles measure their own chunks. No lock is held during `size()`, which is user code and may
    /// use a writer of this stream or of another one.
    strategy: BoxedStrategy<T>,
    high_water_mark: usize,
    ready_wakers: WakerSet,
    closed_wakers: WakerSet,
}

struct Status {
    /// As the task has it. [`error`](Self::error) also knows of a failure on its way to the task.
    state: StreamState,
    requests: Requests,
    /// `close()` has been accepted, so no more writes are.
    closing: bool,
    /// `sink.abort()` is running. New calls get the stream's error at once, as in the spec's
    /// "errored" state, and only what was already waiting waits for the sink.
    aborting_sink: bool,
    /// Chunks accepted and not yet written: those in the sink, in the queue, and on their way
    /// to the task.
    unwritten: usize,
    /// Total size of the unwritten chunks. Wider than one size, so the sum stays exact.
    queued_size: u128,
}

impl Status {
    /// What the stream has failed with, or is about to.
    fn error(&self) -> Option<StreamError> {
        match &self.state {
            StreamState::Writable => self.requests.failure(),
            state => state.error().cloned(),
        }
    }

    /// The error that every new call gets, once the stream takes none of any kind.
    fn final_error(&self) -> Option<StreamError> {
        match &self.state {
            StreamState::Errored(error) => Some(error.clone()),
            StreamState::Erroring(error) if self.aborting_sink => Some(error.clone()),
            _ => None,
        }
    }

    fn write_rejection(&self) -> Option<StreamError> {
        if let Some(error) = self.final_error() {
            return Some(error);
        }
        match &self.state {
            StreamState::Closed => Some(StreamError::Closed),
            _ if self.closing => Some(StreamError::Closing),
            _ => self.error(),
        }
    }

    /// What a `ready()` reports.
    fn readiness(&self, high_water_mark: usize) -> Poll<StreamResult<()>> {
        if let Some(error) = self.error() {
            return Poll::Ready(Err(error));
        }
        match self.state {
            StreamState::Writable
                if !self.closing && self.queued_size >= high_water_mark as u128 =>
            {
                Poll::Pending
            }
            _ => Poll::Ready(Ok(())),
        }
    }
}

impl<T> Shared<T> {
    fn new(strategy: BoxedStrategy<T>, requests: Requests) -> Self {
        Self {
            high_water_mark: strategy.high_water_mark(),
            strategy,
            status: Mutex::new(Status {
                state: StreamState::Writable,
                requests: requests.clone(),
                closing: false,
                aborting_sink: false,
                unwritten: 0,
                queued_size: 0,
            }),
            requests,
            ready_wakers: WakerSet::new(),
            closed_wakers: WakerSet::new(),
        }
    }

    /// What a call gets that a task which died will not answer: the error that had failed the stream.
    fn error_without_task(&self) -> StreamError {
        let error = self.status.lock().error();
        error.unwrap_or(StreamError::TaskDropped)
    }

    fn state(&self) -> StreamState {
        self.status.lock().state.clone()
    }

    /// What `writer.ready()` reports: a stream that is closing has nothing left to wait for.
    fn poll_ready(&self, waiter: &WakerSlot, cx: &mut Context<'_>) -> Poll<StreamResult<()>> {
        poll_registered(waiter, cx, || self.readiness())
    }

    /// Waits until a write can be accepted, and fails once none ever will be.
    fn poll_accepting(&self, waiter: &WakerSlot, cx: &mut Context<'_>) -> Poll<StreamResult<()>> {
        poll_registered(waiter, cx, || {
            let rejection = self.status.lock().write_rejection();
            rejection.map_or_else(|| self.readiness(), |error| Poll::Ready(Err(error)))
        })
    }

    fn poll_closed(&self, waiter: &WakerSlot, cx: &mut Context<'_>) -> Poll<StreamResult<()>> {
        poll_registered(waiter, cx, || match self.state() {
            StreamState::Errored(error) => Poll::Ready(Err(error)),
            StreamState::Closed => Poll::Ready(Ok(())),
            StreamState::Writable | StreamState::Erroring(_) => Poll::Pending,
        })
    }

    fn readiness(&self) -> Poll<StreamResult<()>> {
        self.status.lock().readiness(self.high_water_mark)
    }

    /// Spec WritableStreamDefaultWriterRelease: what still waits for `closed` or `ready` fails.
    fn release_writer(&self, closed: &Release, ready: &Release) {
        let status = self.status.lock();
        if matches!(status.state, StreamState::Closed | StreamState::Errored(_)) {
            return;
        }
        closed.settle(Err(StreamError::WriterReleased));
        match status.readiness(self.high_water_mark) {
            Poll::Pending => ready.settle(Err(StreamError::WriterReleased)),
            // There was room, even if the next writer takes it before the wait is polled.
            Poll::Ready(Ok(())) => ready.settle(Ok(())),
            // The stream keeps its error, so the wait finds it there.
            Poll::Ready(Err(_)) => {}
        }
        drop(status);
        closed.wake();
        ready.wake();
    }

    fn desired_size(&self) -> Option<isize> {
        let status = self.status.lock();
        match status.state {
            StreamState::Erroring(_) | StreamState::Errored(_) => None,
            StreamState::Closed => Some(0),
            StreamState::Writable if self.requests.is_failing() => None,
            StreamState::Writable => {
                Some(remaining_capacity(self.high_water_mark, status.queued_size))
            }
        }
    }

    /// Returns the number of the request.
    fn start_closing(&self) -> StreamResult<u64> {
        let mut status = self.status.lock();
        if let Some(error) = status.final_error() {
            return Err(error);
        }
        match &status.state {
            StreamState::Writable | StreamState::Erroring(_) if !status.closing => {
                status.closing = true;
                let request = self.requests.accept();
                drop(status);
                self.ready_wakers.wake_all();
                Ok(request)
            }
            StreamState::Closed => Err(StreamError::Closed),
            _ => Err(StreamError::Closing),
        }
    }

    /// Accepts a chunk of this size and counts it against the high-water mark, or says why the
    /// stream takes no more. An accepted chunk is written unless the stream fails first. Returns
    /// the number of the request.
    fn accept(&self, size: usize) -> StreamResult<u64> {
        let mut status = self.status.lock();
        if let Some(rejection) = status.write_rejection() {
            return Err(rejection);
        }
        Ok(self.count_accepted(&mut status, size))
    }

    /// As [`accept`](Self::accept), but returns `None` if the queue has no room. Any room is enough, however
    /// large the chunk, as it is for `ready()`. The check and the count share one lock, so callers on several
    /// threads cannot take the same room.
    fn accept_if_ready(&self, size: usize) -> StreamResult<Option<u64>> {
        let mut status = self.status.lock();
        if let Some(rejection) = status.write_rejection() {
            return Err(rejection);
        }
        if status.queued_size >= self.high_water_mark as u128 {
            return Ok(None);
        }
        Ok(Some(self.count_accepted(&mut status, size)))
    }

    fn count_accepted(&self, status: &mut Status, size: usize) -> u64 {
        status.unwritten += 1;
        status.queued_size += size as u128;
        self.requests.accept()
    }

    /// Takes a written chunk out of the count.
    fn written(&self, size: usize) {
        let mut status = self.status.lock();
        status.unwritten = status.unwritten.saturating_sub(1);
        status.queued_size = status.queued_size.saturating_sub(size as u128);
        let full = status.queued_size >= self.high_water_mark as u128;
        drop(status);
        if !full {
            self.ready_wakers.wake_all();
        }
    }

    fn all_written(&self) -> bool {
        self.status.lock().unwritten == 0
    }

    /// Fails the stream while the sink may still be running. The first error to get here is the
    /// one that every waiting call, and every later one, reports. Returns the error that a stream which
    /// had none now has.
    fn start_erroring(&self, error: StreamError) -> Option<StreamError> {
        let mut status = self.status.lock();
        if !matches!(status.state, StreamState::Writable) {
            return None;
        }
        // Another failure can be on its way here, and callers have been told of it.
        let error = status.error().unwrap_or(error);
        status.state = StreamState::Erroring(error.clone());
        drop(status);
        self.ready_wakers.wake_all();
        Some(error)
    }

    fn start_aborting_sink(&self) {
        self.status.lock().aborting_sink = true;
    }

    /// Moves to a final state and wakes everyone waiting on the stream.
    fn finish(&self, state: StreamState) {
        let mut status = self.status.lock();
        // Its error may be the last clone, and dropping that runs user code, which can use the stream.
        let replaced = std::mem::replace(&mut status.state, state);
        status.unwritten = 0;
        status.queued_size = 0;
        drop(status);
        drop(replaced);
        self.requests.stream_ended();
        self.ready_wakers.wake_all();
        self.closed_wakers.wake_all();
    }
}

struct PendingFlush {
    result: oneshot::Receiver<StreamResult<()>>,
    /// [`Requests::accepted`] when the flush was requested.
    accepted: u64,
}

/// Checks again after registering, because the change being waited for may have come, and woken
/// everyone, between the first check and the registration.
fn poll_registered(
    waiter: &WakerSlot,
    cx: &mut Context<'_>,
    check: impl Fn() -> Poll<StreamResult<()>>,
) -> Poll<StreamResult<()>> {
    if let Poll::Ready(result) = check() {
        return Poll::Ready(result);
    }
    waiter.register(cx.waker());
    check()
}

struct PendingWrite<T> {
    chunk: T,
    size: usize,
    request: u64,
    completion: Option<Completion>,
}

struct PendingClose {
    request: u64,
    completion: Completion,
}

/// What the handles ask of the stream task. An abort travels with the controller's errors, as
/// a [`ControllerMsg`](controller::ControllerMsg), so that whichever came first wins.
enum StreamCommand<T> {
    /// Carries a chunk that [`Shared::accept`] has already counted.
    Write(PendingWrite<T>),
    Flush {
        completion: Completion,
    },
    Close(PendingClose),
}

/// Waits for the task's answer. A task that dies has put the stream in its final state before it lets
/// go of what it had to answer.
async fn settled<T>(
    shared: SharedPtr<Shared<T>>,
    result: oneshot::Receiver<StreamResult<()>>,
) -> StreamResult<()> {
    result
        .await
        .unwrap_or_else(|_| Err(shared.error_without_task()))
}

/// A chunk that the stream did not take, and why.
pub(crate) struct Refused<T> {
    pub(crate) chunk: T,
    pub(crate) error: StreamError,
}

impl<T> From<Refused<T>> for StreamError {
    fn from(refused: Refused<T>) -> Self {
        refused.error
    }
}

/// The link to a stream's task that a stream, its writer and a pipe all act through.
pub(crate) struct WritableHandle<T> {
    /// Declared before `command_tx`, so it drops first. The task wakes when the last `command_tx`
    /// drops, and a transform stream then counts these pointers to learn that no handle is left.
    /// Each handle therefore keeps exactly one.
    controller: SharedPtr<WritableStreamDefaultController>,
    command_tx: UnboundedSender<StreamCommand<T>>,
    shared: SharedPtr<Shared<T>>,
}

impl<T> WritableHandle<T> {
    fn abort(
        &self,
        reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + use<T> {
        let aborted = self.start_abort(reason);
        async move { aborted?.await }
    }

    fn close(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        let closed = self.start_close();
        async move { closed?.await }
    }

    fn flush(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        let (completion, result) = oneshot::channel();
        let requested = self.send_command(StreamCommand::Flush { completion });
        let shared = self.shared.clone();
        async move {
            requested?;
            settled(shared, result).await
        }
    }

    /// Requests the abort before it returns. The future waits for the outcome, and does not count as
    /// a handle.
    pub(crate) fn start_abort(
        &self,
        reason: Option<StreamError>,
    ) -> StreamResult<impl Future<Output = StreamResult<()>> + use<T>> {
        let (completion, result) = oneshot::channel();
        let failed_before = self
            .controller
            .send_abort(reason, completion)
            .map_err(|_| self.shared.error_without_task())?;
        let shared = self.shared.clone();
        Ok(async move {
            result.await.unwrap_or_else(|_| {
                // Its own reason would not say that the sink never reported on it.
                Err(if failed_before {
                    shared.error_without_task()
                } else {
                    StreamError::TaskDropped
                })
            })
        })
    }

    /// Requests the close as [`start_abort`](Self::start_abort) does the abort.
    pub(crate) fn start_close(
        &self,
    ) -> StreamResult<impl Future<Output = StreamResult<()>> + use<T>> {
        Ok(settled(self.shared.clone(), self.request_close()?))
    }

    fn request_close(&self) -> StreamResult<oneshot::Receiver<StreamResult<()>>> {
        let request = self.shared.start_closing()?;
        let (completion, result) = oneshot::channel();
        self.send_command(StreamCommand::Close(PendingClose {
            request,
            completion,
        }))?;
        Ok(result)
    }

    /// Returns a future for the result of the write, which has been queued already.
    pub(crate) fn write(
        &self,
        chunk: T,
    ) -> Result<impl Future<Output = StreamResult<()>> + use<T>, Refused<T>> {
        let (completion, result) = oneshot::channel();
        self.submit_write(chunk, Some(completion))?;
        Ok(settled(self.shared.clone(), result))
    }

    /// Calls `size()`. A panic in it errors the stream, and goes on.
    fn measure(&self, chunk: &T) -> usize {
        struct FailOnUnwind<'a>(&'a Requests);

        impl Drop for FailOnUnwind<'_> {
            fn drop(&mut self) {
                let error = StreamError::other(SizePanicked);
                let _task_gone = self.0.send(Failure::SizePanicked(error));
            }
        }

        let guard = FailOnUnwind(&self.shared.requests);
        let size = self.shared.strategy.size(chunk);
        mem::forget(guard);
        size
    }

    /// Hands a chunk to the task, however full the queue is.
    fn submit_write(&self, chunk: T, completion: Option<Completion>) -> Result<(), Refused<T>> {
        let size = self.measure(&chunk);
        let request = match self.shared.accept(size) {
            Ok(request) => request,
            Err(error) => return Err(Refused { chunk, error }),
        };
        self.send_write(PendingWrite {
            chunk,
            size,
            request,
            completion,
        })
    }

    /// Hands a chunk to the task once the queue has any room. A caller that is woken and finds the room
    /// taken waits again.
    async fn enqueue_when_ready(&self, chunk: T) -> StreamResult<()> {
        let size = self.measure(&chunk);
        let waiter = self.shared.ready_wakers.slot();
        let accept = || self.shared.accept_if_ready(size).transpose();
        let request = poll_fn(|cx| waiter.poll_until(cx, accept)).await?;
        self.send_write(PendingWrite {
            chunk,
            size,
            request,
            completion: None,
        })?;
        Ok(())
    }

    /// Hands a chunk to the task if the queue has any room.
    fn try_enqueue(&self, chunk: T) -> Result<(), TryEnqueueError<T>> {
        let size = self.measure(&chunk);
        let request = match self.shared.accept_if_ready(size) {
            Ok(Some(request)) => request,
            Ok(None) => return Err(TryEnqueueError::Full(chunk)),
            Err(error) => return Err(TryEnqueueError::Rejected { chunk, error }),
        };
        self.send_write(PendingWrite {
            chunk,
            size,
            request,
            completion: None,
        })
        .map_err(|Refused { chunk, error }| TryEnqueueError::Rejected { chunk, error })
    }

    fn send_write(&self, write: PendingWrite<T>) -> Result<(), Refused<T>> {
        self.shared.requests.count_command();
        self.command_tx
            .unbounded_send(StreamCommand::Write(write))
            .map_err(|unsent| match unsent.into_inner() {
                StreamCommand::Write(PendingWrite { chunk, .. }) => Refused {
                    chunk,
                    error: self.shared.error_without_task(),
                },
                StreamCommand::Flush { .. } | StreamCommand::Close(_) => unreachable!(),
            })
    }

    fn send_command(&self, command: StreamCommand<T>) -> StreamResult<()> {
        self.shared.requests.count_command();
        self.command_tx
            .unbounded_send(command)
            .map_err(|_| self.shared.error_without_task())
    }

    pub(crate) fn ready(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        let shared = SharedPtr::clone(&self.shared);
        let waiter = shared.ready_wakers.slot();
        poll_fn(move |cx| shared.poll_ready(&waiter, cx))
    }

    /// Waits until the stream has been told to close, or reports the error that ended it. Writes
    /// are rejected from then on, while a writer's `closed()` still waits for the sink.
    pub(crate) fn closing(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        let shared = SharedPtr::clone(&self.shared);
        // Unlike `closed_wakers`, these are woken when a close is requested.
        let waiter = shared.ready_wakers.slot();
        poll_fn(move |cx| {
            poll_registered(&waiter, cx, || {
                let status = shared.status.lock();
                if let Some(error) = status.error() {
                    return Poll::Ready(Err(error));
                }
                match status.state {
                    StreamState::Writable if !status.closing => Poll::Pending,
                    _ => Poll::Ready(Ok(())),
                }
            })
        })
    }

    pub(crate) fn observe(&self) -> WritableObserver<T> {
        WritableObserver {
            shared: SharedPtr::clone(&self.shared),
            controller: WritableStreamDefaultController::clone(&self.controller),
        }
    }
}

/// Tells a pipe what becomes of its destination after the pipe has given up its handle. It does not
/// count as a handle itself.
pub(crate) struct WritableObserver<T> {
    shared: SharedPtr<Shared<T>>,
    /// A controller of its own, because the shared pointer to the stream's is what is counted.
    controller: WritableStreamDefaultController,
}

impl<T> WritableObserver<T> {
    /// The error that ended the stream, even if the sink is still running.
    pub(crate) fn failure(&self) -> Option<StreamError> {
        self.shared.status.lock().error()
    }

    /// Tells the sink of an abort, for a stream that has failed already. The outcome is of no interest,
    /// because it is that of the failure.
    pub(crate) fn pass_on_abort(&self, reason: Option<StreamError>) {
        let (completion, _) = oneshot::channel();
        let _task_gone = self.controller.send_abort(reason, completion);
    }

    /// Resolves with the [`failure`](Self::failure), and stays pending if there never is one.
    pub(crate) async fn failed(&self) -> StreamError {
        let waiter = self.shared.ready_wakers.slot();
        poll_fn(|cx| waiter.poll_until(cx, || self.failure())).await
    }
}

/// A stream of chunks going into a [`WritableSink`]. A task, which the builder spawns, drives the
/// sink.
///
/// # Writing
///
/// There is one handle to a stream at a time, so no two parts of a program can write to it or end it
/// behind each other's back:
///
/// - [`get_writer`](Self::get_writer) turns the stream into its writer, and
///   [`release_lock`](WritableStreamDefaultWriter::release_lock) turns that back into the stream.
/// - [`pipe_to`](super::ReadableStream::pipe_to) borrows the stream for as long as the pipe runs.
///
/// Code that shares a stream shares the writer, in an `Arc` or an `Rc`: its methods take `&self`.
///
/// # Dropping
///
/// Dropping the stream or its writer does not close or abort it. The task writes the chunks it
/// has accepted, finishes a `close()` or `abort()` that was already requested, and then drops
/// the sink. [`WritableSink::close`] runs only if `close()` was called, so a stream whose end
/// matters to its destination needs an explicit `close()`.
///
/// If the task itself ends early, because the sink panicked or the runtime dropped it, every
/// waiting and later call returns the error that had already failed the stream, and
/// [`StreamError::TaskDropped`] if none had. Such an error comes from the sink's
/// [`error`](WritableStreamDefaultController::error), from a `size()` that panicked, or is the
/// reason of an `abort()`. The call the sink was running returns it too, although the sink did not
/// finish. The `abort()` whose reason failed the stream is the exception: it returns
/// `TaskDropped`, because the sink never reported on it.
///
/// After a panic, these calls return only where panics unwind; see [`StreamError::TaskDropped`].
#[pin_project]
pub struct WritableStream<T: MaybeSend + 'static> {
    pub(crate) handle: WritableHandle<T>,
    flush_receiver: Option<PendingFlush>,
    close_receiver: Option<oneshot::Receiver<StreamResult<()>>>,
    /// Where this stream waits as a `Sink` or an `AsyncWrite`.
    ready_waiter: WakerSlot,
}

debug_by_name!([T: MaybeSend + 'static] WritableStream<T>);

impl<T: MaybeSend + 'static> WritableStream<T> {
    /// Abort the stream: it takes no more chunks, and the sink's [`abort`](WritableSink::abort)
    /// runs once the write in progress, if any, has finished. Queued writes then reject with
    /// `reason` itself, or with [`StreamError::Aborted`] if it is `None`. A queued close, and the
    /// writer's [`closed()`](WritableStreamDefaultWriter::closed), reject with it once the sink's
    /// `abort` has finished too.
    ///
    /// A write or close requested while the sink had nothing to do counts as in progress, even if
    /// the stream's task has not run since.
    ///
    /// Once [`WritableSink::close`] has started, it wins: `WritableSink::abort` is not called, and this
    /// call has the outcome of the close. If the close succeeds, both return `Ok` and the stream is
    /// closed, not aborted. A sink call that may take long can watch
    /// [`WritableStreamDefaultController::signal`] to give up early, `close` included.
    ///
    /// The call itself makes the abort: a write after it is refused with the same error. Dropping the
    /// future does not take it back.
    pub fn abort(
        &self,
        reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + use<T> {
        self.handle.abort(reason)
    }

    /// Closes the stream once every accepted chunk is written. The close is requested by the call
    /// itself. See [`WritableStreamDefaultWriter::close`].
    pub fn close(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        self.handle.close()
    }

    /// Waits until every chunk accepted before the call has been written by the sink. See
    /// [`WritableStreamDefaultWriter::flush`].
    ///
    /// `stream.flush()` calls this method rather than the ones of `futures::SinkExt` and
    /// `futures::AsyncWriteExt`, which would be ambiguous where both traits are in scope.
    pub fn flush(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        self.handle.flush()
    }

    /// Turns the stream into its writer. [`release_lock`](WritableStreamDefaultWriter::release_lock)
    /// gives the stream back, for example to close it:
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use whatwg_streams::{StreamResult, WritableStream};
    /// async fn write_one(stream: WritableStream<u32>) -> StreamResult<()> {
    ///     let writer = stream.get_writer();
    ///     writer.write(1).await?;
    ///     let stream = writer.release_lock();
    ///     stream.close().await
    /// }
    /// ```
    ///
    /// Closing it while the writer has it does not compile:
    ///
    /// ```compile_fail,E0382
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use whatwg_streams::{StreamResult, WritableStream};
    /// async fn write_one(stream: WritableStream<u32>) -> StreamResult<()> {
    ///     let writer = stream.get_writer();
    ///     writer.write(1).await?;
    ///     stream.close().await
    /// }
    /// ```
    ///
    /// Neither does a second writer beside the first. With the `release_lock()` it does:
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use whatwg_streams::WritableStream;
    /// fn write_twice(stream: WritableStream<u32>) {
    ///     let first = stream.get_writer();
    ///     let stream = first.release_lock();
    ///     let second = stream.get_writer();
    /// }
    /// ```
    ///
    /// ```compile_fail,E0382
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use whatwg_streams::WritableStream;
    /// fn write_twice(stream: WritableStream<u32>) {
    ///     let first = stream.get_writer();
    ///     let second = stream.get_writer();
    /// }
    /// ```
    pub fn get_writer(self) -> WritableStreamDefaultWriter<T> {
        WritableStreamDefaultWriter::new(self)
    }

    /// Common constructor logic shared between spawn variants
    pub(crate) fn new_inner<Sink: WritableSink<T>>(
        sink: Sink,
        strategy: BoxedStrategy<T>,
    ) -> (Self, impl Future<Output = ()>) {
        let (command_tx, command_rx) = unbounded();
        let requests = Requests::default();
        let controller = WritableStreamDefaultController::new(requests.clone());
        let shared = SharedPtr::new(Shared::new(strategy, requests));

        let fut = stream_task(StreamTask::new(
            sink,
            SharedPtr::clone(&shared),
            controller.clone(),
            command_rx,
        ));

        let ready_waiter = shared.ready_wakers.slot();
        let stream = Self {
            handle: WritableHandle {
                controller: controller.into(),
                command_tx,
                shared,
            },
            flush_receiver: None,
            close_receiver: None,
            ready_waiter,
        };

        (stream, fut)
    }

    /// The transform stream counts these pointers. See [`WritableHandle`].
    pub(crate) fn controller(&self) -> &SharedPtr<WritableStreamDefaultController> {
        &self.handle.controller
    }
}

/// The underlying destination for a [`WritableStream`]: the sink receives each
/// chunk and is told when the stream finishes or is torn down.
///
/// # Teardown and the close/abort relationship
///
/// `close` takes `self` by value — closing consumes the sink, which is convenient
/// when finishing means turning accumulated state into a final result. **`abort` is not
/// called once `close` has started**: the outcome of `close` decides how the stream ends,
/// and an `abort()` that arrives in the meantime waits for that outcome and returns it. A
/// `close` that may take long can still react to such an abort by watching
/// the [`signal`](WritableStreamDefaultController::signal) of a controller cloned
/// in `start`.
///
/// For cleanup that must run no matter how the stream ends — normal close, abort, or
/// an interrupted close — implement [`Drop`] on the sink rather than relying on
/// `abort`. The sink is always dropped when the stream finishes, so `Drop` is the
/// reliable teardown hook; `abort` is best used for the *reason*-carrying side effects
/// of an explicit abort.
///
/// Each method can be written as an `async fn`. The `MaybeSend` in the signatures means `Send` for the
/// streams at the root of the crate, whose futures must not hold an `Rc` across an `.await`. It asks for
/// nothing under `local`.
pub trait WritableSink<T: MaybeSend + 'static>: MaybeSend + Sized + 'static {
    /// Called once before the first write, to set up the sink.
    fn start(
        &mut self,
        #[allow(unused)] controller: &mut WritableStreamDefaultController,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        future::ready(Ok(())) // default no-op
    }

    /// Called for each chunk written to the stream. Returning the future unresolved
    /// applies backpressure: the writer's `write` does not resolve until this does.
    fn write(
        &mut self,
        chunk: T,
        controller: &mut WritableStreamDefaultController,
    ) -> impl std::future::Future<Output = StreamResult<()>> + MaybeSend;

    /// Called once after all writes complete, when the writer closes the stream.
    ///
    /// Takes `self` by value so the sink can consume its accumulated state to produce
    /// a final result. Not called if the stream is aborted instead of closed. See the
    /// trait docs for why teardown that must always run belongs in [`Drop`].
    fn close(self) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        future::ready(Ok(())) // default no-op
    }

    /// Called when the stream is aborted with the abort reason, for reason-carrying
    /// cleanup. Not called once `close` has started — see the trait docs.
    ///
    /// A pipe whose source failed aborts with the source's error, which
    /// [`StreamError::downcast_ref`] returns with its own type.
    fn abort(
        &mut self,
        reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        let _ = reason;
        future::ready(Ok(())) // default no-op
    }
}

#[cfg(test)]
mod async_write_integration_tests;
#[cfg(test)]
mod sink_integration_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod writable_builder_tests;
