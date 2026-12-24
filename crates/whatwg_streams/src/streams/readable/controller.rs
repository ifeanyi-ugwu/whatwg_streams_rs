use super::StreamError;
use crate::platform::{MaybeSend, SharedPtr};
use crate::streams::shared::StreamResult;
use futures::channel::mpsc::UnboundedSender;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};

// ----------- Controller Messages -----------
pub(super) enum ControllerMsg<T> {
    Enqueue { chunk: T },
    Close,
    Error(StreamError),
}

// ----------- Controllers -----------
pub struct ReadableStreamDefaultController<T: MaybeSend + 'static> {
    tx: UnboundedSender<ControllerMsg<T>>,
    queue_total_size: SharedPtr<AtomicUsize>,
    high_water_mark: SharedPtr<AtomicUsize>,
    desired_size: SharedPtr<AtomicIsize>,
    closed: SharedPtr<AtomicBool>,
    errored: SharedPtr<AtomicBool>,
    // Both flags are set synchronously by close()/error() so that enqueue(),
    // close(), and error() can gate on them immediately — before the async
    // task processes the corresponding ControllerMsg. This mirrors the spec's
    // [[closeRequested]] flag and the synchronous state transitions in JS.
    close_requested: SharedPtr<AtomicBool>,
    error_requested: SharedPtr<AtomicBool>,
}

impl<T: MaybeSend + 'static> Clone for ReadableStreamDefaultController<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            queue_total_size: self.queue_total_size.clone(),
            high_water_mark: self.high_water_mark.clone(),
            desired_size: self.desired_size.clone(),
            closed: self.closed.clone(),
            errored: self.errored.clone(),
            close_requested: self.close_requested.clone(),
            error_requested: self.error_requested.clone(),
        }
    }
}

impl<T: MaybeSend + 'static> ReadableStreamDefaultController<T> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        tx: UnboundedSender<ControllerMsg<T>>,
        queue_total_size: SharedPtr<AtomicUsize>,
        high_water_mark: SharedPtr<AtomicUsize>,
        desired_size: SharedPtr<AtomicIsize>,
        closed: SharedPtr<AtomicBool>,
        errored: SharedPtr<AtomicBool>,
        close_requested: SharedPtr<AtomicBool>,
        error_requested: SharedPtr<AtomicBool>,
    ) -> Self {
        Self {
            tx,
            queue_total_size,
            high_water_mark,
            desired_size,
            closed,
            errored,
            close_requested,
            error_requested,
        }
    }

    /// Returns true when the stream is in any terminal or terminal-bound state.
    /// Useful for breaking out of waits (e.g. backpressure loops) early.
    pub fn is_closed_or_errored(&self) -> bool {
        self.is_stream_unusable()
    }

    pub fn desired_size(&self) -> Option<isize> {
        // Spec ReadableStreamDefaultControllerGetDesiredSize: errored → null, closed → 0, else
        // HWM − queue size. error()/close() set error_requested/close_requested synchronously, so a
        // read in the same frame (e.g. from start()) reflects the transition before the task commits
        // it. Closing an empty queue is "closed" at once (spec ReadableStreamClose); closing with a
        // queue still draining stays "readable", keeping HWM − queue size until it empties.
        if self.errored.load(Ordering::Acquire) || self.error_requested.load(Ordering::Acquire) {
            return None;
        }
        if self.closed.load(Ordering::Acquire)
            || (self.close_requested.load(Ordering::Acquire)
                && self.queue_total_size.load(Ordering::Acquire) == 0)
        {
            return Some(0);
        }
        Some(self.desired_size.load(Ordering::Acquire))
    }

    fn is_stream_unusable(&self) -> bool {
        self.close_requested.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
            || self.error_requested.load(Ordering::Acquire)
            || self.errored.load(Ordering::Acquire)
    }

    pub fn close(&self) -> StreamResult<()> {
        if self.is_stream_unusable() {
            return Err(StreamError::from(
                "Cannot close a ReadableStream that is already closed or errored",
            ));
        }
        self.close_requested.store(true, Ordering::Release);
        self.tx
            .unbounded_send(ControllerMsg::Close)
            .map_err(|_| StreamError::from("Failed to close stream"))?;
        Ok(())
    }

    pub fn enqueue(&self, chunk: T) -> StreamResult<()> {
        // Per spec §3.6.4: ReadableStreamDefaultControllerCanCloseOrEnqueue
        // returns false when closeRequested or state is not "readable".
        if self.close_requested.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
            return Err(StreamError::from(
                "Cannot enqueue a chunk into a closed ReadableStream",
            ));
        }
        if self.error_requested.load(Ordering::Acquire) || self.errored.load(Ordering::Acquire) {
            return Err(StreamError::from(
                "Cannot enqueue a chunk into an errored ReadableStream",
            ));
        }

        self.tx
            .unbounded_send(ControllerMsg::Enqueue { chunk })
            .map_err(|_| StreamError::from("Failed to enqueue chunk"))?;
        Ok(())
    }

    pub fn error(&self, error: StreamError) -> StreamResult<()> {
        // Spec §3.6.5: error() takes effect while the state is "readable". A close() whose queue
        // is still draining stays "readable" (closing), so error() must still apply then — hence
        // this does NOT gate on `close_requested` (unlike enqueue/close). Only a closed, errored,
        // or already-erroring stream is a no-op. A close of an *empty* queue is "closed" at once;
        // the message still sends, but the task's Error handler skips it once state is Closed.
        if self.closed.load(Ordering::Acquire)
            || self.errored.load(Ordering::Acquire)
            || self.error_requested.load(Ordering::Acquire)
        {
            return Ok(());
        }
        self.error_requested.store(true, Ordering::Release);
        self.tx
            .unbounded_send(ControllerMsg::Error(error))
            .map_err(|_| StreamError::from("Failed to error stream"))?;
        Ok(())
    }
}
