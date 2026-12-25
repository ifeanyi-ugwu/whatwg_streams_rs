use super::{
    ByteStreamHandle, ReadableStream, ReadableStreamDefaultController, StreamCommand, StreamError,
    StreamTypeMarker,
};
use crate::platform::MaybeSend;
use crate::streams::Unlocked;
use crate::streams::byte_state::ByteRead;
use crate::streams::shared::StreamResult;
use bytes::Bytes;
use futures::{
    channel::{mpsc::UnboundedSender, oneshot},
    future::poll_fn,
};
use std::{
    future::Future,
    marker::PhantomData,
    pin::Pin,
    sync::atomic::Ordering,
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

// ----------- Default Reader -----------
pub struct ReadableStreamDefaultReader<T: MaybeSend + 'static, Source, StreamType, LockState>(
    pub(super) ReadableStream<T, Source, StreamType, LockState>,
)
where
    StreamType: StreamTypeMarker;

impl<T: MaybeSend + 'static, Source, StreamType, LockState>
    ReadableStreamDefaultReader<T, Source, StreamType, LockState>
where
    StreamType: StreamTypeMarker,
{
    pub fn new(stream: ReadableStream<T, Source, StreamType, LockState>) -> Self {
        ReadableStreamDefaultReader(stream)
    }

    fn default_controller(&self) -> Option<&ReadableStreamDefaultController<T>> {
        StreamType::as_default_controller(&self.0.controller)
    }

    pub async fn closed(&self) -> StreamResult<()> {
        match self.default_controller() {
            Some(controller) => controller.shared.closed().await,
            None => self.0.byte_stream().closed().await,
        }
    }

    pub async fn cancel(&self, reason: Option<String>) -> StreamResult<()> {
        // Byte and default streams both route through their task's Cancel handler,
        // which applies the spec terminal-state rules and closes the stream.
        let (tx, rx) = oneshot::channel();
        self.0
            .command_tx
            .unbounded_send(StreamCommand::Cancel {
                reason,
                completion: tx,
            })
            .map_err(|_| StreamError::TaskDropped)?;
        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    /// Resolves when the next [`read()`](Self::read) would return immediately — i.e. the queue
    /// is non-empty, the stream is closed, or the stream is errored.
    ///
    /// Useful for back-pressure-aware producers that want to avoid building up an
    /// unbounded queue of inflight reads.
    pub fn ready(&self) -> impl Future<Output = StreamResult<()>> + '_ {
        let controller = self.default_controller();
        let waiter = match controller {
            Some(controller) => controller.shared.ready_waiter(),
            None => self.0.byte_stream().ready_waiter(),
        };
        poll_fn(move |cx| match controller {
            Some(controller) => controller.shared.poll_ready(&waiter, cx),
            None => self.0.byte_stream().poll_ready(&waiter, cx),
        })
    }

    /// Takes the next chunk, or `None` once the stream has closed and its queue is empty.
    ///
    /// Dropping the future before it resolves loses nothing, so it can be raced in a `select!` or
    /// wrapped in a timeout: the next `read()` gets the chunk. With several reads in flight, a chunk
    /// returned this way can arrive after a later one. If the stream has closed in the meantime, the
    /// next `read()` still gets the chunk, even when another read in flight has already returned
    /// `None`. [`cancel()`](Self::cancel) discards it.
    pub async fn read(&self) -> StreamResult<Option<T>> {
        PendingRead::begin(&self.0.command_tx, self.0.byte_state.as_ref())?.await
    }

    pub fn release_lock(self) -> ReadableStream<T, Source, StreamType, Unlocked> {
        self.0.locked.store(false, Ordering::Release);
        ReadableStream {
            command_tx: self.0.command_tx.clone(),
            queue_total_size: self.0.queue_total_size.clone(),
            high_water_mark: self.0.high_water_mark.clone(),
            closed: self.0.closed.clone(),
            errored: self.0.errored.clone(),
            locked: self.0.locked.clone(),
            stored_error: self.0.stored_error.clone(),
            controller: self.0.controller.clone(),
            byte_state: self.0.byte_state.clone(),
            poll_read_rx: None,
            _phantom: PhantomData,
        }
    }
}

impl<T: MaybeSend + 'static, Source, StreamType, LockState> Drop
    for ReadableStreamDefaultReader<T, Source, StreamType, LockState>
where
    StreamType: StreamTypeMarker,
{
    fn drop(&mut self) {
        self.0.locked.store(false, Ordering::Release);
    }
}
