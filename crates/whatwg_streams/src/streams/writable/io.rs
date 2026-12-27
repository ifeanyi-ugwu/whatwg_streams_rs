use super::super::error::StreamError;
use super::super::platform::{self, MaybeSend};
use super::super::shared::StreamResult;
use super::{PendingFlush, Shared, StreamCommand, StreamState, WritableStream};
use crate::common::FromByteSlice;
use futures::channel::oneshot;
use futures::{AsyncWrite, FutureExt};
use std::io::{Error as IoError, ErrorKind};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

impl<T: MaybeSend + 'static> futures::Sink<T> for WritableStream<T> {
    type Error = StreamError;
    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.handle.shared.poll_accepting(&self.ready_waiter, cx)
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        // `poll_ready` answered for a moment that has passed, and a writer may have filled the queue
        // since. Its promise still holds: a full queue does not reject the item.
        Ok(self.handle.submit_write(item, None)?)
    }

    /// Finishes once every write accepted by the stream has reached the sink, those made through a
    /// writer included.
    ///
    /// A flush whose future was dropped is picked up by the next one, which cannot tell which
    /// writes came in between. It therefore flushes again if any did.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if let Some(error) = self.handle.shared.state().error() {
            return Poll::Ready(Err(error.clone()));
        }
        loop {
            let mut flush = match self.as_mut().project().flush_receiver.take() {
                Some(flush) => flush,
                None => {
                    let accepted = self.handle.shared.requests.accepted();
                    let (completion, result) = oneshot::channel();
                    self.handle
                        .send_command(StreamCommand::Flush { completion })?;
                    PendingFlush { result, accepted }
                }
            };
            match poll_completion(&self.handle.shared, &mut flush.result, cx) {
                Poll::Pending => {
                    *self.project().flush_receiver = Some(flush);
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) if flush.accepted != self.handle.shared.requests.accepted() => {
                }
                Poll::Ready(result) => return Poll::Ready(result),
            }
        }
    }

    /// Resolves at once if the stream is already closed. Fails if it is closing because of an
    /// earlier call to its own `close()`.
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.handle.shared.state() {
            StreamState::Closed => return Poll::Ready(Ok(())),
            StreamState::Errored(error) => return Poll::Ready(Err(error)),
            StreamState::Writable | StreamState::Erroring(_) => {}
        }
        let mut result = match self.as_mut().project().close_receiver.take() {
            Some(result) => result,
            None => self.handle.request_close()?,
        };
        let closed = poll_completion(&self.handle.shared, &mut result, cx);
        if closed.is_pending() {
            *self.project().close_receiver = Some(result);
        }
        closed
    }
}

fn poll_completion<T>(
    shared: &Shared<T>,
    completion: &mut oneshot::Receiver<StreamResult<()>>,
    cx: &mut Context<'_>,
) -> Poll<StreamResult<()>> {
    completion
        .poll_unpin(cx)
        .map(|result| result.unwrap_or_else(|_| Err(shared.error_without_task())))
}

fn io_error(error: StreamError) -> IoError {
    match error {
        StreamError::Closing
        | StreamError::Closed
        | StreamError::DestinationClosed
        | StreamError::TaskDropped => platform::io_error(ErrorKind::BrokenPipe, error),
        _ => error.into(),
    }
}

impl<T> AsyncWrite for WritableStream<T>
where
    T: FromByteSlice + MaybeSend + 'static,
{
    /// Takes the bytes as one chunk as soon as the queue has room, without waiting for the
    /// sink. If the sink then fails to write them, the next write, flush or close says so.
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, IoError>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        ready!(self.handle.shared.poll_accepting(&self.ready_waiter, cx)).map_err(io_error)?;
        self.handle
            .submit_write(T::from_byte_slice(buf), None)
            .map_err(|refused| io_error(refused.error))?;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        futures::Sink::poll_flush(self, cx).map_err(io_error)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        futures::Sink::poll_close(self, cx).map_err(io_error)
    }
}
