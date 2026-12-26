use super::platform::MaybeSend;
use super::{error::StreamError, readable::ReadableByteStreamController, shared::StreamResult};

/// Where a byte stream's bytes come from.
///
/// The source is dropped without a call to [`cancel`](Self::cancel) when the stream, or the reader it
/// became, is dropped, even if `start` or `pull` is still running. It is also dropped once the stream
/// has closed or errored and no call is running. Put cleanup that must always happen in `Drop`.
///
/// Each method can be written as an `async fn`. The `MaybeSend` in the signatures means `Send` for the
/// streams at the root of the crate, whose futures must not hold an `Rc` across an `.await`. It asks for
/// nothing under `local`.
pub trait ReadableByteSource: MaybeSend + 'static {
    /// Called once, when the stream's task first runs. The stream is not pulled until this finishes, and
    /// fails if this does. To push chunks from outside [`pull`](Self::pull), keep a clone of the
    /// controller.
    fn start(
        &mut self,
        #[allow(unused)] controller: &mut ReadableByteStreamController,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        async { Ok(()) }
    }

    /// Produce bytes into the stream.
    ///
    /// Called while a read or a `ready()` is waiting, or while the queue is below the high-water
    /// mark. A call that produces nothing is not repeated until another of these starts to wait or
    /// something is enqueued, so a source that has nothing yet should either wait here or enqueue
    /// later through a clone of the controller. One that skips some of its input should loop here until
    /// it has bytes to enqueue or can close the stream.
    ///
    /// Optional (spec: a source with no `pull` gets a no-op pull algorithm) — implement it for the
    /// usual pull-driven source; omit it for one that enqueues everything in `start()` or pushes
    /// via a captured controller.
    ///
    /// Hand chunks to the controller with `controller.enqueue(impl Into<Bytes>)`:
    /// a chunk already held as `Bytes` transfers in without a copy. A source
    /// reading from elsewhere owns its read buffer (e.g. fill a `BytesMut`, then
    /// `enqueue(buf.freeze())`) so the bytes reach the queue without being copied
    /// through the controller. Signal end-of-stream with `controller.close()`.
    fn pull(
        &mut self,
        #[allow(unused)] controller: &mut ReadableByteStreamController,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        async { Ok(()) }
    }

    /// Called when the consumer cancels the stream, unless it has already closed or errored. A
    /// `start` or `pull` still in flight is dropped first, at whatever `.await` it had reached.
    ///
    /// A pipe whose destination failed cancels with the destination's error, which
    /// [`StreamError::downcast_ref`] returns with its own type.
    fn cancel(
        &mut self,
        #[allow(unused)] reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        async { Ok(()) }
    }
}
