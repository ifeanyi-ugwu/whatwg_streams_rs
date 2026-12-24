use super::{StreamCommand, StreamState, WritableSink, WritableStream};
use crate::platform::MaybeSend;
use crate::streams::Unlocked;
use crate::streams::error::StreamError;
use crate::streams::shared::StreamResult;
use futures::channel::oneshot;
use futures::{AsyncWrite, FutureExt};
use std::io::{Error as IoError, ErrorKind};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

impl<T, SinkType> futures::Sink<T> for WritableStream<T, SinkType, Unlocked>
where
    T: MaybeSend + 'static,
    SinkType: WritableSink<T> + 'static,
{
    type Error = StreamError;
    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.shared.poll_accepting(&self.ready_waiter, cx)
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        // `poll_ready` answered for a moment that has passed, and another handle may have filled
        // the queue since. Its promise still holds: a full queue does not reject the item.
        self.submit_write(item, None)?;
        // A flush left unfinished does not cover this item, so the next one starts over.
        *self.project().flush_receiver = None;
        Ok(())
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if let StreamState::Errored(error) = self.shared.state() {
            return Poll::Ready(Err(error));
        }
        let mut result = match self.as_mut().project().flush_receiver.take() {
            Some(result) => result,
            None => {
                let (completion, result) = oneshot::channel();
                self.send_command(StreamCommand::Flush { completion })?;
                result
            }
        };
        let flushed = poll_completion(&mut result, cx);
        if flushed.is_pending() {
            *self.project().flush_receiver = Some(result);
        }
        flushed
    }

    /// Resolves at once if the stream is already closed. Fails if it is closing because of an
    /// earlier call to its own `close()`.
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.shared.state() {
            StreamState::Closed => return Poll::Ready(Ok(())),
            StreamState::Errored(error) => return Poll::Ready(Err(error)),
            StreamState::Writable => {}
        }
        let mut result = match self.as_mut().project().close_receiver.take() {
            Some(result) => result,
            None => self.start_close()?,
        };
        let closed = poll_completion(&mut result, cx);
        if closed.is_pending() {
            *self.project().close_receiver = Some(result);
        }
        closed
    }
}

fn poll_completion(
    completion: &mut oneshot::Receiver<StreamResult<()>>,
    cx: &mut Context<'_>,
) -> Poll<StreamResult<()>> {
    completion
        .poll_unpin(cx)
        .map(|result| result.unwrap_or(Err(StreamError::TaskDropped)))
}

fn io_error(error: StreamError) -> IoError {
    match error {
        StreamError::Closing | StreamError::Closed | StreamError::TaskDropped => {
            IoError::new(ErrorKind::BrokenPipe, error.to_string())
        }
        _ => error.into(),
    }
}

impl<T, Sink> AsyncWrite for WritableStream<T, Sink, Unlocked>
where
    T: for<'a> From<&'a [u8]> + MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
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
        ready!(self.shared.poll_accepting(&self.ready_waiter, cx)).map_err(io_error)?;
        self.submit_write(T::from(buf), None).map_err(io_error)?;
        // A flush left unfinished does not cover these bytes, so the next one starts over.
        *self.project().flush_receiver = None;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        futures::Sink::poll_flush(self, cx).map_err(io_error)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        futures::Sink::poll_close(self, cx).map_err(io_error)
    }
}
