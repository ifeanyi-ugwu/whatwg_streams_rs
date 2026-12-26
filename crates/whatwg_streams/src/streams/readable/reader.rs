use super::super::byte_state::ByteRead;
use super::super::platform::{MaybeSend, SharedPtr};
use super::super::shared::{StreamResult, WakerSlot, debug_by_name};
use super::{
    ByteStreamState, DefaultStream, ReadableStream, StreamCommand, StreamError, StreamTypeMarker,
    controller::SharedState,
    handle::{LockedHandle, ReadableHandle},
};
use bytes::Bytes;
use futures::channel::{mpsc::UnboundedSender, oneshot};
use std::{
    future::Future,
    mem,
    pin::Pin,
    task::{Context, Poll, ready},
};

/// A read in flight. Dropping it does not lose a chunk: one that has already reached this read goes
/// back to its place in the queue, and one that has not stays there.
pub(super) enum PendingRead<T> {
    /// Served by the task of a default stream.
    Default(TaskRead<T>),
    /// Served from the state of a byte stream, whose chunks the function converts.
    Byte(ByteRead, fn(Bytes) -> T),
}

impl<T> Future for PendingRead<T> {
    type Output = StreamResult<Option<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            Self::Default(read) => Pin::new(read).poll(cx),
            Self::Byte(read, into_chunk) => read
                .poll_read_chunk(cx)
                .map_ok(|bytes| bytes.map(*into_chunk)),
        }
    }
}

/// It does not keep the stream alive, which goes with its last handle.
pub(super) struct TaskRead<T> {
    rx: oneshot::Receiver<StreamResult<Option<(T, u64)>>>,
    shared: SharedPtr<SharedState<T>>,
}

impl<T> TaskRead<T> {
    pub(super) fn begin(
        command_tx: &UnboundedSender<StreamCommand<T>>,
        shared: &SharedPtr<SharedState<T>>,
    ) -> StreamResult<Self> {
        let (completion, rx) = oneshot::channel();
        let after = shared.posted();
        command_tx
            .unbounded_send(StreamCommand::Read { after, completion })
            .map_err(|_| StreamError::TaskDropped)?;
        Ok(Self {
            rx,
            shared: shared.clone(),
        })
    }
}

impl<T> Future for TaskRead<T> {
    type Output = StreamResult<Option<T>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = ready!(Pin::new(&mut self.rx).poll(cx));
        let read = result.unwrap_or(Err(StreamError::TaskDropped))?;
        Poll::Ready(Ok(read.map(|(chunk, _place)| chunk)))
    }
}

impl<T> Drop for TaskRead<T> {
    fn drop(&mut self) {
        // Closing first settles the race with a delivery: from here on the sender gets its chunk
        // back, unless the chunk is already in the channel.
        self.rx.close();
        if let Ok(Some(Ok(Some((chunk, place))))) = self.rx.try_recv() {
            self.shared.unread(chunk, Some(place));
        }
    }
}

pub(super) enum ReadyState<T> {
    Default(SharedPtr<SharedState<T>>),
    Byte(SharedPtr<ByteStreamState>),
}

/// One `ready()`. The stream counts it as demand from when it first has to wait until it resolves
/// or is dropped.
pub(super) struct ReadyWait<T> {
    state: ReadyState<T>,
    waiter: WakerSlot,
    counted: bool,
}

impl<T> ReadyWait<T> {
    pub(super) fn new(state: ReadyState<T>, waiter: WakerSlot) -> Self {
        Self {
            state,
            waiter,
            counted: false,
        }
    }

    pub(super) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<StreamResult<()>> {
        let result = match &self.state {
            ReadyState::Default(state) => state.poll_ready(&self.waiter, cx),
            ReadyState::Byte(state) => state.poll_ready(&self.waiter, cx),
        };
        if result.is_ready() {
            self.stop();
        } else if !self.counted {
            self.counted = true;
            match &self.state {
                ReadyState::Default(state) => state.start_ready_wait(),
                ReadyState::Byte(state) => state.start_ready_wait(),
            }
        }
        result
    }

    fn stop(&mut self) {
        if mem::take(&mut self.counted) {
            match &self.state {
                ReadyState::Default(state) => state.stop_ready_wait(),
                ReadyState::Byte(state) => state.stop_ready_wait(),
            }
        }
    }
}

impl<T> Drop for ReadyWait<T> {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The one reader of a [`ReadableStream`], which it holds until
/// [`release_lock`](Self::release_lock). Dropping the reader drops the stream with it.
///
/// Its methods take `&self`, so tasks that read from the same stream can share it in an `Arc` or an
/// `Rc`.
pub struct ReadableStreamDefaultReader<T: MaybeSend + 'static, K: StreamTypeMarker = DefaultStream>(
    pub(super) LockedHandle<T, K>,
);

debug_by_name!([T: MaybeSend + 'static, K: StreamTypeMarker] ReadableStreamDefaultReader<T, K>);

impl<T: MaybeSend + 'static, K: StreamTypeMarker> ReadableStreamDefaultReader<T, K> {
    pub(super) fn new(handle: ReadableHandle<T, K>) -> Self {
        Self(LockedHandle::new(handle))
    }

    /// Waits until the stream has closed and its queue is empty, or returns the error that ended it.
    ///
    /// The future does not borrow the reader. If the reader is released or dropped before the stream has
    /// ended, the future fails with [`StreamError::ReaderReleased`].
    pub fn closed(&self) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        self.0.closed()
    }

    /// Cancels the stream, as [`ReadableStream::cancel`] does. A read that is waiting returns `None`.
    pub fn cancel(
        &self,
        reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        self.0.cancel(reason)
    }

    /// Resolves when a chunk is queued or the stream has closed, which means that the next
    /// [`read()`](Self::read) does not wait for the source. That read can still be pending at its first
    /// poll. Returns the error if the stream has failed.
    ///
    /// Takes no chunk, so it can wait for data without committing to a read.
    ///
    /// While nothing is queued, waiting here asks the source for a chunk as a `read()` does, even at
    /// a high-water mark of 0. A source that has nothing to give is asked once per call. The request
    /// ends when the future resolves or is dropped, but a chunk already on its way still arrives and
    /// stays queued. The WHATWG spec has no such method.
    ///
    /// Like that of [`closed()`](Self::closed), the future does not borrow the reader, and fails if the
    /// reader goes first.
    pub fn ready(&self) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        self.0.ready()
    }

    /// Takes the next chunk, or `None` once the stream has closed and its queue is empty.
    ///
    /// The read takes its turn when this is called, and asks the source for a chunk if none is queued,
    /// even if the future is polled later or never. Reads get their chunks in the order of the calls.
    ///
    /// Dropping the future before it resolves loses nothing, so it can be raced in a `select!` or
    /// wrapped in a timeout: the next `read()` gets the chunk. With several reads in flight, a chunk
    /// returned this way can arrive after a later one that another read had already. If the stream
    /// has closed in the meantime, the next `read()` still gets the chunk, even when another read in
    /// flight has already returned `None`. [`cancel()`](Self::cancel) discards it.
    ///
    /// The future can be pending at first even if a chunk is queued, and polling it once is no test for
    /// one. A loop of reads lets other tasks run that way.
    ///
    /// The future does not borrow the reader. If the reader is released or dropped before there is a chunk
    /// for the read, the read fails with [`StreamError::ReaderReleased`].
    pub fn read(&self) -> impl Future<Output = StreamResult<Option<T>>> + use<T, K> {
        let read = self.0.begin_read();
        async move { read?.await }
    }

    /// Gives the stream back, for another reader, a pipe or a tee.
    ///
    /// A [`read()`](Self::read) that still waits for a chunk fails with [`StreamError::ReaderReleased`], and
    /// the chunk goes to whoever has the stream next. One that has its chunk returns it, or puts it back
    /// when it is dropped.
    pub fn release_lock(self) -> ReadableStream<T, K> {
        ReadableStream::from_handle(self.0.release())
    }
}
