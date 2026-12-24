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
use self::task::stream_task;
use super::error::StreamError;
use super::shared::{StreamResult, WakerSet};
use super::{Locked, Unlocked};
use crate::platform::{MaybeSend, SharedPtr};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::channel::oneshot;
use futures::{SinkExt, future};
use parking_lot::RwLock;
use pin_project::pin_project;
use std::collections::VecDeque;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Waker;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    Writable,
    Closed,
    Errored,
}

struct PendingWrite<T> {
    chunk: T,
    completion_tx: Option<oneshot::Sender<StreamResult<()>>>,
}

/// Commands sent to stream task for state mutation
enum StreamCommand<T> {
    Write {
        chunk: T,
        completion: oneshot::Sender<StreamResult<()>>,
    },
    WriteFireAndForget {
        chunk: T,
    },
    Flush {
        completion: oneshot::Sender<StreamResult<()>>,
    },
    Close {
        completion: oneshot::Sender<StreamResult<()>>,
    },
    Abort {
        reason: Option<String>,
        completion: oneshot::Sender<StreamResult<()>>,
    },
    RegisterReadyWaker {
        waker: Waker,
    },
    RegisterClosedWaker {
        waker: Waker,
    },
}

#[pin_project]
pub struct WritableStream<T: MaybeSend + 'static, Sink, S = Unlocked> {
    command_tx: UnboundedSender<StreamCommand<T>>,
    backpressure: SharedPtr<AtomicBool>,
    closed: SharedPtr<AtomicBool>,
    errored: SharedPtr<AtomicBool>,
    locked: SharedPtr<AtomicBool>,
    queue_total_size: SharedPtr<AtomicUsize>,
    high_water_mark: SharedPtr<AtomicUsize>,
    stored_error: SharedPtr<RwLock<Option<StreamError>>>,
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

    fn get_stored_error(&self) -> StreamError {
        self.stored_error
            .read()
            .clone()
            .unwrap_or_else(|| "Stream is errored".into())
    }
}

impl<T, Sink> WritableStream<T, Sink, Unlocked>
where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    /// Abort the stream, signaling that no more data will be written.
    /// This rejects all pending writes and errors the stream.
    /// Matches WritableStream.abort() in WHATWG spec.
    pub async fn abort(&self, reason: Option<String>) -> StreamResult<()> {
        let (tx, rx) = oneshot::channel();

        // Send the Abort command to the stream task
        self.command_tx
            .clone()
            .send(StreamCommand::Abort {
                reason,
                completion: tx,
            })
            .await
            .map_err(|_| StreamError::TaskDropped)?;

        // Await the completion of the abort operation
        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    pub async fn close(&self) -> StreamResult<()> {
        let (tx, rx) = oneshot::channel();

        self.command_tx
            .clone()
            .send(StreamCommand::Close { completion: tx })
            .await
            .map_err(|_| StreamError::TaskDropped)?;

        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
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
            backpressure: SharedPtr::clone(&self.backpressure),
            closed: SharedPtr::clone(&self.closed),
            errored: SharedPtr::clone(&self.errored),
            locked: SharedPtr::clone(&self.locked),
            queue_total_size: SharedPtr::clone(&self.queue_total_size),
            high_water_mark: SharedPtr::clone(&self.high_water_mark),
            stored_error: SharedPtr::clone(&self.stored_error),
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
        let (command_tx, command_rx) = futures::channel::mpsc::unbounded();
        let high_water_mark = SharedPtr::new(AtomicUsize::new(strategy.high_water_mark()));
        let stored_error = SharedPtr::new(RwLock::new(None));

        // Spec: backpressure is set at construction from the initial desiredSize
        // (HWM − 0). A HWM of 0 means desiredSize 0, so the stream applies
        // backpressure immediately and ready() is pending until a write drains.
        let initial_backpressure = strategy.high_water_mark() == 0;

        let inner = WritableStreamInner {
            state: StreamState::Writable,
            queue: VecDeque::new(),
            queue_total_size: 0,
            strategy,
            sink: Some(sink),
            backpressure: initial_backpressure,
            close_requested: false,
            close_completions: Vec::new(),
            abort_reason: None,
            abort_requested: false,
            abort_completions: Vec::new(),
            stored_error: SharedPtr::clone(&stored_error),
            ready_wakers: WakerSet::new(),
            closed_wakers: WakerSet::new(),
            flush_completions: Vec::new(),
            pending_flush_commands: Vec::new(),
        };

        let backpressure = SharedPtr::new(AtomicBool::new(initial_backpressure));
        let closed = SharedPtr::new(AtomicBool::new(false));
        let errored = SharedPtr::new(AtomicBool::new(false));
        let locked = SharedPtr::new(AtomicBool::new(false));
        let queue_total_size = SharedPtr::new(AtomicUsize::new(0));

        let (ctrl_tx, ctrl_rx): (
            UnboundedSender<ControllerMsg>,
            UnboundedReceiver<ControllerMsg>,
        ) = unbounded();
        let controller = WritableStreamDefaultController::new(ctrl_tx.clone());

        let fut = stream_task(
            command_rx,
            inner,
            SharedPtr::clone(&backpressure),
            SharedPtr::clone(&closed),
            SharedPtr::clone(&errored),
            SharedPtr::clone(&queue_total_size),
            controller.clone(),
            ctrl_rx,
        );

        let stream = Self {
            command_tx,
            backpressure,
            closed,
            errored,
            locked,
            queue_total_size,
            high_water_mark,
            stored_error,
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

impl<T, Sink, S> WritableStream<T, Sink, S>
where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    // private helper
    fn desired_size(&self) -> Option<usize> {
        // Spec: errored → null (None); closed → 0 (Some(0)); otherwise HWM − queued
        if self.errored.load(Ordering::Acquire) {
            return None;
        }
        if self.closed.load(Ordering::Acquire) {
            return Some(0);
        }

        let queue_size = self.queue_total_size.load(Ordering::Acquire);
        let hwm = self.high_water_mark.load(Ordering::Acquire);

        if queue_size >= hwm {
            Some(0)
        } else {
            Some(hwm - queue_size)
        }
    }
}

impl<T: MaybeSend + 'static, Sink> Clone for WritableStream<T, Sink, Locked> {
    fn clone(&self) -> Self {
        Self {
            command_tx: self.command_tx.clone(),
            backpressure: SharedPtr::clone(&self.backpressure),
            closed: SharedPtr::clone(&self.closed),
            errored: SharedPtr::clone(&self.errored),
            locked: SharedPtr::clone(&self.locked),
            queue_total_size: SharedPtr::clone(&self.queue_total_size),
            high_water_mark: SharedPtr::clone(&self.high_water_mark),
            stored_error: SharedPtr::clone(&self.stored_error),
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
/// when finishing means turning accumulated state into a final result. A consequence
/// of owned-close is that **`abort` is not called once `close` is in flight**: by the
/// time an abort arrives during a pending close, the sink has already been moved into
/// the close operation. (The stream's promises still behave per spec — the close
/// rejects with the abort reason and the abort resolves — only the sink-side `abort`
/// callback is skipped in that interleaving.)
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
    /// cleanup. Not called once `close` is already in flight — see the trait docs.
    fn abort(
        &mut self,
        reason: Option<String>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        let _ = reason;
        future::ready(Ok(())) // default no-op
    }
}

struct WritableStreamInner<T, Sink> {
    state: StreamState,
    queue: VecDeque<PendingWrite<T>>,
    queue_total_size: usize,
    strategy: crate::platform::BoxedStrategyStatic<T>,
    sink: Option<Sink>,

    backpressure: bool,
    /// `close()` in progress flag and completions waiting for close
    close_requested: bool,
    close_completions: Vec<oneshot::Sender<StreamResult<()>>>,

    abort_reason: Option<String>,
    /// `abort()` in progress flag and completions waiting for abort
    abort_requested: bool,
    abort_completions: Vec<oneshot::Sender<StreamResult<()>>>,

    stored_error: SharedPtr<RwLock<Option<StreamError>>>,

    ready_wakers: WakerSet,
    closed_wakers: WakerSet,

    /// Track flush operations waiting for specific write counts
    flush_completions: Vec<(oneshot::Sender<StreamResult<()>>, usize)>,
    pending_flush_commands: Vec<oneshot::Sender<StreamResult<()>>>,
}

impl<T: MaybeSend + 'static, Sink> WritableStreamInner<T, Sink> {
    /// Update the stream's backpressure flag to reflect the current load.
    fn update_backpressure(&mut self) {
        let prev = self.backpressure;
        self.backpressure = self.queue_total_size >= self.strategy.high_water_mark();
        if prev && !self.backpressure {
            self.ready_wakers.wake_all();
        }
    }

    fn get_stored_error(&self) -> StreamError {
        self.stored_error
            .read()
            .clone()
            .unwrap_or_else(|| "Stream is errored".into())
    }

    /// Record the stream's stored error, first-wins. The spec fixes `[[storedError]]` when the
    /// stream first leaves the "writable" state (`WritableStreamStartErroring`); every later error
    /// source is a no-op for it. Each write/close/abort *promise* still carries its own error
    /// through its own completion channel — only this shared stored error is pinned to the first.
    fn set_stored_error(&self, err: StreamError) {
        let mut guard = self.stored_error.write();
        if guard.is_none() {
            *guard = Some(err);
        }
    }

    /// Reject every request still waiting on the stream with the stored error.
    ///
    /// When a `sink.write()` failure transitions the stream to Errored, the spec's
    /// erroring procedure clears *all* pending write requests plus the close
    /// request — not only the write whose sink call failed. Without this, a write
    /// queued behind the failing one (and a close queued behind that) would wait on
    /// a completion that is never sent. `close_requested` is cleared too, so the
    /// post-error poll does not mistake the drained close queue for a clean close.
    fn reject_pending_after_error(&mut self) {
        let error = self.get_stored_error();
        while let Some(pw) = self.queue.pop_front() {
            if let Some(tx) = pw.completion_tx {
                let _ = tx.send(Err(error.clone()));
            }
        }
        self.queue_total_size = 0;
        self.close_requested = false;
        for c in self.close_completions.drain(..) {
            let _ = c.send(Err(error.clone()));
        }
        for (c, _) in self.flush_completions.drain(..) {
            let _ = c.send(Err(error.clone()));
        }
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
