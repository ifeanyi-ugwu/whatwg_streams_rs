use super::super::platform::{MaybeSend, SharedPtr};
use super::super::shared::{StreamResult, debug_by_name};
use super::{StreamError, state::SharedState, state::StreamEnd};

/// How a [`ReadableSource`](super::ReadableSource) puts chunks into its stream, and closes or errors
/// it.
///
/// A clone can be kept outside the source, to push chunks without waiting for `pull()`.
pub struct ReadableStreamDefaultController<T: MaybeSend + 'static> {
    pub(super) shared: SharedPtr<SharedState<T>>,
}

debug_by_name!([T: MaybeSend + 'static] ReadableStreamDefaultController<T>);

impl<T: MaybeSend + 'static> Clone for ReadableStreamDefaultController<T> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T: MaybeSend + 'static> ReadableStreamDefaultController<T> {
    pub(super) fn new(shared: SharedPtr<SharedState<T>>) -> Self {
        Self { shared }
    }

    /// Whether the stream is closing, closed or errored, so that [`enqueue`](Self::enqueue) fails.
    /// Useful for breaking out of waits (e.g. backpressure loops) early.
    ///
    /// This includes a stream that has been cancelled. A stream that is dropped, or whose reader is, closes
    /// when its task next runs.
    pub fn is_closed_or_errored(&self) -> bool {
        self.is_stream_unusable()
    }

    /// How much more the queue can take before it reaches the high-water mark. Negative when it
    /// is over, `Some(0)` once closed, and `None` once errored.
    ///
    /// Only queued chunks count. A chunk that [`enqueue`](Self::enqueue) hands to a waiting `read()`
    /// does not, so `while controller.desired_size() > Some(0)` goes on for as long as a reader on
    /// another thread keeps up. A source that pushes that way should do a limited amount per
    /// `pull()`, or `.await` now and then.
    pub fn desired_size(&self) -> Option<isize> {
        self.shared.desired_size()
    }

    fn is_stream_unusable(&self) -> bool {
        self.shared.is_unusable()
    }

    /// Ends the stream once its queue is empty. Until then the chunks in it can still be read, and
    /// [`error`](Self::error) and a reader's `cancel()` still discard them.
    ///
    /// Fails if the stream is already closing, closed or errored.
    pub fn close(&self) -> StreamResult<()> {
        self.shared.close()
    }

    /// Adds a chunk to the stream. A waiting `read()` gets it at once; otherwise it is measured with
    /// the strategy's [`size`](crate::QueuingStrategy::size) and queued.
    ///
    /// After `Ok`, only an error or a `cancel()` can discard the chunk. A [`close`](Self::close)
    /// called at the same time on another thread takes effect after it.
    ///
    /// Fails once the stream is closing, closed or errored. Dropping the stream, or the reader it
    /// became, closes it too, which is how a source that pushes from outside `pull()` finds out
    /// that nobody is left to read.
    ///
    /// # Panics
    ///
    /// If `size()` panics. Where panics unwind, the stream is errored first.
    pub fn enqueue(&self, chunk: T) -> StreamResult<()> {
        self.shared.enqueue(chunk)
    }

    /// Errors the stream and discards the queue. Does nothing if it has already closed or errored.
    ///
    /// A [`close`](Self::close) that is still waiting for the queue to drain does not count as closed,
    /// and the error replaces it.
    pub fn error(&self, error: StreamError) {
        self.shared.error(error);
    }

    /// Whether the stream has been cancelled.
    pub(crate) fn is_cancel_requested(&self) -> bool {
        self.shared.is_cancel_requested()
    }

    /// The error the stream has failed with.
    pub(crate) fn failure(&self) -> Option<StreamError> {
        self.shared.failure()
    }

    /// Whether the stream closed, other than by a `cancel()` in progress, before any error
    /// reached it.
    pub(crate) async fn ended_closed(&self) -> bool {
        self.shared.ended() == Some(StreamEnd::Closed)
    }

    /// Whether a `cancel()` ended the stream and has yet to settle.
    pub(crate) async fn ended_by_cancel(&self) -> bool {
        self.shared.ended() == Some(StreamEnd::Cancelling)
    }

    /// Ends the stream as [`close`](Self::close) does, but with an error in place of the clean
    /// end. [`error`](Self::error) would discard the chunks still queued.
    ///
    /// Does nothing if the stream is already closing, closed or errored.
    pub(crate) fn error_once_drained(&self, error: StreamError) {
        let _ignored = self.shared.request_end(Err(error));
    }
}
