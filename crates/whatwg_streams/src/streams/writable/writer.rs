use super::{StreamCommand, StreamState, WritableSink, WritableStream, poll_registered};
use crate::platform::{MaybeSend, SharedPtr};
use crate::streams::Locked;
use crate::streams::error::StreamError;
use crate::streams::shared::StreamResult;
use futures::channel::oneshot;
use futures::future::poll_fn;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

pub struct WritableStreamDefaultWriter<T: MaybeSend + 'static, Sink> {
    stream: WritableStream<T, Sink, Locked>,
    // Refcounted because the writer is Clone: releasing the lock when the first clone
    // drops would let a second get_writer() succeed while another clone is in use.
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
    /// writer.ready().await?;
    /// writer.write(chunk).await?;
    /// ```
    ///
    /// For high throughput scenarios without awaiting each write completion,
    /// call `write()` without awaiting, but this disables backpressure and risks
    /// unbounded queue growth.
    ///
    /// [`enqueue_when_ready()`]: Self::enqueue_when_ready
    pub fn write(&self, chunk: T) -> impl Future<Output = StreamResult<()>> + use<T, Sink> {
        let (tx, rx) = oneshot::channel();
        let accepted = self.stream.submit_write(chunk, Some(tx));

        // Return a future that handles the completion waiting
        async move {
            accepted?;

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

        self.enqueue(chunk)
    }

    /// Immediately enqueue a chunk for writing without waiting for completion.
    ///
    /// This method adds the chunk to the stream's internal write queue and returns
    /// immediately. Unlike [`write()`], it does not wait for the write operation
    /// to complete or return a future for tracking completion.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the stream accepted the chunk, or `Err` if it is closing, closed or
    /// errored, or its task was dropped. An accepted chunk is written even if every handle is
    /// dropped afterwards, unless the stream fails or is aborted first.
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
        self.stream.submit_write(chunk, None)
    }

    /// Close the stream once every accepted chunk is written.
    ///
    /// If the stream fails or is aborted first, this rejects when the sink has finished the call
    /// in progress and, after an abort, [`WritableSink::abort`]. It rejects at once if that
    /// `abort` is already running.
    pub async fn close(&self) -> StreamResult<()> {
        self.stream.request_close().await
    }

    /// Wait until every chunk currently enqueued (and any chunk in-flight) has been
    /// processed by the underlying sink.
    ///
    /// Unlike [`close()`], this does not tear the stream down — the writer remains
    /// usable after `flush` returns. Use this when a long-lived producer needs a
    /// mid-life barrier: "everything I've handed off so far is now in the sink."
    ///
    /// Returns an error if any of those writes fails, or as soon as the stream errors or is
    /// aborted before they are all written, even if the sink is still writing.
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
            .send_command(StreamCommand::Flush { completion: tx })?;
        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    /// Abort the stream asynchronously with an optional reason.
    ///
    /// See [`WritableStream::abort`] for what this does to work in progress.
    pub async fn abort(&self, reason: Option<StreamError>) -> StreamResult<()> {
        self.stream.request_abort(reason).await
    }

    /// How much more the stream can take before its queue is full. A chunk counts from the
    /// moment `write()` or `enqueue()` is called until the sink has written it.
    ///
    /// Returns `None` if the stream has failed, even if the sink is still running, and `Some(0)` once it is closed.
    pub fn desired_size(&self) -> Option<usize> {
        self.stream.shared.desired_size()
    }

    /// Waits until the queue has room, or reports why it never will.
    ///
    /// The future does not keep the stream or the writer lock: if every handle is dropped
    /// first, it resolves with [`StreamError::TaskDropped`] once the stream's task ends.
    pub fn ready(&self) -> impl Future<Output = StreamResult<()>> + use<T, Sink> {
        let shared = SharedPtr::clone(&self.stream.shared);
        let waiter = shared.ready_wakers.slot();
        poll_fn(move |cx| shared.poll_ready(&waiter, cx))
    }

    /// Waits until the stream has closed, or reports the error that ended it.
    ///
    /// By then the sink has finished every call made to it. After a failure that includes the
    /// write in progress, and [`WritableSink::abort`] if the stream was aborted, so a sink that
    /// never returns keeps this pending. [`ready()`](Self::ready) reports the failure at once.
    ///
    /// The future does not keep the stream or the writer lock, as with [`ready()`](Self::ready).
    pub fn closed(&self) -> impl Future<Output = StreamResult<()>> + use<T, Sink> {
        let shared = SharedPtr::clone(&self.stream.shared);
        let waiter = shared.closed_wakers.slot();
        poll_fn(move |cx| shared.poll_closed(&waiter, cx))
    }

    /// Waits until the stream has been told to close, or reports the error that ended it. Writes
    /// are rejected from then on, while [`closed()`](Self::closed) still waits for the sink.
    pub(crate) fn closing(&self) -> impl Future<Output = StreamResult<()>> + use<T, Sink> {
        let shared = SharedPtr::clone(&self.stream.shared);
        // Unlike `closed_wakers`, these are woken when a close is requested.
        let waiter = shared.ready_wakers.slot();
        poll_fn(move |cx| {
            poll_registered(&waiter, cx, || {
                let status = shared.status.lock();
                match &status.state {
                    StreamState::Erroring(error) | StreamState::Errored(error) => {
                        Poll::Ready(Err(error.clone()))
                    }
                    StreamState::Writable if !status.closing => Poll::Pending,
                    _ => Poll::Ready(Ok(())),
                }
            })
        })
    }
}

impl<T: MaybeSend + 'static, Sink> WritableStreamDefaultWriter<T, Sink>
where
    Sink: WritableSink<T> + 'static,
{
    pub fn release_lock(self) -> StreamResult<()> {
        // Dropping self releases this handle's share of the lock guard. The lock
        // clears once the last clone of the writer is gone.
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
