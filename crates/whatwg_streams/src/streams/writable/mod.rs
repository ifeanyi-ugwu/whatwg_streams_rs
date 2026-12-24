mod builder;
mod controller;
mod io;
mod task;
mod writer;

pub use self::{
    builder::WritableStreamBuilder, controller::WritableStreamDefaultController,
    writer::WritableStreamDefaultWriter,
};

use self::controller::ControllerMsg;
use self::task::{StreamTask, stream_task};
use super::error::StreamError;
use super::shared::{StreamResult, WakerSet};
use super::{Locked, Unlocked};
use crate::platform::{MaybeSend, SharedPtr};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::channel::oneshot;
use futures::future;
use parking_lot::Mutex;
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
    Errored(StreamError),
}

/// The part of the stream that its handles read directly.
struct Shared {
    status: Mutex<Status>,
    high_water_mark: usize,
    ready_wakers: WakerSet,
    closed_wakers: WakerSet,
}

struct Status {
    state: StreamState,
    /// `close()` has been accepted, so no more writes are.
    closing: bool,
    /// Total size of the chunks accepted and not yet written, the one in the sink included.
    queued_size: usize,
}

impl Shared {
    fn new(high_water_mark: usize) -> Self {
        Self {
            status: Mutex::new(Status {
                state: StreamState::Writable,
                closing: false,
                queued_size: 0,
            }),
            high_water_mark,
            ready_wakers: WakerSet::new(),
            closed_wakers: WakerSet::new(),
        }
    }

    fn state(&self) -> StreamState {
        self.status.lock().state.clone()
    }

    /// Whether the queue is full. A high-water mark of 0 is always full.
    fn backpressure(&self) -> bool {
        self.status.lock().queued_size >= self.high_water_mark
    }

    /// What `writer.ready()` reports: a stream that is closing has nothing left to wait for.
    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<StreamResult<()>> {
        poll_registered(&self.ready_wakers, cx, || self.readiness())
    }

    /// Waits until a write can be accepted, and fails once none ever will be.
    fn poll_accepting(&self, cx: &mut Context<'_>) -> Poll<StreamResult<()>> {
        poll_registered(&self.ready_wakers, cx, || match self.write_rejection() {
            Some(rejection) => Poll::Ready(Err(rejection)),
            None => self.readiness(),
        })
    }

    fn poll_closed(&self, cx: &mut Context<'_>) -> Poll<StreamResult<()>> {
        poll_registered(&self.closed_wakers, cx, || match self.state() {
            StreamState::Errored(error) => Poll::Ready(Err(error)),
            StreamState::Closed => Poll::Ready(Ok(())),
            StreamState::Writable => Poll::Pending,
        })
    }

    fn readiness(&self) -> Poll<StreamResult<()>> {
        let status = self.status.lock();
        match &status.state {
            StreamState::Errored(error) => Poll::Ready(Err(error.clone())),
            StreamState::Writable
                if !status.closing && status.queued_size >= self.high_water_mark =>
            {
                Poll::Pending
            }
            _ => Poll::Ready(Ok(())),
        }
    }

    fn desired_size(&self) -> Option<usize> {
        let status = self.status.lock();
        match status.state {
            StreamState::Errored(_) => None,
            StreamState::Closed => Some(0),
            StreamState::Writable => Some(self.high_water_mark.saturating_sub(status.queued_size)),
        }
    }

    /// Why a new write would be refused, if it would be.
    fn write_rejection(&self) -> Option<StreamError> {
        let status = self.status.lock();
        match &status.state {
            StreamState::Errored(error) => Some(error.clone()),
            StreamState::Closed => Some(StreamError::Closed),
            StreamState::Writable if status.closing => Some(StreamError::Closing),
            StreamState::Writable => None,
        }
    }

    fn start_closing(&self) -> StreamResult<()> {
        let mut status = self.status.lock();
        match &status.state {
            StreamState::Errored(error) => Err(error.clone()),
            StreamState::Writable if !status.closing => {
                status.closing = true;
                drop(status);
                self.ready_wakers.wake_all();
                Ok(())
            }
            _ => Err("stream is already closing or closed".into()),
        }
    }

    /// Counts an accepted chunk against the high-water mark.
    fn reserve(&self, size: usize) {
        let mut status = self.status.lock();
        status.queued_size = status.queued_size.saturating_add(size);
    }

    /// Gives back the size of a written chunk.
    fn release(&self, size: usize) {
        let mut status = self.status.lock();
        status.queued_size = status.queued_size.saturating_sub(size);
        let full = status.queued_size >= self.high_water_mark;
        drop(status);
        if !full {
            self.ready_wakers.wake_all();
        }
    }

    /// Moves to a final state and wakes everyone waiting on the stream.
    fn finish(&self, state: StreamState) {
        let mut status = self.status.lock();
        status.state = state;
        status.queued_size = 0;
        drop(status);
        self.ready_wakers.wake_all();
        self.closed_wakers.wake_all();
    }
}

/// Checks again after registering, because the change being waited for may have come, and woken
/// everyone, between the first check and the registration.
fn poll_registered(
    wakers: &WakerSet,
    cx: &mut Context<'_>,
    check: impl Fn() -> Poll<StreamResult<()>>,
) -> Poll<StreamResult<()>> {
    if let Poll::Ready(result) = check() {
        return Poll::Ready(result);
    }
    wakers.register(cx.waker());
    check()
}

struct PendingWrite<T> {
    chunk: T,
    size: usize,
    completion: Option<Completion>,
}

/// What the handles ask of the stream task. An abort travels with the controller's errors, as
/// a [`ControllerMsg`], so that whichever came first wins.
enum StreamCommand<T> {
    Write {
        chunk: T,
        completion: Option<Completion>,
    },
    Flush {
        completion: Completion,
    },
    Close {
        completion: Completion,
    },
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
    command_tx: UnboundedSender<StreamCommand<T>>,
    shared: SharedPtr<Shared>,
    locked: SharedPtr<AtomicBool>,
    _sink: PhantomData<Sink>,
    _state: PhantomData<S>,
    #[pin]
    flush_receiver: Option<oneshot::Receiver<StreamResult<()>>>,
    #[pin]
    close_receiver: Option<oneshot::Receiver<Result<(), StreamError>>>,
    #[pin]
    write_receiver: Option<oneshot::Receiver<Result<(), StreamError>>>,
    pending_write_len: Option<usize>,
    pub(crate) controller: SharedPtr<WritableStreamDefaultController>,
}

impl<T: MaybeSend, Sink, S> WritableStream<T, Sink, S> {
    pub fn locked(&self) -> bool {
        self.locked.load(Ordering::Acquire)
    }

    async fn request_abort(&self, reason: Option<String>) -> StreamResult<()> {
        let (completion, result) = oneshot::channel();
        self.controller.send_abort(reason, completion)?;
        result.await.unwrap_or(Err(StreamError::TaskDropped))
    }

    async fn request_close(&self) -> StreamResult<()> {
        let (completion, result) = oneshot::channel();
        self.send_command(StreamCommand::Close { completion })?;
        result.await.unwrap_or(Err(StreamError::TaskDropped))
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
    /// Abort the stream: queued writes and a queued close reject with
    /// [`StreamError::Aborted`], and the sink's [`abort`](WritableSink::abort) runs once the
    /// write in progress, if any, has finished.
    ///
    /// Once [`WritableSink::close`] has started, its outcome is this call's outcome too, and
    /// `WritableSink::abort` is not called. A sink call that may take long can watch
    /// [`WritableStreamDefaultController::abort_future`] to give up early, `close` included.
    pub async fn abort(&self, reason: Option<String>) -> StreamResult<()> {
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
            write_receiver: None,
            pending_write_len: None,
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
        let controller = WritableStreamDefaultController::new(ctrl_tx);
        let shared = SharedPtr::new(Shared::new(strategy.high_water_mark()));

        let fut = stream_task(StreamTask::new(
            sink,
            strategy,
            SharedPtr::clone(&shared),
            controller.clone(),
            command_rx,
            ctrl_rx,
        ));

        let stream = Self {
            command_tx,
            shared,
            locked: SharedPtr::new(AtomicBool::new(false)),
            _sink: PhantomData,
            _state: PhantomData,
            flush_receiver: None,
            close_receiver: None,
            write_receiver: None,
            pending_write_len: None,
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
            write_receiver: None,
            pending_write_len: None,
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
    fn abort(
        &mut self,
        reason: Option<String>,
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
