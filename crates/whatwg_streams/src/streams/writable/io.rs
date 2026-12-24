use super::{StreamCommand, WritableSink, WritableStream};
use crate::platform::MaybeSend;
use crate::streams::Unlocked;
use crate::streams::error::StreamError;
use futures::AsyncWrite;
use futures::channel::oneshot;
use std::future::Future;
use std::io::{Error as IoError, ErrorKind};
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};

impl<T, SinkType> futures::Sink<T> for WritableStream<T, SinkType, Unlocked>
where
    T: MaybeSend + 'static,
    SinkType: WritableSink<T> + 'static,
{
    type Error = StreamError;
    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Check if stream is in an error state
        if self.errored.load(Ordering::Acquire) {
            return Poll::Ready(Err(self.get_stored_error()));
        }

        // Check if stream is closed
        if self.closed.load(Ordering::Acquire) {
            return Poll::Ready(Err(StreamError::Closed));
        }

        // Check if there's backpressure
        if !self.backpressure.load(Ordering::Acquire) {
            Poll::Ready(Ok(()))
        } else {
            // Register waker to get notified when backpressure clears:
            let waker = cx.waker().clone();
            let _ = self
                .command_tx
                .unbounded_send(StreamCommand::RegisterReadyWaker { waker });

            // Double-check backpressure after registering waker to avoid race conditions
            if !self.backpressure.load(Ordering::Acquire) {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        // Pre-flight checks before sending
        if self.errored.load(Ordering::Acquire) {
            return Err(self.get_stored_error());
        }

        if self.closed.load(Ordering::Acquire) {
            return Err(StreamError::Closed);
        }

        // Check if backpressure is active - Sink contract says start_send should only
        // be called after poll_ready returns Ready(Ok(()))
        if self.backpressure.load(Ordering::Acquire) {
            return Err(
                "start_send called while backpressure is active - call poll_ready first".into(),
            );
        }

        self.command_tx
            .unbounded_send(StreamCommand::WriteFireAndForget { chunk: item })
            .map_err(|_| StreamError::TaskDropped)?;

        // For the Sink trait, we return immediately after enqueueing.
        // The actual write completion is handled asynchronously by the stream task.
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Project the pinned fields
        let mut this = self.project();

        // Check for errors
        if this.errored.load(Ordering::Acquire) {
            let error = this
                .stored_error
                .read()
                .clone()
                .unwrap_or_else(|| "Stream is errored".into());
            return Poll::Ready(Err(error));
        }

        // If there's no flush_receiver yet, initiate a flush and store the receiver
        if this.flush_receiver.is_none() {
            let (tx, rx) = oneshot::channel();
            if this
                .command_tx
                .unbounded_send(StreamCommand::Flush { completion: tx })
                .is_err()
            {
                return Poll::Ready(Err("Stream task dropped".into()));
            }

            *this.flush_receiver = Some(rx);
        }

        // Poll the flush_receiver
        if let Some(rx) = this.flush_receiver.as_mut().as_pin_mut() {
            match rx.poll(cx) {
                Poll::Ready(Ok(result)) => {
                    *this.flush_receiver = None;
                    Poll::Ready(result)
                }
                Poll::Ready(Err(_)) => {
                    *this.flush_receiver = None;
                    Poll::Ready(Err("Flush operation canceled".into()))
                }
                Poll::Pending => Poll::Pending,
            }
        } else {
            Poll::Ready(Err("Flush receiver missing".into()))
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Project the pinned fields
        let mut this = self.project();

        // Already closed?
        if this.closed.load(Ordering::Acquire) {
            return Poll::Ready(Ok(()));
        }

        // If errored, return error
        if this.errored.load(Ordering::Acquire) {
            let error = this
                .stored_error
                .read()
                .clone()
                .unwrap_or_else(|| "Stream is errored".into());
            return Poll::Ready(Err(error));
        }

        // Initiate close if not already started
        if this.close_receiver.is_none() {
            let (tx, rx) = oneshot::channel();
            if this
                .command_tx
                .unbounded_send(StreamCommand::Close { completion: tx })
                .is_err()
            {
                return Poll::Ready(Err("Stream task dropped".into()));
            }
            *this.close_receiver = Some(rx);
        }

        // Poll the close_receiver future
        if let Some(rx) = this.close_receiver.as_mut().as_pin_mut() {
            match rx.poll(cx) {
                Poll::Ready(Ok(result)) => {
                    *this.close_receiver = None;
                    Poll::Ready(result)
                }
                Poll::Ready(Err(_)) => {
                    *this.close_receiver = None;
                    Poll::Ready(Err("Close operation canceled".into()))
                }
                Poll::Pending => Poll::Pending,
            }
        } else {
            Poll::Ready(Err("Close receiver missing".into()))
        }
    }
}

impl<T, Sink> AsyncWrite for WritableStream<T, Sink, Unlocked>
where
    T: for<'a> From<&'a [u8]> + MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, IoError>> {
        let mut this = self.project();

        // Early return for empty writes
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        // Check error state
        if this.errored.load(Ordering::Acquire) {
            let error_msg = this
                .stored_error
                .read()
                .as_ref()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Stream is errored".into());
            return Poll::Ready(Err(IoError::new(ErrorKind::Other, error_msg)));
        }

        // Check closed state
        if this.closed.load(Ordering::Acquire) {
            return Poll::Ready(Err(IoError::new(ErrorKind::BrokenPipe, "Stream is closed")));
        }

        // Backpressure check
        if this.backpressure.load(Ordering::Acquire) {
            let waker = cx.waker().clone();
            let _ = this
                .command_tx
                .unbounded_send(StreamCommand::RegisterReadyWaker { waker });

            if this.backpressure.load(Ordering::Acquire) {
                return Poll::Pending;
            }
        }

        // If no write in progress, start one
        if this.write_receiver.is_none() {
            let chunk: T = T::from(buf);
            let (tx, rx) = oneshot::channel();

            if this
                .command_tx
                .unbounded_send(StreamCommand::Write {
                    chunk,
                    completion: tx,
                })
                .is_err()
            {
                return Poll::Ready(Err(IoError::new(
                    ErrorKind::BrokenPipe,
                    "Stream task dropped",
                )));
            }

            this.write_receiver.set(Some(rx));
            *this.pending_write_len = Some(buf.len());
        }

        // Poll the stored write receiver
        if let Some(rx) = this.write_receiver.as_mut().as_pin_mut() {
            match rx.poll(cx) {
                Poll::Ready(Ok(Ok(()))) => {
                    let written = this.pending_write_len.take().unwrap_or(0);
                    this.write_receiver.set(None);
                    Poll::Ready(Ok(written))
                }
                Poll::Ready(Ok(Err(stream_err))) => {
                    this.write_receiver.set(None);
                    this.pending_write_len.take();
                    let io_err = match stream_err {
                        StreamError::Canceled => {
                            IoError::new(ErrorKind::Interrupted, "Write canceled")
                        }
                        StreamError::Aborted(_) => {
                            IoError::new(ErrorKind::Interrupted, stream_err.to_string())
                        }
                        StreamError::Closing => {
                            IoError::new(ErrorKind::BrokenPipe, "Stream is closing")
                        }
                        StreamError::Closed => {
                            IoError::new(ErrorKind::BrokenPipe, "Stream is closed")
                        }
                        StreamError::TaskDropped => {
                            IoError::new(ErrorKind::BrokenPipe, "Stream task dropped")
                        }
                        StreamError::Other(_) => {
                            IoError::new(ErrorKind::Other, stream_err.to_string())
                        }
                    };
                    Poll::Ready(Err(io_err))
                }
                Poll::Ready(Err(_)) => {
                    this.write_receiver.set(None);
                    this.pending_write_len.take();
                    Poll::Ready(Err(IoError::new(
                        ErrorKind::Interrupted,
                        "Write completion channel canceled",
                    )))
                }
                Poll::Pending => Poll::Pending,
            }
        } else {
            Poll::Ready(Err(IoError::new(
                ErrorKind::Other,
                "Write receiver missing",
            )))
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        let mut this = self.project();

        if this.errored.load(Ordering::Acquire) {
            let error_msg = this
                .stored_error
                .read()
                .as_ref()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Stream is errored".into());
            return Poll::Ready(Err(IoError::new(ErrorKind::Other, error_msg)));
        }

        // Create flush future if needed
        if this.flush_receiver.is_none() {
            let (tx, rx) = oneshot::channel();
            if this
                .command_tx
                .unbounded_send(StreamCommand::Flush { completion: tx })
                .is_err()
            {
                return Poll::Ready(Err(IoError::new(
                    ErrorKind::BrokenPipe,
                    "Stream task dropped",
                )));
            }
            *this.flush_receiver = Some(rx);
        }

        // Poll the stored flush receiver
        if let Some(rx) = this.flush_receiver.as_mut().as_pin_mut() {
            match rx.poll(cx) {
                Poll::Ready(Ok(result)) => {
                    this.flush_receiver.set(None); // clear the receiver
                    match result {
                        Ok(()) => Poll::Ready(Ok(())),
                        Err(e) => {
                            Poll::Ready(Err(IoError::new(ErrorKind::Other, format!("{}", e))))
                        }
                    }
                }
                Poll::Ready(Err(_)) => {
                    this.flush_receiver.set(None);
                    Poll::Ready(Err(IoError::new(
                        ErrorKind::Other,
                        "Flush operation canceled",
                    )))
                }
                Poll::Pending => Poll::Pending,
            }
        } else {
            Poll::Ready(Err(IoError::new(
                ErrorKind::Other,
                "Flush receiver missing",
            )))
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        let mut this = self.project();

        // If already closed, return success
        if this.closed.load(Ordering::Acquire) {
            return Poll::Ready(Ok(()));
        }

        // If errored, return the error
        if this.errored.load(Ordering::Acquire) {
            let error_msg = this
                .stored_error
                .read()
                .as_ref()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Stream is errored".into());
            return Poll::Ready(Err(IoError::new(ErrorKind::Other, error_msg)));
        }

        // Create the close receiver if not already created
        if this.close_receiver.is_none() {
            let (tx, rx) = oneshot::channel();
            if this
                .command_tx
                .unbounded_send(StreamCommand::Close { completion: tx })
                .is_err()
            {
                return Poll::Ready(Err(IoError::new(
                    ErrorKind::BrokenPipe,
                    "Stream task dropped",
                )));
            }
            this.close_receiver.set(Some(rx));
        }

        // Poll the stored close receiver
        if let Some(rx) = this.close_receiver.as_mut().as_pin_mut() {
            match rx.poll(cx) {
                Poll::Ready(Ok(result)) => {
                    this.close_receiver.set(None);
                    match result {
                        Ok(()) => Poll::Ready(Ok(())),
                        Err(e) => {
                            Poll::Ready(Err(IoError::new(ErrorKind::Other, format!("{}", e))))
                        }
                    }
                }
                Poll::Ready(Err(_)) => {
                    this.close_receiver.set(None);
                    Poll::Ready(Err(IoError::new(
                        ErrorKind::Other,
                        "Close operation canceled",
                    )))
                }
                Poll::Pending => Poll::Pending,
            }
        } else {
            // Should never happen
            Poll::Ready(Err(IoError::new(
                ErrorKind::Other,
                "Close receiver missing",
            )))
        }
    }
}
