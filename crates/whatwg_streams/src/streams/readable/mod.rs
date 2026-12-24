mod builder;
mod byte;
mod controller;
mod pipe;
mod reader;
mod task;
mod tee;

pub use self::{
    builder::{ReadableStreamBuilder, TryAsyncStreamSource},
    byte::{ByobRequest, ReadableByteStreamController, ReadableStreamBYOBReader},
    controller::ReadableStreamDefaultController,
    pipe::{PipeBuilder, StreamPipeOptions},
    reader::ReadableStreamDefaultReader,
    tee::{BackpressureMode, TeeBuilder, TeeConfig, TeeSource},
};
pub use super::{
    byte_source_trait::ReadableByteSource,
    byte_state::{ByteStreamState, ByteStreamStateInterface},
    error::StreamError,
    transform::{TransformReadableSource, TransformStream},
    writable::{WritableSink, WritableStream},
};

use self::{controller::SharedState, task::ReadableStreamTask};
use super::shared::StreamResult;
use super::{Locked, Unlocked};
use crate::platform::{MaybeSend, MaybeSync, SharedPtr};
use futures::{
    channel::{
        mpsc::{UnboundedSender, unbounded},
        oneshot,
    },
    io::AsyncRead,
    stream::{Stream, StreamExt},
};
use parking_lot::RwLock;
use std::{
    future::Future,
    io::Result as IoResult,
    marker::PhantomData,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering},
    task::{Context, Poll},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    Readable,
    Closed,
    Errored,
}

// ----------- Stream Type Markers -----------
pub struct DefaultStream;
pub struct ByteStream;

// ----------- Stream Type Marker Trait -----------
pub trait StreamTypeMarker: MaybeSend + 'static {
    type Controller<T: MaybeSend + 'static>: MaybeSend + MaybeSync + Clone + 'static;

    /// The controller, for a stream type whose state lives behind the default controller. Lets the
    /// reader, which serves both stream types, reach that state.
    #[doc(hidden)]
    fn as_default_controller<T: MaybeSend + 'static>(
        _controller: &Self::Controller<T>,
    ) -> Option<&ReadableStreamDefaultController<T>> {
        None
    }
}

impl StreamTypeMarker for DefaultStream {
    type Controller<T: MaybeSend + 'static> = ReadableStreamDefaultController<T>;

    fn as_default_controller<T: MaybeSend + 'static>(
        controller: &Self::Controller<T>,
    ) -> Option<&ReadableStreamDefaultController<T>> {
        Some(controller)
    }
}

impl StreamTypeMarker for ByteStream {
    type Controller<T: MaybeSend + 'static> = ReadableByteStreamController;
}

// ----------- Source Traits -----------
/// Where a default stream's chunks come from.
///
/// The source is dropped without a call to [`cancel`](Self::cancel) when the reader and every
/// stream handle are gone, even if `start` or `pull` is still running. Put cleanup that must always
/// happen in `Drop`.
pub trait ReadableSource<T: MaybeSend + 'static>: MaybeSend + 'static {
    fn start(
        &mut self,
        #[allow(unused)] controller: &mut ReadableStreamDefaultController<T>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        async { Ok(()) }
    }

    /// Called when the stream wants more data. Optional (spec: a source with no `pull` gets a
    /// no-op pull algorithm) — implement it for the usual pull-driven source; omit it for a source
    /// that enqueues everything in `start()` or pushes via a captured controller.
    fn pull(
        &mut self,
        #[allow(unused)] controller: &mut ReadableStreamDefaultController<T>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        async { Ok(()) }
    }

    /// Called when the consumer cancels the stream. A `start` or `pull` still in flight is dropped
    /// first, at whatever `.await` it had reached.
    fn cancel(
        &mut self,
        #[allow(unused)] reason: Option<String>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        async { Ok(()) }
    }
}

// ----------- Stream Commands -----------
enum StreamCommand<T> {
    Read {
        completion: oneshot::Sender<StreamResult<Option<T>>>,
    },
    Cancel {
        reason: Option<String>,
        completion: oneshot::Sender<StreamResult<()>>,
    },
}

// ----------- Main ReadableStream with Typestate -----------
pub struct ReadableStream<T: MaybeSend + 'static, Source, StreamType, LockState = Unlocked>
where
    StreamType: StreamTypeMarker,
{
    command_tx: UnboundedSender<StreamCommand<T>>,
    queue_total_size: SharedPtr<AtomicUsize>,
    high_water_mark: SharedPtr<AtomicUsize>,
    closed: SharedPtr<AtomicBool>,
    errored: SharedPtr<AtomicBool>,
    locked: SharedPtr<AtomicBool>,
    stored_error: SharedPtr<RwLock<Option<StreamError>>>,
    /// Set once at construction. The controllers compute the current value.
    desired_size: SharedPtr<AtomicIsize>,
    pub(crate) controller: SharedPtr<StreamType::Controller<T>>,
    pub(crate) byte_state: Option<SharedPtr<dyn ByteStreamStateInterface>>,
    /// Pending receiver for in-flight poll_next read (used by futures::Stream impl)
    poll_read_rx: Option<oneshot::Receiver<StreamResult<Option<T>>>>,
    #[allow(clippy::type_complexity)]
    _phantom: PhantomData<fn() -> (T, Source, StreamType, LockState)>,
}

impl<T: MaybeSend + 'static, Source> ReadableStream<T, Source, DefaultStream, Unlocked> {
    pub fn locked(&self) -> bool {
        self.locked.load(Ordering::Acquire)
    }
}

impl<T: MaybeSend + 'static, Source, S> ReadableStream<T, Source, S, Unlocked>
where
    S: StreamTypeMarker,
{
    pub async fn cancel(&self, reason: Option<String>) -> StreamResult<()> {
        // Per WHATWG Streams spec §3.3.3 step 1.
        if self.locked.load(Ordering::Acquire) {
            return Err(StreamError::from("Cannot cancel a locked ReadableStream"));
        }
        let (tx, rx) = oneshot::channel();
        self.command_tx
            .unbounded_send(StreamCommand::Cancel {
                reason,
                completion: tx,
            })
            .map_err(|_| StreamError::TaskDropped)?;
        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }
}

// ----------- Generic Constructor -----------
impl<T: MaybeSend + 'static, Source: ReadableSource<T>>
    ReadableStream<T, Source, DefaultStream, Unlocked>
{
    pub(crate) fn new_inner(
        source: Source,
        strategy: crate::platform::BoxedStrategy<T>,
    ) -> (Self, impl Future<Output = ()>) {
        let (command_tx, command_rx) = unbounded();
        let (ctrl_tx, ctrl_rx) = unbounded();
        let queue_total_size = SharedPtr::new(AtomicUsize::new(0));
        let closed = SharedPtr::new(AtomicBool::new(false));
        let errored = SharedPtr::new(AtomicBool::new(false));
        let locked = SharedPtr::new(AtomicBool::new(false));
        let stored_error = SharedPtr::new(RwLock::new(None));

        let high_water_mark = SharedPtr::new(AtomicUsize::new(strategy.high_water_mark()));
        let desired_size = SharedPtr::new(AtomicIsize::new(strategy.high_water_mark() as isize));

        let shared = SharedPtr::new(SharedState::new(
            strategy,
            SharedPtr::clone(&high_water_mark),
            SharedPtr::clone(&queue_total_size),
            SharedPtr::clone(&closed),
            SharedPtr::clone(&errored),
            SharedPtr::clone(&stored_error),
        ));
        let controller = ReadableStreamDefaultController::new(ctrl_tx, shared);
        let task = ReadableStreamTask::new(source, command_rx, ctrl_rx, controller.clone());

        let stream = Self {
            command_tx,
            queue_total_size,
            high_water_mark,
            desired_size,
            closed,
            errored,
            locked,
            stored_error,
            controller: controller.into(),
            byte_state: None,
            poll_read_rx: None,
            _phantom: PhantomData,
        };

        (stream, Box::pin(task.run()))
    }
}

// ----------- Additional reader methods for generic streams -----------
impl<T: MaybeSend + 'static, Source, StreamType> ReadableStream<T, Source, StreamType, Unlocked>
where
    StreamType: StreamTypeMarker,
{
    #[allow(clippy::type_complexity)]
    pub fn get_reader(
        &self,
    ) -> Result<
        (
            ReadableStream<T, Source, StreamType, Locked>,
            ReadableStreamDefaultReader<T, Source, StreamType, Locked>,
        ),
        StreamError,
    > {
        if self
            .locked
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("Stream already locked".into());
        }

        let locked_stream = ReadableStream {
            command_tx: self.command_tx.clone(),
            queue_total_size: SharedPtr::clone(&self.queue_total_size),
            high_water_mark: SharedPtr::clone(&self.high_water_mark),
            desired_size: SharedPtr::clone(&self.desired_size),
            closed: SharedPtr::clone(&self.closed),
            errored: SharedPtr::clone(&self.errored),
            locked: SharedPtr::clone(&self.locked),
            stored_error: SharedPtr::clone(&self.stored_error),
            controller: self.controller.clone(),
            byte_state: self.byte_state.clone(),
            poll_read_rx: None,
            _phantom: PhantomData,
        };

        let reader = ReadableStreamDefaultReader::new(ReadableStream {
            command_tx: self.command_tx.clone(),
            queue_total_size: self.queue_total_size.clone(),
            high_water_mark: self.high_water_mark.clone(),
            desired_size: self.desired_size.clone(),
            closed: self.closed.clone(),
            errored: self.errored.clone(),
            locked: self.locked.clone(),
            stored_error: self.stored_error.clone(),
            controller: self.controller.clone(),
            byte_state: self.byte_state.clone(),
            poll_read_rx: None,
            _phantom: PhantomData,
        });

        Ok((locked_stream, reader))
    }
}

// ----------- Stream Trait Implementation  -----------
impl<T: MaybeSend + 'static, Source, StreamType, LockState> Stream
    for ReadableStream<T, Source, StreamType, LockState>
where
    StreamType: StreamTypeMarker,
{
    type Item = StreamResult<T>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Safe: ReadableStream is Unpin (all fields are Unpin), so we can get &mut Self
        let this = self.get_mut();

        // If we have an in-flight read, poll it
        if let Some(rx) = this.poll_read_rx.as_mut() {
            match Pin::new(rx).poll(cx) {
                Poll::Ready(Ok(Ok(Some(chunk)))) => {
                    this.poll_read_rx = None;
                    return Poll::Ready(Some(Ok(chunk)));
                }
                Poll::Ready(Ok(Ok(None))) => {
                    this.poll_read_rx = None;
                    return Poll::Ready(None); // stream closed
                }
                Poll::Ready(Ok(Err(e))) => {
                    this.poll_read_rx = None;
                    return Poll::Ready(Some(Err(e)));
                }
                Poll::Ready(Err(_)) => {
                    this.poll_read_rx = None;
                    return Poll::Ready(Some(Err(StreamError::TaskDropped)));
                }
                Poll::Pending => return Poll::Pending,
            }
        }

        // No in-flight read — send a Read command
        let (tx, rx) = oneshot::channel();
        if this
            .command_tx
            .unbounded_send(StreamCommand::Read { completion: tx })
            .is_err()
        {
            return Poll::Ready(Some(Err(StreamError::TaskDropped)));
        }

        // Store the receiver and poll it immediately
        this.poll_read_rx = Some(rx);
        match Pin::new(this.poll_read_rx.as_mut().unwrap()).poll(cx) {
            Poll::Ready(Ok(Ok(Some(chunk)))) => {
                this.poll_read_rx = None;
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Ok(Ok(None))) => {
                this.poll_read_rx = None;
                Poll::Ready(None)
            }
            Poll::Ready(Ok(Err(e))) => {
                this.poll_read_rx = None;
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(Err(_)) => {
                this.poll_read_rx = None;
                Poll::Ready(Some(Err(StreamError::TaskDropped)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

// Gated to byte streams: only they carry a byte_state to read from. The chunk type T
// is irrelevant here — AsyncRead fills the caller's buffer, it never constructs a chunk.
impl<T: MaybeSend + 'static, Source, LockState> AsyncRead
    for ReadableStream<T, Source, ByteStream, LockState>
where
    Source: ReadableByteSource,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<IoResult<usize>> {
        match self.byte_state.as_ref().unwrap().poll_read_into(cx, buf) {
            Poll::Ready(Ok(bytes)) => Poll::Ready(Ok(bytes)),
            Poll::Ready(Err(stream_err)) => {
                Poll::Ready(Err(std::io::Error::other(stream_err.to_string())))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

// ----------- Example Source Implementations  -----------
pub struct IteratorSource<I: MaybeSend + 'static> {
    iter: I,
}

impl<I: MaybeSend + 'static, T: MaybeSend + 'static> ReadableSource<T> for IteratorSource<I>
where
    I: Iterator<Item = T> + MaybeSend + 'static,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<T>,
    ) -> StreamResult<()> {
        if let Some(item) = self.iter.next() {
            controller.enqueue(item)?;
        } else {
            controller.close()?;
        }
        Ok(())
    }
}

pub struct AsyncStreamSource<S: MaybeSend + 'static> {
    stream: S,
}

impl<S: MaybeSend + 'static, T: MaybeSend + 'static> ReadableSource<T> for AsyncStreamSource<S>
where
    S: Stream<Item = T> + Unpin + MaybeSend + 'static,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<T>,
    ) -> StreamResult<()> {
        if let Some(item) = self.stream.next().await {
            controller.enqueue(item)?;
        } else {
            controller.close()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod builder_tests;
#[cfg(test)]
mod pipe_through_tests;
#[cfg(test)]
mod pipe_to_tests;
#[cfg(test)]
mod tee_tests;
#[cfg(test)]
mod tests;
