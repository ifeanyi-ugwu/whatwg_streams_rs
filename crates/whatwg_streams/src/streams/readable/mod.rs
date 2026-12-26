mod builder;
mod byte;
mod controller;
mod handle;
mod pipe;
mod reader;
mod sources;
mod task;
mod tee;

pub use self::{
    builder::ReadableStreamBuilder,
    byte::{ByobRequest, ReadableByteStreamController, ReadableStreamBYOBReader},
    controller::ReadableStreamDefaultController,
    pipe::{PipeBuilder, StreamPipeOptions},
    reader::ReadableStreamDefaultReader,
    tee::{TeeBuilder, TeeCancelReasons},
};
use super::{
    byte_source_trait::ReadableByteSource, byte_state::ByteStreamState, error::StreamError,
    transform::TransformStream, writable::WritableStream,
};

use self::{
    controller::SharedState, handle::ReadableHandle, reader::PendingRead, task::ReadableStreamTask,
};
use super::platform::{BoxedStrategy, MaybeSend, MaybeSync, SharedPtr};
use super::shared::{Release, StreamResult, debug_by_name};
use crate::common::{ByteStream, DefaultStream};
use futures::{
    channel::{mpsc::unbounded, oneshot},
    io::AsyncRead,
    stream::Stream,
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

mod sealed {
    pub trait Sealed {}
    impl Sealed for crate::common::DefaultStream {}
    impl Sealed for crate::common::ByteStream {}
}

/// The kind of a [`ReadableStream`]: [`DefaultStream`] or [`ByteStream`]. No other type can
/// implement it.
pub trait StreamTypeMarker: sealed::Sealed + MaybeSend + 'static {
    /// What a source is given to put chunks into its stream.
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

/// Where a default stream's chunks come from.
///
/// The source is dropped without a call to [`cancel`](Self::cancel) when the stream, or the reader it
/// became, is dropped, even if `start` or `pull` is still running. Put cleanup that must always
/// happen in `Drop`.
///
/// Each method can be written as an `async fn`. The `MaybeSend` in the signatures means `Send` for the
/// streams at the root of the crate, whose futures must not hold an `Rc` across an `.await`. It asks for
/// nothing under `local`.
pub trait ReadableSource<T: MaybeSend + 'static>: MaybeSend + 'static {
    /// Called once, when the stream's task first runs. The stream is not pulled until this finishes, and
    /// fails if this does. To push chunks from outside [`pull`](Self::pull), keep a clone of the
    /// controller.
    fn start(
        &mut self,
        #[allow(unused)] controller: &mut ReadableStreamDefaultController<T>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        async { Ok(()) }
    }

    /// Called when the stream wants more data. Optional (spec: a source with no `pull` gets a
    /// no-op pull algorithm) — implement it for the usual pull-driven source; omit it for a source
    /// that enqueues everything in `start()` or pushes via a captured controller.
    ///
    /// A call that enqueues nothing is not repeated until another `read()` or `ready()` starts to wait
    /// or something is enqueued. A source that skips some of its input has to loop here until it has a
    /// chunk to enqueue or can close the stream. Otherwise the read that is waiting goes on waiting.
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

/// What the handles ask of the stream's task. Only a default stream's reads go through it.
enum StreamCommand<T> {
    Read {
        /// [`SharedState::posted`] when the read began.
        after: u64,
        completion: ReadCompletion<T>,
    },
    /// The reader is gone, and the reads it still had waiting go with it.
    ReleaseReads {
        /// [`SharedState::posted`] when it was released.
        after: u64,
        reader: Release,
    },
    /// For a byte stream, whose state has been cancelled already. That state says that the source is still
    /// to be told, so nothing goes wrong if the task runs before this comes.
    CancelBytes {
        /// The outcome, if the stream had ended before. The source is not told then.
        ended: Option<StreamResult<()>>,
        request: CancelRequest,
    },
}

/// A read of a default stream gets its chunk with the place that the chunk had among all of them.
type ReadCompletion<T> = oneshot::Sender<StreamResult<Option<(T, u64)>>>;

struct CancelRequest {
    reason: Option<StreamError>,
    completion: oneshot::Sender<StreamResult<()>>,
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
/// The stream also implements [`Stream`], and [`AsyncRead`] if it is a byte stream. With both `StreamExt` and
/// `AsyncReadExt` imported, `byte_stream.take(n)` does not compile (E0034), because both traits have a `take`.
/// `StreamExt::take(byte_stream, n)` says which one is meant. The same goes for `chain`.
pub struct ReadableStream<T: MaybeSend + 'static, K: StreamTypeMarker = DefaultStream> {
    handle: ReadableHandle<T, K>,
    poll_read: PollRead<T>,
}

debug_by_name!([T: MaybeSend + 'static, K: StreamTypeMarker] ReadableStream<T, K>);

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

    /// Tells the source to stop, and discards the chunks still queued. Returns what the source's
    /// [`cancel`](ReadableSource::cancel) returned.
    ///
    /// The source is not called if the stream has already ended: a closed stream returns `Ok` and a
    /// failed one its error.
    ///
    /// The cancel is requested by the call itself. Dropping the future does not take it back.
    pub fn cancel(
        &self,
        reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        self.handle.cancel(reason)
    }

    /// Turns the stream into its reader.
    /// [`release_lock`](ReadableStreamDefaultReader::release_lock) gives the stream back:
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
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
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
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
        strategy: BoxedStrategy<T>,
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
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.get_mut();
        // The read outlives a caller that gives up, as `poll_next`'s does. Whichever of the two is
        // called next carries on with it.
        let in_flight = &mut this.poll_read.in_flight;
        let read = match in_flight {
            Some(read) => read,
            None => in_flight.insert(this.handle.begin_poll_read(buf.len())),
        };
        let PendingRead::Byte(read, _) = read else {
            unreachable!("a byte stream is read from its state");
        };
        let result = ready!(read.poll_read_into(cx, buf));
        *in_flight = None;
        Poll::Ready(result.map_err(Into::into))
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
