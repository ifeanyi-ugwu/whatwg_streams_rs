use super::{
    ReadableStream, ReadableStreamDefaultController, StreamCommand, StreamError, StreamTypeMarker,
};
use crate::platform::MaybeSend;
use crate::streams::Unlocked;
use crate::streams::shared::StreamResult;
use futures::{channel::oneshot, future::poll_fn};
use std::{future::Future, marker::PhantomData, sync::atomic::Ordering, task::Poll};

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
            Some(controller) => poll_fn(|cx| controller.shared.poll_closed(cx)).await,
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
        poll_fn(|cx| match self.default_controller() {
            Some(controller) => controller.shared.poll_ready(cx),
            // A byte stream does not report readiness to its default reader.
            None => Poll::Pending,
        })
    }

    pub async fn read(&self) -> StreamResult<Option<T>> {
        let (tx, rx) = oneshot::channel();
        self.0
            .command_tx
            .unbounded_send(StreamCommand::Read { completion: tx })
            .map_err(|_| StreamError::TaskDropped)?;
        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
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
