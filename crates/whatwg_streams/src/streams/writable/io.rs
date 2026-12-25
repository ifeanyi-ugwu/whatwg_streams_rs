use super::{PendingFlush, StreamCommand, StreamState, WritableStream};
use crate::platform::MaybeSend;
use crate::streams::error::StreamError;
use crate::streams::shared::StreamResult;
use bytes::{Bytes, BytesMut};
use futures::channel::oneshot;
use futures::{AsyncWrite, FutureExt};
use std::io::{Error as IoError, ErrorKind};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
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
            match poll_completion(&mut flush.result, cx) {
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
            error.into_io_error(ErrorKind::BrokenPipe)
        }
        _ => error.into(),
    }
}

/// A chunk that can be made by copying bytes.
///
/// A [`WritableStream`] of such chunks is an [`AsyncWrite`], and makes one chunk of each write.
/// Implement it for a chunk type of your own to use a stream of them that way:
///
/// ```
/// use whatwg_streams::{Bytes, FromByteSlice};
///
/// struct Frame {
///     payload: Bytes,
/// }
///
/// impl FromByteSlice for Frame {
///     fn from_byte_slice(bytes: &[u8]) -> Self {
///         Self {
///             payload: Bytes::from_byte_slice(bytes),
///         }
///     }
/// }
/// ```
// A bound of `for<'a> From<&'a [u8]>` would leave out `Bytes`, which has only
// `From<&'static [u8]>`, because it takes such a slice without a copy.
pub trait FromByteSlice {
    /// `bytes` is never empty when the stream calls this.
    fn from_byte_slice(bytes: &[u8]) -> Self;
}

impl FromByteSlice for Vec<u8> {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

impl FromByteSlice for Box<[u8]> {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

impl FromByteSlice for Rc<[u8]> {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

impl FromByteSlice for Arc<[u8]> {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

impl FromByteSlice for Bytes {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        Self::copy_from_slice(bytes)
    }
}

impl FromByteSlice for BytesMut {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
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
