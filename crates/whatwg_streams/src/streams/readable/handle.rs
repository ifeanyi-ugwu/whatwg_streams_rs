use super::super::platform::{MaybeSend, SharedPtr};
use super::super::shared::StreamResult;
use super::{
    ByteStreamState, ReadableStreamDefaultController, StreamCommand, StreamError, StreamTypeMarker,
    byte::ByteStreamHandle,
    reader::{PendingRead, ReadyState, ReadyWait},
};
use futures::{
    channel::{mpsc::UnboundedSender, oneshot},
    future::poll_fn,
};
use std::future::Future;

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

    pub(super) fn byte_stream(&self) -> &SharedPtr<ByteStreamState> {
        let handle = self.byte_state.as_ref();
        handle
            .expect("a byte stream is built with its state")
            .state()
    }

    pub(super) async fn closed(&self) -> StreamResult<()> {
        match self.default_controller() {
            Some(controller) => controller.shared.closed().await,
            None => self.byte_stream().closed().await,
        }
    }

    pub(super) async fn cancel(&self, reason: Option<StreamError>) -> StreamResult<()> {
        let (completion, result) = oneshot::channel();
        self.command_tx
            .unbounded_send(StreamCommand::Cancel { reason, completion })
            .map_err(|_| StreamError::TaskDropped)?;
        result.await.unwrap_or(Err(StreamError::TaskDropped))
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
        PendingRead::begin(&self.command_tx, self.byte_state.as_ref())
    }

    pub(super) async fn read(&self) -> StreamResult<Option<T>> {
        self.begin_read()?.await
    }

    /// Puts the chunk that was read last back in front of the others. For the pipe, which is alone
    /// in reading and reads one chunk at a time.
    pub(super) fn unread(&self, chunk: T) {
        match &self.byte_state {
            Some(byte_state) => byte_state.unread(chunk),
            None => {
                let _task_gone = self
                    .command_tx
                    .unbounded_send(StreamCommand::Unread { chunk });
            }
        }
    }
}
