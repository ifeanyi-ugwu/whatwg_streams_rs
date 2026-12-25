mod builder;
mod controller;
mod io;
mod task;
mod writer;

pub use self::{
    builder::WritableStreamBuilder, controller::WritableStreamDefaultController,
    writer::WritableStreamDefaultWriter,
};

use self::controller::{ControllerMsg, Requests};
use self::task::{StreamTask, stream_task};
use super::error::StreamError;
use super::shared::{StreamResult, WakerSet, WakerSlot};
use super::{Locked, Unlocked};
use crate::platform::{BoxedStrategyStatic, MaybeSend, SharedPtr};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::channel::oneshot;
use futures::future;
use parking_lot::{Mutex, ReentrantMutex};
use pin_project::pin_project;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// Handles measure their own chunks. Reentrant because `size()` is user code that may hold
    /// a writer for this stream and use it.
    strategy: ReentrantMutex<BoxedStrategyStatic<T>>,
    high_water_mark: usize,
    ready_wakers: WakerSet,
    closed_wakers: WakerSet,
}

struct Status {
    state: StreamState,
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
            StreamState::Erroring(error) | StreamState::Errored(error) => Some(error.clone()),
            StreamState::Writable => None,
        }
    }
}

impl<T> Shared<T> {
    fn new(strategy: BoxedStrategyStatic<T>, requests: Requests) -> Self {
        Self {
            high_water_mark: strategy.high_water_mark(),
            strategy: ReentrantMutex::new(strategy),
            status: Mutex::new(Status {
                state: StreamState::Writable,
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
        let status = self.status.lock();
        match &status.state {
            StreamState::Erroring(error) | StreamState::Errored(error) => {
                Poll::Ready(Err(error.clone()))
            }
            StreamState::Writable
                if !status.closing && status.queued_size >= self.high_water_mark as u128 =>
            {
                Poll::Pending
            }
            _ => Poll::Ready(Ok(())),
        }
    }

    fn desired_size(&self) -> Option<usize> {
        let status = self.status.lock();
        match status.state {
            StreamState::Erroring(_) | StreamState::Errored(_) => None,
            StreamState::Closed => Some(0),
            StreamState::Writable => {
                let queued = usize::try_from(status.queued_size).unwrap_or(usize::MAX);
                Some(self.high_water_mark.saturating_sub(queued))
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
        status.unwritten += 1;
        status.queued_size += size as u128;
        Ok(self.requests.accept())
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
    /// one that every waiting call, and every later one, reports. Returns whether this was it.
    fn start_erroring(&self, error: StreamError) -> bool {
        let mut status = self.status.lock();
        if !matches!(status.state, StreamState::Writable) {
            return false;
        }
        status.state = StreamState::Erroring(error);
        drop(status);
        self.ready_wakers.wake_all();
        true
    }

    fn start_aborting_sink(&self) {
        self.status.lock().aborting_sink = true;
    }

    /// Moves to a final state and wakes everyone waiting on the stream.
    fn finish(&self, state: StreamState) {
        let mut status = self.status.lock();
        status.state = state;
        status.unwritten = 0;
        status.queued_size = 0;
        drop(status);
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
/// a [`ControllerMsg`], so that whichever came first wins.
enum StreamCommand<T> {
    /// Carries a chunk that [`Shared::accept`] has already counted.
    Write(PendingWrite<T>),
    Flush {
        completion: Completion,
    },
    Close(PendingClose),
}

/// A handle to a stream of chunks going into a [`WritableSink`]. A task, which the builder
/// spawns, drives the sink.
///
/// # Dropping
///
/// Dropping every handle does not close or abort the stream. The task writes the chunks it
/// has accepted, finishes a `close()` or `abort()` that was already requested, and then drops
/// the sink. [`WritableSink::close`] runs only if `close()` was called, so a stream whose end
/// matters to its destination needs an explicit `close()`.
///
/// If the task itself ends early, because the sink panicked or the runtime dropped it, every
/// waiting and later call returns [`StreamError::TaskDropped`].
#[pin_project]
pub struct WritableStream<T: MaybeSend + 'static, Sink, S = Unlocked> {
    /// Declared before `command_tx`, so it drops first. The task wakes when the last `command_tx`
    /// drops, and a transform stream then counts these pointers to learn that no handle is left.
    pub(crate) controller: SharedPtr<WritableStreamDefaultController>,
    command_tx: UnboundedSender<StreamCommand<T>>,
    shared: SharedPtr<Shared<T>>,
    locked: SharedPtr<AtomicBool>,
    _sink: PhantomData<Sink>,
    _state: PhantomData<S>,
    flush_receiver: Option<PendingFlush>,
    close_receiver: Option<oneshot::Receiver<StreamResult<()>>>,
    /// Where this handle waits as a `Sink` or an `AsyncWrite`.
    ready_waiter: WakerSlot,
}

impl<T: MaybeSend, Sink, S> WritableStream<T, Sink, S> {
    pub fn locked(&self) -> bool {
        self.locked.load(Ordering::Acquire)
    }

    async fn request_abort(&self, reason: Option<StreamError>) -> StreamResult<()> {
        let (completion, result) = oneshot::channel();
        self.controller.send_abort(reason, completion)?;
        result.await.unwrap_or(Err(StreamError::TaskDropped))
    }

    async fn request_close(&self) -> StreamResult<()> {
        let result = self.start_close()?;
        result.await.unwrap_or(Err(StreamError::TaskDropped))
    }

    fn start_close(&self) -> StreamResult<oneshot::Receiver<StreamResult<()>>> {
        let request = self.shared.start_closing()?;
        let (completion, result) = oneshot::channel();
        self.send_command(StreamCommand::Close(PendingClose {
            request,
            completion,
        }))?;
        Ok(result)
    }

    /// Hands a chunk to the task, however full the queue is.
    fn submit_write(&self, chunk: T, completion: Option<Completion>) -> StreamResult<()> {
        let size = self.shared.strategy.lock().size(&chunk);
        let request = self.shared.accept(size)?;
        self.send_command(StreamCommand::Write(PendingWrite {
            chunk,
            size,
            request,
            completion,
        }))
    }

    fn send_command(&self, command: StreamCommand<T>) -> StreamResult<()> {
        self.command_tx
            .unbounded_send(command)
            .map_err(|_| StreamError::TaskDropped)
    }
}

impl<T, Sink> WritableStream<T, Sink, Unlocked>
where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    /// Abort the stream: it takes no more chunks, and the sink's [`abort`](WritableSink::abort)
    /// runs once the write in progress, if any, has finished. Queued writes then reject with
    /// `reason` itself, or with [`StreamError::Aborted`] if it is `None`. A queued close, and the
    /// writer's [`closed()`](WritableStreamDefaultWriter::closed), reject with it once the sink's
    /// `abort` has finished too.
    ///
    /// A write or close requested while the sink had nothing to do counts as in progress, even if
    /// the stream's task has not run since.
    ///
    /// Once [`WritableSink::close`] has started, its outcome is this call's outcome too, and
    /// `WritableSink::abort` is not called. A sink call that may take long can watch
    /// [`WritableStreamDefaultController::abort_future`] to give up early, `close` included.
    pub async fn abort(&self, reason: Option<StreamError>) -> StreamResult<()> {
        self.request_abort(reason).await
    }

    pub async fn close(&self) -> StreamResult<()> {
        self.request_close().await
    }
}

impl<T, Sink> WritableStream<T, Sink, Unlocked>
where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    #[allow(clippy::type_complexity)]
    pub fn get_writer(
        &self,
    ) -> Result<
        (
            WritableStream<T, Sink, Locked>,
            WritableStreamDefaultWriter<T, Sink>,
        ),
        StreamError,
    > {
        // Attempt to atomically acquire the lock:
        if self
            .locked
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("Stream already locked".into());
        }

        let locked = WritableStream {
            command_tx: self.command_tx.clone(),
            shared: SharedPtr::clone(&self.shared),
            locked: SharedPtr::clone(&self.locked),
            _sink: PhantomData,
            _state: PhantomData::<Locked>,
            flush_receiver: None,
            close_receiver: None,
            ready_waiter: self.shared.ready_wakers.slot(),
            controller: self.controller.clone(),
        };

        Ok((locked.clone(), WritableStreamDefaultWriter::new(locked)))
    }
}

impl<T: MaybeSend + 'static, Sink> WritableStream<T, Sink>
where
    Sink: WritableSink<T> + 'static,
{
    /// Common constructor logic shared between spawn variants
    pub(crate) fn new_inner(
        sink: Sink,
        strategy: crate::platform::BoxedStrategy<T>,
    ) -> (Self, impl Future<Output = ()>) {
        let (command_tx, command_rx) = unbounded();
        let (ctrl_tx, ctrl_rx): (
            UnboundedSender<ControllerMsg>,
            UnboundedReceiver<ControllerMsg>,
        ) = unbounded();
        let requests = Requests::default();
        let controller = WritableStreamDefaultController::new(ctrl_tx, requests.clone());
        let shared = SharedPtr::new(Shared::new(strategy, requests));

        let fut = stream_task(StreamTask::new(
            sink,
            SharedPtr::clone(&shared),
            controller.clone(),
            command_rx,
            ctrl_rx,
        ));

        let ready_waiter = shared.ready_wakers.slot();
        let stream = Self {
            command_tx,
            shared,
            locked: SharedPtr::new(AtomicBool::new(false)),
            _sink: PhantomData,
            _state: PhantomData,
            flush_receiver: None,
            close_receiver: None,
            ready_waiter,
            controller: controller.into(),
        };

        (stream, fut)
    }
}

impl<T: MaybeSend + 'static, Sink> Clone for WritableStream<T, Sink, Locked> {
    fn clone(&self) -> Self {
        Self {
            command_tx: self.command_tx.clone(),
            shared: SharedPtr::clone(&self.shared),
            locked: SharedPtr::clone(&self.locked),
            _sink: PhantomData,
            _state: PhantomData,
            flush_receiver: None,
            close_receiver: None,
            ready_waiter: self.shared.ready_wakers.slot(),
            controller: self.controller.clone(),
        }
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
/// [`abort_future`](WritableStreamDefaultController::abort_future) on a controller cloned
/// in `start`.
///
/// For cleanup that must run no matter how the stream ends — normal close, abort, or
/// an interrupted close — implement [`Drop`] on the sink rather than relying on
/// `abort`. The sink is always dropped when the stream finishes, so `Drop` is the
/// reliable teardown hook; `abort` is best used for the *reason*-carrying side effects
/// of an explicit abort.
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
