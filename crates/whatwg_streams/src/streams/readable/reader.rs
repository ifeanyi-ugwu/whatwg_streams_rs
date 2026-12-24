use super::{
    ReadableStream, ReadableStreamDefaultController, StreamCommand, StreamError, StreamTypeMarker,
};
use crate::platform::MaybeSend;
use crate::streams::Unlocked;
use crate::streams::shared::StreamResult;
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
pub(super) struct PendingRead<T> {
    rx: oneshot::Receiver<StreamResult<Option<T>>>,
    command_tx: UnboundedSender<StreamCommand<T>>,
}

impl<T> PendingRead<T> {
    pub(super) fn begin(command_tx: &UnboundedSender<StreamCommand<T>>) -> StreamResult<Self> {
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

impl<T> Future for PendingRead<T> {
    type Output = StreamResult<Option<T>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.rx)
            .poll(cx)
            .map(|result| result.unwrap_or(Err(StreamError::TaskDropped)))
    }
}

impl<T> Drop for PendingRead<T> {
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
            None => self.0.byte_state.as_ref().unwrap().closed().await,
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
        let waiting = self
            .default_controller()
            .map(|controller| (controller, controller.shared.ready_waiter()));
        poll_fn(move |cx| match &waiting {
            Some((controller, waiter)) => controller.shared.poll_ready(waiter, cx),
            // A byte stream does not report readiness to its default reader.
            None => Poll::Pending,
        })
    }

    /// Takes the next chunk, or `None` once the stream has closed and its queue is empty.
    ///
    /// On a default stream, dropping the future before it resolves loses nothing, so it can be raced
    /// in a `select!` or wrapped in a timeout: the next `read()` gets the chunk. With several reads
    /// in flight, a chunk returned this way can arrive after a later one. If the stream has closed
    /// in the meantime, the next `read()` still gets the chunk, even when another read in flight has
    /// already returned `None`. [`cancel()`](Self::cancel) discards it.
    pub async fn read(&self) -> StreamResult<Option<T>> {
        PendingRead::begin(&self.0.command_tx)?.await
    }

    pub fn release_lock(self) -> ReadableStream<T, Source, StreamType, Unlocked> {
        self.0.locked.store(false, Ordering::Release);
        ReadableStream {
            command_tx: self.0.command_tx.clone(),
            queue_total_size: self.0.queue_total_size.clone(),
            high_water_mark: self.0.high_water_mark.clone(),
            desired_size: self.0.desired_size.clone(),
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
