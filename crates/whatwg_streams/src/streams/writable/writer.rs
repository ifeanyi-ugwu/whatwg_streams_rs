use super::super::error::StreamError;
use super::super::platform::{MaybeSend, SharedPtr};
use super::super::shared::{Release, StreamResult, debug_by_name};
use super::{Shared, WritableStream};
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
    /// Declared before `stream`, so that it drops first. The waits hear of the writer's end before the
    /// stream can end because of it.
    waits: WriterWaits<T>,
    stream: WritableStream<T>,
}

/// Settles the waits of a writer when it is dropped, and the writer with it.
struct WriterWaits<T> {
    shared: SharedPtr<Shared<T>>,
    closed: Release,
    ready: Release,
}

impl<T> Drop for WriterWaits<T> {
    fn drop(&mut self) {
        self.shared.release_writer(&self.closed, &self.ready);
    }
}

debug_by_name!([T: MaybeSend + 'static] WritableStreamDefaultWriter<T>);

impl<T: MaybeSend + 'static> WritableStreamDefaultWriter<T> {
    pub(super) fn new(stream: WritableStream<T>) -> Self {
        let waits = WriterWaits {
            shared: SharedPtr::clone(&stream.handle.shared),
            closed: Release::default(),
            ready: Release::default(),
        };
        Self { waits, stream }
    }

    /// Write a chunk to the stream by immediately enqueueing it for writing.
    ///
    /// This method sends the chunk to the stream's internal queue immediately and returns
    /// a future that resolves when the write has been fully processed by the sink.
    /// Awaiting this method ensures the write completes before proceeding. Dropping the future does not
    /// take the chunk back.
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

    /// Waits until the queue has room, then enqueues the chunk as [`enqueue()`](Self::enqueue) does,
    /// without waiting for the sink to write it.
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use whatwg_streams::{StreamResult, WritableStreamDefaultWriter};
    /// async fn send_all(writer: &WritableStreamDefaultWriter<u32>) -> StreamResult<()> {
    ///     for chunk in 0..1000 {
    ///         writer.enqueue_when_ready(chunk).await?;
    ///     }
    ///     writer.close().await
    /// }
    /// ```
    ///
    /// Any room will do, as with [`ready()`](Self::ready): a chunk larger than what is left, or than the
    /// whole high-water mark, is still taken. With a mark of 0 there is never room, and the call waits
    /// until the stream ends.
    ///
    /// The future holds the chunk until it finds room. Dropping it before then, in a timeout for
    /// instance, drops the chunk, and nothing is written.
    ///
    /// # Several producers
    ///
    /// The room is taken in the same step as it is found, so producers that share the writer keep to the
    /// mark between them, on one thread or on several. The queue passes it by less than the size of one
    /// chunk, and never if every chunk has a size of 1. [`try_enqueue()`](Self::try_enqueue) keeps to it as
    /// well. [`write()`](Self::write) and `enqueue()` do not, even after `ready()`: another producer can
    /// take the room between the two calls.
    ///
    /// Producers that wait at the same time are served in no particular order, and one can get many more
    /// turns than another.
    ///
    /// # Errors
    ///
    /// Fails as `enqueue()` does if the stream is closing, closed or errored, or its task was dropped,
    /// also when that happens during the wait.
    ///
    /// **Not part of the WHATWG Streams specification**, where a producer awaits `ready` and then calls
    /// `write()`.
    pub async fn enqueue_when_ready(&self, chunk: T) -> StreamResult<()> {
        self.stream.handle.enqueue_when_ready(chunk).await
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

    /// Enqueues a chunk as [`enqueue()`](Self::enqueue) does if the queue has any room, and hands it back
    /// otherwise. For code that cannot wait, such as a callback, and that would rather drop or keep a chunk
    /// than let the queue grow.
    ///
    /// The room is taken in the same step as it is found, so producers that share the writer keep to the
    /// mark between them, on one thread or on several. The queue passes it by less than the size of one
    /// chunk, and never if every chunk has a size of 1.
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
    /// Any room will do, as with [`ready()`](Self::ready) and
    /// [`enqueue_when_ready()`](Self::enqueue_when_ready): a chunk larger than what is left, or than the whole
    /// high-water mark, is still taken. With a mark of 0 there is never room.
    ///
    /// To keep the chunk while waiting for room, retry after `ready()`. Another producer can take the room
    /// first, so it takes a loop. Retry only on `Full`: a stream that is closing or closed rejects every
    /// chunk while `ready()` returns `Ok` at once.
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// use whatwg_streams::{StreamResult, TryEnqueueError, WritableStreamDefaultWriter};
    ///
    /// /// Dropping this future, or an error, leaves the chunk in `slot`.
    /// async fn send(writer: &WritableStreamDefaultWriter<String>, slot: &mut Option<String>) -> StreamResult<()> {
    ///     while slot.is_some() {
    ///         writer.ready().await?;
    ///         if let Some(chunk) = slot.take() {
    ///             match writer.try_enqueue(chunk) {
    ///                 Ok(()) => {}
    ///                 Err(TryEnqueueError::Full(chunk)) => *slot = Some(chunk),
    ///                 Err(TryEnqueueError::Rejected { chunk, error }) => {
    ///                     *slot = Some(chunk);
    ///                     return Err(error);
    ///                 }
    ///             }
    ///         }
    ///     }
    ///     Ok(())
    /// }
    /// ```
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
    ///
    /// The close is requested by the call itself, as a [`write()`](Self::write) is. Writes made after
    /// the call are refused, and dropping the future does not take the close back:
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use whatwg_streams::{StreamError, WritableStreamDefaultWriter};
    /// fn finish(writer: &WritableStreamDefaultWriter<u32>) {
    ///     drop(writer.close());
    ///     assert_eq!(writer.enqueue(1), Err(StreamError::Closing));
    /// }
    /// ```
    ///
    /// `tokio::select!` makes the call of a branch whose `if` is false too, and only then leaves its future
    /// alone. `_ = writer.close(), if done` therefore closes the stream whatever `done` is.
    /// `async { writer.close().await }` in its place makes the call when it is first polled.
    pub fn close(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        self.stream.handle.close()
    }

    /// Wait until every chunk enqueued before the call (and any chunk in-flight) has been
    /// processed by the underlying sink. Chunks enqueued after the call are not waited for, even if
    /// the future has not been polled yet.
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
    pub fn flush(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        self.stream.handle.flush()
    }

    /// Abort the stream with an optional reason. The stream takes no more chunks from the call on, and
    /// dropping the future does not take the abort back.
    ///
    /// If the sink is already closing, the close goes on. When it succeeds, `close()` and `abort()` both
    /// return `Ok`, and the stream is closed.
    ///
    /// See [`WritableStream::abort`] for what this does to work in progress.
    pub fn abort(
        &self,
        reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + use<T> {
        self.stream.handle.abort(reason)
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

    /// Waits until the queue has room, or returns the error if the stream fails or has failed.
    ///
    /// On a stream that is closing or closed it returns `Ok`, as in the standard, and the next write is
    /// refused.
    ///
    /// The future does not borrow the writer. If the writer is released or dropped before there is room, the
    /// future fails with [`StreamError::WriterReleased`].
    pub fn ready(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        self.waits.ready.or_else(self.stream.handle.ready())
    }

    /// Waits until the stream has closed, or reports the error that ended it.
    ///
    /// By then the sink has finished every call made to it. After a failure that includes the
    /// write in progress, and [`WritableSink::abort`](super::WritableSink::abort) if the stream was
    /// aborted, so a sink that never returns keeps this pending. [`ready()`](Self::ready) reports the failure
    /// at once.
    ///
    /// The future does not borrow the writer. If the writer is released or dropped before the stream has
    /// ended, the future fails with [`StreamError::WriterReleased`], even after a `close()`. The future of
    /// [`close()`](Self::close) itself has the outcome either way.
    ///
    /// A task that watches for the end can therefore hold a share of the writer, in an `Arc` or an `Rc`.
    /// That share keeps the stream open. If the producers drop theirs without a `close()` or an
    /// [`abort()`](Self::abort), the stream never ends and the task waits for ever.
    pub fn closed(&self) -> impl Future<Output = StreamResult<()>> + use<T> {
        let shared = SharedPtr::clone(&self.stream.handle.shared);
        let waiter = shared.closed_wakers.slot();
        let wait = poll_fn(move |cx| shared.poll_closed(&waiter, cx));
        self.waits.closed.or_else(wait)
    }

    /// Gives the stream back, for another writer, a pipe or a plain `close()`.
    ///
    /// The writes that this writer has queued go on as before, and so do its futures, except those of
    /// [`ready()`](Self::ready) and [`closed()`](Self::closed). One that still waits fails with
    /// [`StreamError::WriterReleased`].
    pub fn release_lock(self) -> WritableStream<T> {
        let Self { waits, stream } = self;
        drop(waits);
        stream
    }
}

/// Why [`try_enqueue`](WritableStreamDefaultWriter::try_enqueue) did not take a chunk. It holds the
/// chunk, which [`into_inner`](Self::into_inner) returns.
#[derive(Clone, PartialEq, Eq)]
pub enum TryEnqueueError<T> {
    /// The queue has no room now.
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
            Self::Full(_) => f.write_str("The queue has no room"),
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
