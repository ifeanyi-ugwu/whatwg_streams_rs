use super::{
    ByteStreamState, DefaultStream, ReadableStream, StreamCommand, StreamError, StreamTypeMarker,
    byte::ByteStreamHandle, controller::SharedState, handle::ReadableHandle,
};
use crate::platform::MaybeSend;
use crate::streams::byte_state::ByteRead;
use crate::streams::shared::{StreamResult, WakerSlot, debug_by_name};
use bytes::Bytes;
use futures::channel::{mpsc::UnboundedSender, oneshot};
use std::{
    future::Future,
    mem,
    pin::Pin,
    task::{Context, Poll},
};

/// A read in flight. Dropping it does not lose a chunk: one that has already reached this read goes
/// back to the front of the queue, and one that has not stays there.
pub(super) enum PendingRead<T> {
    /// Served by the task of a default stream.
    Default(TaskRead<T>),
    /// Served from the state of a byte stream, whose chunks the function converts.
    Byte(ByteRead, fn(Bytes) -> T),
}

impl<T> PendingRead<T> {
    /// `byte_state` is `None` for a default stream.
    pub(super) fn begin(
        command_tx: &UnboundedSender<StreamCommand<T>>,
        byte_state: Option<&ByteStreamHandle<T>>,
    ) -> StreamResult<Self> {
        match byte_state {
            Some(byte_state) => Ok(byte_state.begin_read()),
            None => TaskRead::begin(command_tx).map(Self::Default),
        }
    }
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

pub(super) struct TaskRead<T> {
    rx: oneshot::Receiver<StreamResult<Option<T>>>,
    command_tx: UnboundedSender<StreamCommand<T>>,
}

impl<T> TaskRead<T> {
    fn begin(command_tx: &UnboundedSender<StreamCommand<T>>) -> StreamResult<Self> {
        let (completion, rx) = oneshot::channel();
        command_tx
            .unbounded_send(StreamCommand::Read { completion })
            .map_err(|_| StreamError::TaskDropped)?;
        Ok(Self {
            rx,
            command_tx: command_tx.clone(),
        })
    }
}

impl<T> Future for TaskRead<T> {
    type Output = StreamResult<Option<T>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.rx)
            .poll(cx)
            .map(|result| result.unwrap_or(Err(StreamError::TaskDropped)))
    }
}

impl<T> Drop for TaskRead<T> {
    fn drop(&mut self) {
        // Closing first settles the race with a delivery: from here on the sender gets its chunk
        // back, unless the chunk is already in the channel.
        self.rx.close();
        if let Ok(Some(Ok(Some(chunk)))) = self.rx.try_recv() {
            let _ = self
                .command_tx
                .unbounded_send(StreamCommand::Unread { chunk });
        }
    }
}

// ----------- Waiting for a chunk -----------
pub(super) enum ReadyState<'a, T> {
    Default(&'a SharedState<T>),
    Byte(&'a ByteStreamState),
}

/// One `ready()`. The stream counts it as demand from when it first has to wait until it resolves
/// or is dropped.
pub(super) struct ReadyWait<'a, T> {
    state: ReadyState<'a, T>,
    waiter: WakerSlot,
    counted: bool,
}

impl<'a, T> ReadyWait<'a, T> {
    pub(super) fn new(state: ReadyState<'a, T>, waiter: WakerSlot) -> Self {
        Self {
            state,
            waiter,
            counted: false,
        }
    }

    pub(super) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<StreamResult<()>> {
        let result = match self.state {
            ReadyState::Default(state) => state.poll_ready(&self.waiter, cx),
            ReadyState::Byte(state) => state.poll_ready(&self.waiter, cx),
        };
        if result.is_ready() {
            self.stop();
        } else if !self.counted {
            self.counted = true;
            match self.state {
                ReadyState::Default(state) => state.start_ready_wait(),
                ReadyState::Byte(state) => state.start_ready_wait(),
            }
        }
        result
    }

    fn stop(&mut self) {
        if mem::take(&mut self.counted) {
            match self.state {
                ReadyState::Default(state) => state.stop_ready_wait(),
                ReadyState::Byte(state) => state.stop_ready_wait(),
            }
        }
    }
}

impl<T> Drop for ReadyWait<'_, T> {
    fn drop(&mut self) {
        self.stop();
    }
}

// ----------- Default Reader -----------
/// The one reader of a [`ReadableStream`], which it holds until
/// [`release_lock`](Self::release_lock). Dropping the reader drops the stream with it.
///
/// Its methods take `&self`, so tasks that read from the same stream can share it in an `Arc` or an
/// `Rc`.
pub struct ReadableStreamDefaultReader<T: MaybeSend + 'static, K: StreamTypeMarker = DefaultStream>(
    pub(super) ReadableHandle<T, K>,
);

debug_by_name!([T: MaybeSend + 'static, K: StreamTypeMarker] ReadableStreamDefaultReader<T, K>);

impl<T: MaybeSend + 'static, K: StreamTypeMarker> ReadableStreamDefaultReader<T, K> {
    pub(super) fn new(handle: ReadableHandle<T, K>) -> Self {
        Self(handle)
    }

    /// Waits until the stream has closed and its queue is empty, or returns the error that ended it.
    pub async fn closed(&self) -> StreamResult<()> {
        self.0.closed().await
    }

    /// Cancels the stream, as [`ReadableStream::cancel`] does. A read that is waiting returns `None`.
    pub async fn cancel(&self, reason: Option<StreamError>) -> StreamResult<()> {
        self.0.cancel(reason).await
    }

    /// Resolves when the next [`read()`](Self::read) would return immediately: a chunk is queued,
    /// or the stream has closed. Returns the error if the stream has failed.
    ///
    /// Takes no chunk, so it can wait for data without committing to a read.
    ///
    /// While nothing is queued, waiting here asks the source for a chunk as a `read()` does, even at
    /// a high-water mark of 0. A source that has nothing to give is asked once per call. The request
    /// ends when the future resolves or is dropped, but a chunk already on its way still arrives and
    /// stays queued. The WHATWG spec has no such method.
    pub fn ready(&self) -> impl Future<Output = StreamResult<()>> + '_ {
        self.0.ready()
    }

    /// Takes the next chunk, or `None` once the stream has closed and its queue is empty.
    ///
    /// Dropping the future before it resolves loses nothing, so it can be raced in a `select!` or
    /// wrapped in a timeout: the next `read()` gets the chunk. With several reads in flight, a chunk
    /// returned this way can arrive after a later one. If the stream has closed in the meantime, the
    /// next `read()` still gets the chunk, even when another read in flight has already returned
    /// `None`. [`cancel()`](Self::cancel) discards it.
    pub async fn read(&self) -> StreamResult<Option<T>> {
        self.0.read().await
    }

    /// Gives the stream back, for another reader, a pipe or a tee.
    pub fn release_lock(self) -> ReadableStream<T, K> {
        ReadableStream::from_handle(self.0)
    }
}
