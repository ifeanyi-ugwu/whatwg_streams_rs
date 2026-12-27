use super::super::byte_state::ByteRead;
use super::super::platform::{MaybeSend, SharedPtr};
use super::super::shared::{Release, StreamResult};
use super::{
    ByteStreamState, CancelRequest, ReadableStreamDefaultController, StreamCommand, StreamError,
    StreamTypeMarker,
    byte::ByteStreamHandle,
    controller::SharedState,
    reader::{PendingRead, ReadyState, ReadyWait, TaskRead},
};
use bytes::Bytes;
use futures::{
    channel::{mpsc::UnboundedSender, oneshot},
    future::{Either, poll_fn},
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

    /// A byte stream's bytes, as its chunk type.
    pub(super) fn byte_chunk(&self, bytes: Bytes) -> T {
        self.byte_handle().chunk(bytes)
    }

    pub(super) fn closed(&self) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        match self.default_controller() {
            Some(controller) => Either::Left(controller.shared.closed()),
            None => Either::Right(self.byte_stream().closed()),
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

    pub(super) fn ready(&self) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        let mut wait = match self.default_controller() {
            Some(controller) => ReadyWait::new(
                ReadyState::Default(controller.shared.clone()),
                controller.shared.ready_waiter(),
            ),
            None => {
                let state = self.byte_stream();
                ReadyWait::new(ReadyState::Byte(state.clone()), state.ready_waiter())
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

    /// Fails the reads that still wait and, unless the stream has ended, the waits of their reader.
    fn release_reads(&self, reader: &Release) {
        match &self.byte_state {
            Some(byte_state) => byte_state.state().release_reads(reader),
            None => {
                let after = self.default_shared().posted();
                let reader = reader.clone();
                let _task_gone = self
                    .command_tx
                    .unbounded_send(StreamCommand::ReleaseReads { after, reader });
            }
        }
    }
}

/// The handle of a stream that has a reader. Without the reader no read goes on, however it goes.
pub(super) struct LockedHandle<T: MaybeSend + 'static, K: StreamTypeMarker> {
    handle: Option<ReadableHandle<T, K>>,
    gone: Release,
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> LockedHandle<T, K> {
    pub(super) fn new(handle: ReadableHandle<T, K>) -> Self {
        Self {
            handle: Some(handle),
            gone: Release::default(),
        }
    }

    pub(super) fn closed(&self) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        self.gone.or_else(ReadableHandle::closed(self))
    }

    pub(super) fn ready(&self) -> impl Future<Output = StreamResult<()>> + use<T, K> {
        self.gone.or_else(ReadableHandle::ready(self))
    }

    pub(super) fn release(mut self) -> ReadableHandle<T, K> {
        self.release_reads(&self.gone);
        let handle = self.handle.take();
        handle.expect("taken only here, along with self")
    }
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> Deref for LockedHandle<T, K> {
    type Target = ReadableHandle<T, K>;

    fn deref(&self) -> &Self::Target {
        let handle = self.handle.as_ref();
        handle.expect("taken only along with self")
    }
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> Drop for LockedHandle<T, K> {
    fn drop(&mut self) {
        if let Some(handle) = &self.handle {
            handle.release_reads(&self.gone);
        }
    }
}
