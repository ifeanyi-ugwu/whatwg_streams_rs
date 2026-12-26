use super::super::byte_state::ByteRead;
use super::super::platform::{MaybeSend, SharedPtr};
use super::super::shared::StreamResult;
use super::{
    ByteStreamState, CancelRequest, ReadableStreamDefaultController, StreamCommand, StreamError,
    StreamTypeMarker,
    byte::ByteStreamHandle,
    controller::SharedState,
    reader::{PendingRead, ReadyState, ReadyWait, TaskRead},
};
use futures::{
    channel::{mpsc::UnboundedSender, oneshot},
    future::poll_fn,
};
use std::{future::Future, ops::Deref};

/// The link to a stream's task and state that a stream, its reader and a pipe all act through.
pub(super) struct ReadableHandle<T: MaybeSend + 'static, K: StreamTypeMarker> {
    pub(super) command_tx: UnboundedSender<StreamCommand<T>>,
    pub(super) controller: SharedPtr<K::Controller<T>>,
    /// Set for byte streams only.
    pub(super) byte_state: Option<ByteStreamHandle<T>>,
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> ReadableHandle<T, K> {
    fn default_controller(&self) -> Option<&ReadableStreamDefaultController<T>> {
        K::as_default_controller(&self.controller)
    }

    fn default_shared(&self) -> &SharedPtr<SharedState<T>> {
        let controller = self.default_controller();
        &controller.expect("only a byte stream has another").shared
    }

    fn byte_handle(&self) -> &ByteStreamHandle<T> {
        let handle = self.byte_state.as_ref();
        handle.expect("a byte stream is built with its state")
    }

    pub(super) fn byte_stream(&self) -> &SharedPtr<ByteStreamState> {
        self.byte_handle().state()
    }

    pub(super) async fn closed(&self) -> StreamResult<()> {
        match self.default_controller() {
            Some(controller) => controller.shared.closed().await,
            None => self.byte_stream().closed().await,
        }
    }

    /// Requests the cancel before it returns.
    pub(super) fn cancel(
        &self,
        reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        let (completion, result) = oneshot::channel();
        let request = CancelRequest { reason, completion };
        let requested = match self.default_controller() {
            Some(controller) => controller.shared.request_cancel(request),
            None => {
                let ended = self.byte_stream().cancel();
                self.command_tx
                    .unbounded_send(StreamCommand::CancelBytes { ended, request })
                    .map_err(|_| StreamError::TaskDropped)
            }
        };
        async move {
            requested?;
            result.await.unwrap_or(Err(StreamError::TaskDropped))
        }
    }

    pub(super) fn ready(&self) -> impl Future<Output = StreamResult<()>> + '_ {
        let mut wait = match self.default_controller() {
            Some(controller) => ReadyWait::new(
                ReadyState::Default(&controller.shared),
                controller.shared.ready_waiter(),
            ),
            None => {
                let state = self.byte_stream();
                ReadyWait::new(ReadyState::Byte(state), state.ready_waiter())
            }
        };
        poll_fn(move |cx| wait.poll(cx))
    }

    pub(super) fn begin_read(&self) -> StreamResult<PendingRead<T>> {
        if let Some(byte_state) = &self.byte_state {
            let read = ByteRead::chunk(byte_state.state().clone());
            return Ok(byte_state.pending(read));
        }
        TaskRead::begin(&self.command_tx, self.default_shared()).map(PendingRead::Default)
    }

    /// Reads when it is first polled. A pipe and a tee check first whether they still want a chunk, and a
    /// read that began anyway would ask the source for one.
    pub(super) async fn read(&self) -> StreamResult<Option<T>> {
        self.begin_read()?.await
    }

    /// As [`begin_read`](Self::begin_read), for up to `max` bytes of a byte stream.
    pub(super) fn begin_read_bytes(&self, max: usize) -> ByteRead {
        ByteRead::bytes(self.byte_stream().clone(), max)
    }

    /// The same read, in the form that `poll_next` can carry on with.
    pub(super) fn begin_poll_read(&self, max: usize) -> PendingRead<T> {
        self.byte_handle().pending(self.begin_read_bytes(max))
    }

    /// Puts the chunk that was read last back in front of the others. For the pipe, which is alone
    /// in reading and reads one chunk at a time.
    pub(super) fn unread(&self, chunk: T) {
        match &self.byte_state {
            Some(byte_state) => byte_state.unread(chunk),
            None => self.default_shared().unread(chunk, None),
        }
    }

    /// Fails the reads that still wait, as their reader is gone.
    fn release_reads(&self) {
        match &self.byte_state {
            Some(byte_state) => byte_state.state().release_reads(),
            None => {
                let after = self.default_shared().posted();
                let _task_gone = self
                    .command_tx
                    .unbounded_send(StreamCommand::ReleaseReads { after });
            }
        }
    }
}

/// The handle of a stream that has a reader. Without the reader no read goes on, however it goes.
pub(super) struct LockedHandle<T: MaybeSend + 'static, K: StreamTypeMarker>(
    Option<ReadableHandle<T, K>>,
);

impl<T: MaybeSend + 'static, K: StreamTypeMarker> LockedHandle<T, K> {
    pub(super) fn new(handle: ReadableHandle<T, K>) -> Self {
        Self(Some(handle))
    }

    pub(super) fn release(mut self) -> ReadableHandle<T, K> {
        self.release_reads();
        self.0.take().expect("taken only here, along with self")
    }
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> Deref for LockedHandle<T, K> {
    type Target = ReadableHandle<T, K>;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("taken only along with self")
    }
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> Drop for LockedHandle<T, K> {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.release_reads();
        }
    }
}
