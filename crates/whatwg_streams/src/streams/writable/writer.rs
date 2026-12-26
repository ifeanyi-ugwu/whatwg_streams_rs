use super::super::error::StreamError;
use super::super::platform::{MaybeSend, SharedPtr};
use super::super::shared::{StreamResult, debug_by_name};
use super::WritableStream;
use futures::future::poll_fn;
use std::{error::Error, fmt, future::Future};

/// The one writer of a [`WritableStream`], which it holds until
/// [`release_lock`](Self::release_lock). Dropping the writer drops the stream with it, as
/// [described there](WritableStream#dropping).
///
/// Its methods take `&self`, so tasks that write to the same stream can share it in an `Arc` or an
/// `Rc`:
///
/// ```
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
/// # use std::rc::Rc;
/// # use whatwg_streams::WritableStreamDefaultWriter;
/// fn share(writer: WritableStreamDefaultWriter<u32>) {
///     let writer = Rc::new(writer);
///     let other = writer.clone();
/// }
/// ```
///
/// It is not `Clone` itself:
///
/// ```compile_fail,E0599
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
/// # use std::rc::Rc;
/// # use whatwg_streams::WritableStreamDefaultWriter;
/// fn share(writer: WritableStreamDefaultWriter<u32>) {
///     let other = writer.clone();
/// }
/// ```
pub struct WritableStreamDefaultWriter<T: MaybeSend + 'static> {
    stream: WritableStream<T>,
}

debug_by_name!([T: MaybeSend + 'static] WritableStreamDefaultWriter<T>);

impl<T: MaybeSend + 'static> WritableStreamDefaultWriter<T> {
    pub(super) fn new(stream: WritableStream<T>) -> Self {
        Self { stream }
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
    pub fn write(&self, chunk: T) -> impl Future<Output = StreamResult<()>> + use<T> {
        let accepted = self.stream.handle.write(chunk).map_err(StreamError::from);
        async move { accepted?.await }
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
    ///
    /// Callers on several threads can all find room before any of them has enqueued. The queue then
    /// passes its high-water mark by up to one chunk for each of them.
    /// [`try_enqueue()`](Self::try_enqueue) never passes it.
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
    /// errored, or its task was dropped. An accepted chunk is written even if the writer is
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
        Ok(self.stream.handle.submit_write(chunk, None)?)
    }

    /// Enqueues a chunk as [`enqueue()`](Self::enqueue) does if the queue has room for all of it, and
    /// hands it back otherwise. For code that cannot wait, such as a callback, and that would rather
    /// drop or keep a chunk than let the queue grow.
    ///
    /// The room is taken in the same step as it is checked. Several producers that share the
    /// writer never exceed the high-water mark between them, as long as all of them use this method.
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// use whatwg_streams::{StreamResult, TryEnqueueError, WritableStreamDefaultWriter};
    ///
    /// /// Returns whether the sample was kept.
    /// fn record(writer: &WritableStreamDefaultWriter<f32>, sample: f32) -> StreamResult<bool> {
    ///     match writer.try_enqueue(sample) {
    ///         Ok(()) => Ok(true),
    ///         Err(TryEnqueueError::Full(_)) => Ok(false),
    ///         Err(TryEnqueueError::Rejected { error, .. }) => Err(error),
    ///     }
    /// }
    /// ```
    ///
    /// A chunk larger than the high-water mark never fits, however empty the queue is. With a mark of 0
    /// that is every chunk that has a size. [`ready()`](Self::ready) waits for some room, which may
    /// be less than a chunk needs. To wait until a chunk is taken, use
    /// [`enqueue_when_ready()`](Self::enqueue_when_ready).
    ///
    /// **Not part of the WHATWG Streams specification**, where one thread can check `desiredSize` and
    /// then write without another write coming between.
    pub fn try_enqueue(&self, chunk: T) -> Result<(), TryEnqueueError<T>> {
        self.stream.handle.try_enqueue(chunk)
    }

    /// Close the stream once every accepted chunk is written.
    ///
    /// If the stream fails or is aborted first, this rejects when the sink has finished the call
    /// in progress and, after an abort, [`WritableSink::abort`](super::WritableSink::abort). It
    /// rejects at once if that `abort` is already running.
    pub async fn close(&self) -> StreamResult<()> {
        self.stream.handle.close().await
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
        self.stream.flush().await
    }

    /// Abort the stream asynchronously with an optional reason.
    ///
    /// See [`WritableStream::abort`] for what this does to work in progress.
    pub async fn abort(&self, reason: Option<StreamError>) -> StreamResult<()> {
        self.stream.handle.abort(reason).await
    }

    /// How much more the stream can take before its queue is full, or a negative value if it holds
    /// more than its high-water mark. A chunk counts from the moment `write()` or `enqueue()` is
    /// called until the sink has written it.
    ///
    /// Returns `None` if the stream has failed, even if the sink is still running, and `Some(0)` once
    /// it is closed.
    pub fn desired_size(&self) -> Option<isize> {
        self.stream.handle.shared.desired_size()
    }

    /// Waits until the queue has room, or reports why it never will.
    ///
    /// The future does not keep the stream alive: if the writer is dropped first, it resolves with
    /// [`StreamError::TaskDropped`] once the stream's task ends.
    pub fn ready(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        self.stream.handle.ready()
    }

    /// Waits until the stream has closed, or reports the error that ended it.
    ///
    /// By then the sink has finished every call made to it. After a failure that includes the
    /// write in progress, and [`WritableSink::abort`](super::WritableSink::abort) if the stream was
    /// aborted, so a sink that never returns keeps this pending. [`ready()`](Self::ready) reports the failure at once.
    ///
    /// The future does not keep the stream alive, as with [`ready()`](Self::ready).
    pub fn closed(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        let shared = SharedPtr::clone(&self.stream.handle.shared);
        let waiter = shared.closed_wakers.slot();
        poll_fn(move |cx| shared.poll_closed(&waiter, cx))
    }

    /// Gives the stream back, for another writer, a pipe or a plain `close()`.
    ///
    /// Futures that this writer has returned go on as before, and so do the writes it has queued.
    pub fn release_lock(self) -> WritableStream<T> {
        self.stream
    }
}

/// Why [`try_enqueue`](WritableStreamDefaultWriter::try_enqueue) did not take a chunk. It holds the
/// chunk, which [`into_inner`](Self::into_inner) returns.
#[derive(Clone, PartialEq, Eq)]
pub enum TryEnqueueError<T> {
    /// The queue has no room for the chunk now.
    Full(T),
    /// The stream takes no more chunks: it is closing, closed or failed, or its task was dropped.
    Rejected {
        chunk: T,
        /// What [`enqueue`](WritableStreamDefaultWriter::enqueue) would have returned.
        error: StreamError,
    },
}

impl<T> TryEnqueueError<T> {
    pub fn into_inner(self) -> T {
        match self {
            Self::Full(chunk) | Self::Rejected { chunk, .. } => chunk,
        }
    }
}

/// Leaves the chunk out, so that a chunk need not be `Debug` for `unwrap()` to work.
impl<T> fmt::Debug for TryEnqueueError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full(_) => f.debug_tuple("Full").finish_non_exhaustive(),
            Self::Rejected { error, .. } => f
                .debug_struct("Rejected")
                .field("error", error)
                .finish_non_exhaustive(),
        }
    }
}

impl<T> fmt::Display for TryEnqueueError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full(_) => f.write_str("The queue has no room for the chunk"),
            Self::Rejected { error, .. } => fmt::Display::fmt(error, f),
        }
    }
}

impl<T> Error for TryEnqueueError<T> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Full(_) => None,
            Self::Rejected { error, .. } => error.source(),
        }
    }
}
