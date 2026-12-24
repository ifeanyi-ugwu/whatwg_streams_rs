use super::{StreamCommand, WritableSink, WritableStream};
use crate::platform::{MaybeSend, SharedPtr};
use crate::streams::Locked;
use crate::streams::error::StreamError;
use crate::streams::shared::StreamResult;
use futures::SinkExt;
use futures::channel::oneshot;
use futures::future::poll_fn;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

pub struct WritableStreamDefaultWriter<T: MaybeSend + 'static, Sink> {
    stream: WritableStream<T, Sink, Locked>,
    // Refcounted lock guard. The writer is Clone — ready()/closed()/write() clone
    // it internally to build 'static futures — so releasing on the first clone's
    // Drop would free the stream's writer lock while the original handle is still
    // live, letting a second get_writer() wrongly succeed mid-use. The lock clears
    // only when the last handle (this guard's final refcount) drops.
    lock: SharedPtr<WriterLockGuard>,
}

struct WriterLockGuard {
    locked: SharedPtr<AtomicBool>,
}

impl Drop for WriterLockGuard {
    fn drop(&mut self) {
        self.locked.store(false, Ordering::Release);
    }
}

impl<T: MaybeSend + 'static, Sink> WritableStreamDefaultWriter<T, Sink>
where
    Sink: WritableSink<T> + 'static,
{
    /// Create a new writer linked to the stream
    pub(super) fn new(stream: WritableStream<T, Sink, Locked>) -> Self {
        let lock = SharedPtr::new(WriterLockGuard {
            locked: SharedPtr::clone(&stream.locked),
        });
        Self { stream, lock }
    }

    /// Write a chunk to the stream by immediately enqueueing it for writing.
    ///
    /// This method sends the chunk to the stream's internal queue immediately and returns
    /// a future that resolves when the write has been fully processed by the sink.
    /// Awaiting this method ensures the write completes before proceeding.
    ///
    /// # Important
    ///
    /// Calling `write()` repeatedly *without* awaiting or *without* awaiting `ready()` (i.e without
    /// respecting backpressure) can cause unbounded growth of the internal queue,
    /// leading to increased memory usage and potential performance degradation.
    ///
    /// To avoid excessive buffering, it is recommended to either:
    /// - Await each `write()` call or
    /// - Await `ready()` before calling `write()` to respect backpressure signals, or
    /// - Use the [`enqueue_when_ready()`] helper method which does this automatically.
    ///
    /// # Specification Compliance
    ///
    /// This method closely corresponds to the WHATWG Streams specification's default
    /// writer `write()` method. The responsibility for backpressure handling lies with
    /// the caller.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Await ready before writing to avoid queue buildup:
    /// writer.stream.ready().await?;
    /// writer.write(chunk).await?;
    /// ```
    ///
    /// For high throughput scenarios without awaiting each write completion,
    /// call `write()` without awaiting, but this disables backpressure and risks
    /// unbounded queue growth.
    ///
    /// [`enqueue_when_ready()`]: Self::enqueue_when_ready
    pub fn write(&self, chunk: T) -> impl std::future::Future<Output = StreamResult<()>> {
        let (tx, rx) = oneshot::channel();

        let enqueue_result = self
            .stream
            .command_tx
            .unbounded_send(StreamCommand::Write {
                chunk,
                completion: tx,
            })
            .map_err(|_| StreamError::TaskDropped);

        // Return a future that handles the completion waiting
        async move {
            // First check if enqueueing failed
            enqueue_result?;

            // Then wait for the write to complete
            rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
        }
    }

    /// Waits for the stream to be ready (i.e., no backpressure) before performing a write.
    ///
    /// This method asynchronously waits until the stream signals it can accept more data,
    /// via the `ready()` future, before enqueuing the write operation. This helps avoid
    /// excessive queue buildup and memory usage, resulting in better throughput when
    /// producing data at a high rate.
    ///
    /// **Note:** This method is *not* part of the WHATWG Streams specification, but is
    /// provided as a convenient helper to implement efficient backpressure-aware writing.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Write data only when the stream is ready to accept it
    /// writer.enqueue_when_ready(chunk).await?;
    /// ```
    ///
    /// # Behavior
    ///
    /// - Awaits the stream becoming ready (no backpressure).
    /// - Then enqueues the write but doesn't await its completion (like `write()`).
    ///
    /// This approach balances throughput and memory by respecting the stream’s backpressure
    /// signals before each write.
    ///
    /// # Caveats
    ///
    /// Users who want maximum throughput without waiting should call `write()` directly,
    /// and optionally use `ready()` separately to monitor backpressure.
    ///
    /// This helper simplifies the common pattern of waiting on `ready()` before writing,
    /// but callers should choose based on desired flow control characteristics.
    pub async fn enqueue_when_ready(&self, chunk: T) -> StreamResult<()> {
        self.ready().await?;

        // Enqueue the write but don't await completion
        let _write_future = self.write(chunk);

        Ok(())
    }

    /// Immediately enqueue a chunk for writing without waiting for completion.
    ///
    /// This method adds the chunk to the stream's internal write queue and returns
    /// immediately. Unlike [`write()`], it does not wait for the write operation
    /// to complete or return a future for tracking completion.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the chunk was successfully enqueued, or `Err` if
    /// enqueueing fails due to the stream being closed, errored, or the
    /// stream task being dropped.
    ///
    /// # Behavior
    ///
    /// - **Does not wait** for the chunk to be written to the underlying sink
    /// - **Does not provide** completion notification or error handling for the write itself
    /// - **Does not respect backpressure** - chunks are queued regardless of current queue size
    /// - **Fire-and-forget** - suitable for high-throughput scenarios where individual
    ///   write completion tracking isn't needed
    ///
    /// # Memory Considerations
    ///
    /// Since this method doesn't respect backpressure signals, repeated calls without
    /// awaiting [`ready()`] can lead to unbounded queue growth and increased memory usage.
    /// Consider using [`write()`] or [`enqueue_when_ready()`] for backpressure-aware writing.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Fire-and-forget writing
    /// writer.enqueue(chunk1)?;
    /// writer.enqueue(chunk2)?;
    ///
    /// // Later, ensure all writes complete
    /// writer.close().await?;
    /// ```
    ///
    /// [`write()`]: Self::write
    /// [`ready()`]: Self::ready
    /// [`enqueue_when_ready()`]: Self::enqueue_when_ready
    pub fn enqueue(&self, chunk: T) -> StreamResult<()> {
        if self.stream.errored.load(Ordering::Acquire) {
            return Err(self.stream.get_stored_error());
        }
        if self.stream.closed.load(Ordering::Acquire) {
            return Err(StreamError::Closed);
        }

        self.stream
            .command_tx
            .unbounded_send(StreamCommand::WriteFireAndForget { chunk })
            .map_err(|_| StreamError::TaskDropped)
    }

    /// Close the stream asynchronously
    pub async fn close(&self) -> StreamResult<()> {
        let (tx, rx) = oneshot::channel();

        self.stream
            .command_tx
            .clone()
            .send(StreamCommand::Close { completion: tx })
            .await
            .map_err(|_| StreamError::TaskDropped)?;

        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    /// Wait until every chunk currently enqueued (and any chunk in-flight) has been
    /// processed by the underlying sink.
    ///
    /// Unlike [`close()`], this does not tear the stream down — the writer remains
    /// usable after `flush` returns. Use this when a long-lived producer needs a
    /// mid-life barrier: "everything I've handed off so far is now in the sink."
    ///
    /// [`ready()`] does not answer the same question: it signals that the stream can
    /// accept more data, not that prior writes have landed.
    ///
    /// **Not part of the WHATWG Streams specification.** The spec exposes only
    /// `close()` on the writer. This helper is provided for the same reason as
    /// [`enqueue_when_ready()`] — convenience that the spec intentionally omits but
    /// Rust callers routinely need.
    ///
    /// [`close()`]: Self::close
    /// [`ready()`]: Self::ready
    /// [`enqueue_when_ready()`]: Self::enqueue_when_ready
    pub async fn flush(&self) -> StreamResult<()> {
        let (tx, rx) = oneshot::channel();
        self.stream
            .command_tx
            .unbounded_send(StreamCommand::Flush { completion: tx })
            .map_err(|_| StreamError::TaskDropped)?;
        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    /// Abort the stream asynchronously with an optional reason
    pub async fn abort(&self, reason: Option<String>) -> StreamResult<()> {
        let (tx, rx) = oneshot::channel();

        self.stream
            .command_tx
            .clone()
            .send(StreamCommand::Abort {
                reason,
                completion: tx,
            })
            .await
            .map_err(|_| StreamError::TaskDropped)?;

        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    /// Get the desired size synchronously (how much data the stream can accept)
    /// Returns None if the stream is closed or errored
    pub fn desired_size(&self) -> Option<usize> {
        self.stream.desired_size()
    }

    pub fn ready(&self) -> impl Future<Output = StreamResult<()>> {
        let writer = self.clone();
        poll_fn(move |cx| {
            if writer.stream.errored.load(Ordering::Acquire) {
                return Poll::Ready(Err(writer.stream.get_stored_error()));
            }
            if writer.stream.closed.load(Ordering::Acquire) {
                return Poll::Ready(Ok(()));
            }
            if !writer.stream.backpressure.load(Ordering::Acquire) {
                return Poll::Ready(Ok(()));
            }
            // Not ready, register waker:
            let waker = cx.waker().clone();
            let _ = writer
                .stream
                .command_tx
                .unbounded_send(StreamCommand::RegisterReadyWaker { waker });
            // If the channel is full or busy, that's okay—the next poll will try again.
            // Re-check backpressure after registration
            if !writer.stream.backpressure.load(Ordering::Acquire) {
                return Poll::Ready(Ok(()));
            }
            Poll::Pending
        })
    }

    pub fn closed(&self) -> impl Future<Output = StreamResult<()>> {
        let writer = self.clone();
        poll_fn(move |cx| {
            if writer.stream.errored.load(Ordering::Acquire) {
                return Poll::Ready(Err(writer.stream.get_stored_error()));
            }
            if writer.stream.closed.load(Ordering::Acquire) {
                return Poll::Ready(Ok(()));
            }
            let waker = cx.waker().clone();
            let _ = writer
                .stream
                .command_tx
                .unbounded_send(StreamCommand::RegisterClosedWaker { waker });
            // Re-check closed after registration
            if writer.stream.closed.load(Ordering::Acquire) {
                return Poll::Ready(Ok(()));
            }
            Poll::Pending
        })
    }
}

impl<T: MaybeSend + 'static, Sink> WritableStreamDefaultWriter<T, Sink>
where
    Sink: WritableSink<T> + 'static,
{
    pub fn release_lock(self) -> StreamResult<()> {
        // Dropping self releases this handle's share of the lock guard. The lock
        // clears once the last writer handle — including any held by in-flight
        // ready()/closed() futures — is gone.
        drop(self);
        Ok(())
    }
}

impl<T: MaybeSend + 'static, Sink> Clone for WritableStreamDefaultWriter<T, Sink> {
    fn clone(&self) -> Self {
        Self {
            stream: self.stream.clone(),
            lock: SharedPtr::clone(&self.lock),
        }
    }
}
