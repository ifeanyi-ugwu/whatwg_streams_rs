mod builder;
mod byte;
mod controller;
mod handle;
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
    byte_state::ByteStreamState,
    error::StreamError,
    transform::{TransformReadableSource, TransformStream},
    writable::{WritableSink, WritableStream},
};

use self::{
    controller::SharedState, handle::ReadableHandle, reader::PendingRead, task::ReadableStreamTask,
};
use super::shared::StreamResult;
use crate::platform::{MaybeSend, MaybeSync, SharedPtr};
use futures::{
    channel::{mpsc::unbounded, oneshot},
    io::AsyncRead,
    stream::{Stream, StreamExt},
};
use std::{
    future::Future,
    io::Result as IoResult,
    pin::Pin,
    task::{Context, Poll, ready},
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

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::DefaultStream {}
    impl Sealed for super::ByteStream {}
}

// ----------- Stream Type Marker Trait -----------
/// The kind of a [`ReadableStream`]: [`DefaultStream`] or [`ByteStream`]. No other type can
/// implement it.
pub trait StreamTypeMarker: sealed::Sealed + MaybeSend + 'static {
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
/// The source is dropped without a call to [`cancel`](Self::cancel) when the stream, or the reader it
/// became, is dropped, even if `start` or `pull` is still running. Put cleanup that must always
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
    ///
    /// A pipe whose destination failed cancels with the destination's error, which
    /// [`StreamError::downcast_ref`] returns with its own type.
    fn cancel(
        &mut self,
        #[allow(unused)] reason: Option<StreamError>,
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
        reason: Option<StreamError>,
        completion: oneshot::Sender<StreamResult<()>>,
    },
    /// A chunk whose read was dropped after the chunk had reached it, or that a pipe could not
    /// write.
    Unread { chunk: T },
}

/// What a stream that is polled directly, not through a reader, has under way.
struct PollRead<T> {
    /// The read that `poll_next`, or a byte stream's `poll_read`, has in flight.
    in_flight: Option<PendingRead<T>>,
    /// `poll_next` has returned the stream's error, and returns `None` from then on.
    iteration_failed: bool,
}

impl<T> Default for PollRead<T> {
    fn default() -> Self {
        Self {
            in_flight: None,
            iteration_failed: false,
        }
    }
}

// ----------- Main ReadableStream -----------
/// A stream of chunks coming from a [`ReadableSource`] or a [`ReadableByteSource`]. A task, which the
/// builder spawns, drives the source.
///
/// # Reading
///
/// There is one handle to a stream at a time, so no two parts of a program can take each other's
/// chunks:
///
/// - [`get_reader`](Self::get_reader) turns the stream into its reader, and
///   [`release_lock`](ReadableStreamDefaultReader::release_lock) turns that back into the stream.
/// - [`pipe_to`](Self::pipe_to) borrows the stream for as long as the pipe runs.
/// - [`tee`](Self::tee) and [`pipe_through`](Self::pipe_through) take the stream for good.
///
/// The stream also implements [`Stream`], and [`AsyncRead`] if it is a byte stream.
pub struct ReadableStream<T: MaybeSend + 'static, K: StreamTypeMarker = DefaultStream> {
    handle: ReadableHandle<T, K>,
    poll_read: PollRead<T>,
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> ReadableStream<T, K> {
    fn from_handle(handle: ReadableHandle<T, K>) -> Self {
        Self {
            handle,
            poll_read: PollRead::default(),
        }
    }

    /// Gives up the read that a dropped `next()` left behind, which would otherwise take the first
    /// chunk from whoever reads next.
    fn into_handle(self) -> ReadableHandle<T, K> {
        self.handle
    }

    pub async fn cancel(&self, reason: Option<StreamError>) -> StreamResult<()> {
        self.handle.cancel(reason).await
    }

    /// Turns the stream into its reader.
    /// [`release_lock`](ReadableStreamDefaultReader::release_lock) gives the stream back:
    ///
    /// ```
    /// # use whatwg_streams::ReadableStream;
    /// fn read_twice(stream: ReadableStream<u32>) {
    ///     let first = stream.get_reader();
    ///     let stream = first.release_lock();
    ///     let second = stream.get_reader();
    /// }
    /// ```
    ///
    /// A second reader beside the first does not compile:
    ///
    /// ```compile_fail,E0382
    /// # use whatwg_streams::ReadableStream;
    /// fn read_twice(stream: ReadableStream<u32>) {
    ///     let first = stream.get_reader();
    ///     let second = stream.get_reader();
    /// }
    /// ```
    pub fn get_reader(self) -> ReadableStreamDefaultReader<T, K> {
        ReadableStreamDefaultReader::new(self.into_handle())
    }
}

impl<T: MaybeSend + 'static> ReadableStream<T> {
    pub(crate) fn new_inner<Source: ReadableSource<T>>(
        source: Source,
        strategy: crate::platform::BoxedStrategy<T>,
    ) -> (Self, impl Future<Output = ()>) {
        let (command_tx, command_rx) = unbounded();
        let shared = SharedPtr::new(SharedState::new(strategy));
        let controller = ReadableStreamDefaultController::new(shared);
        let task = ReadableStreamTask::new(source, command_rx, controller.clone());

        let stream = Self::from_handle(ReadableHandle {
            command_tx,
            controller: controller.into(),
            byte_state: None,
        });

        (stream, Box::pin(task.run()))
    }

    pub(crate) fn controller(&self) -> &SharedPtr<ReadableStreamDefaultController<T>> {
        &self.handle.controller
    }
}

// ----------- Stream Trait Implementation  -----------
/// Iterates over the chunks. An error is the last item: `next()` returns it once and then `None`.
///
/// The stream itself stays errored, and the reads of a reader taken afterwards return the error.
impl<T: MaybeSend + 'static, K: StreamTypeMarker> Stream for ReadableStream<T, K> {
    type Item = StreamResult<T>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Safe: ReadableStream is Unpin (all fields are Unpin), so we can get &mut Self
        let this = self.get_mut();

        let poll_read = &mut this.poll_read;
        if poll_read.iteration_failed {
            return Poll::Ready(None);
        }
        let in_flight = &mut poll_read.in_flight;
        let read = match in_flight {
            Some(read) => Ok(read),
            None => this.handle.begin_read().map(|read| in_flight.insert(read)),
        };
        let result = match read {
            Ok(read) => ready!(Pin::new(read).poll(cx)),
            Err(err) => Err(err),
        };
        *in_flight = None;
        poll_read.iteration_failed = result.is_err();
        Poll::Ready(result.transpose())
    }
}

// Gated to byte streams: only they carry a byte_state to read from. The chunk type T
// is irrelevant here — AsyncRead fills the caller's buffer, it never constructs a chunk.
impl<T: MaybeSend + 'static> AsyncRead for ReadableStream<T, ByteStream> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<IoResult<usize>> {
        let this = self.get_mut();
        // The read outlives a caller that gives up, as `poll_next`'s does. Whichever of the two is
        // called next carries on with it.
        let in_flight = &mut this.poll_read.in_flight;
        let read = match in_flight {
            Some(read) => read,
            None => in_flight.insert(this.handle.begin_read()?),
        };
        let PendingRead::Byte(read, _) = read else {
            unreachable!("a byte stream is read from its state");
        };
        let result = ready!(read.poll_read_into(cx, buf));
        *in_flight = None;
        Poll::Ready(result.map_err(Into::into))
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
        let Some(item) = self.iter.next() else {
            return controller.close();
        };
        controller.enqueue(item)?;
        // Closing now, if the iterator can tell, spares the reader another read to find the end.
        // Calling `next()` to find out could block, with this item still undelivered.
        if self.iter.size_hint().1 == Some(0) {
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
