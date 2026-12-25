use super::super::error::StreamError;
use super::super::platform::SharedPtr;
use super::super::shared::{AbortController, AbortSignal, StreamResult, debug_by_name};
use super::Completion;
use futures::channel::mpsc::UnboundedSender;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct ControllerMsg {
    /// How many requests the stream had accepted by then. See [`Requests`].
    pub(super) after: u64,
    pub(super) failure: Failure,
}

pub(super) enum Failure {
    Error(StreamError),
    Abort {
        reason: Option<StreamError>,
        completion: Completion,
    },
}

/// Counts the writes and the close that the stream has accepted.
///
/// They reach the task through another channel than errors and aborts do. The count tells the task
/// which of them came before a failure.
#[derive(Clone, Default)]
pub(super) struct Requests(SharedPtr<AtomicU64>);

impl Requests {
    /// Returns the number of the request, counted from 1.
    pub(super) fn accept(&self) -> u64 {
        self.0.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(super) fn accepted(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

/// How a [`WritableSink`](super::WritableSink) errors its stream, and learns that it has been aborted.
///
/// A clone can be kept outside the sink.
#[derive(Clone)]
pub struct WritableStreamDefaultController {
    tx: UnboundedSender<ControllerMsg>,
    requests: Requests,
    abort: AbortController,
}

debug_by_name!(WritableStreamDefaultController);

impl WritableStreamDefaultController {
    pub(super) fn new(sender: UnboundedSender<ControllerMsg>, requests: Requests) -> Self {
        Self {
            tx: sender,
            requests,
            abort: AbortController::new(),
        }
    }

    /// Errors the stream: it takes no more chunks, and queued writes reject with `error` once the sink has
    /// finished the call in progress. Neither [`close`](super::WritableSink::close) nor
    /// [`abort`](super::WritableSink::abort) is called.
    ///
    /// Does nothing if the stream has already closed or errored.
    pub fn error(&self, error: StreamError) {
        // ignore send failure if receiver is dropped
        let _ = self.send(Failure::Error(error));
    }

    fn send(&self, failure: Failure) -> StreamResult<()> {
        let after = self.requests.accepted();
        self.tx
            .unbounded_send(ControllerMsg { after, failure })
            .map_err(|_| StreamError::TaskDropped)
    }

    pub(super) fn send_abort(
        &self,
        reason: Option<StreamError>,
        completion: Completion,
    ) -> StreamResult<()> {
        self.send(Failure::Abort { reason, completion })
    }

    /// The signal that fires when the stream is aborted, while the sink still has a call running.
    ///
    /// A call that may take long can stop early with [`AbortSignal::with_abort`], or by passing the
    /// signal to a pipe of its own. The stream waits for the running call before it calls
    /// [`WritableSink::abort`](super::WritableSink::abort).
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use whatwg_streams::{StreamResult, WritableSink, WritableStreamDefaultController};
    /// # struct FileSink;
    /// # impl FileSink {
    /// #     async fn save(&mut self, _chunk: Vec<u8>) -> StreamResult<()> { Ok(()) }
    /// # }
    /// impl WritableSink<Vec<u8>> for FileSink {
    ///     async fn write(
    ///         &mut self,
    ///         chunk: Vec<u8>,
    ///         controller: &mut WritableStreamDefaultController,
    ///     ) -> StreamResult<()> {
    ///         // The first `?` returns the abort, and the inner result is the save's own.
    ///         controller.signal().with_abort(self.save(chunk)).await?
    ///     }
    /// }
    /// ```
    pub fn signal(&self) -> AbortSignal {
        self.abort.signal()
    }

    /// Fires the [`signal`](Self::signal). Later calls do nothing, so the reason a sink has read
    /// stays the reason.
    pub(super) fn request_abort(&self, reason: Option<StreamError>) {
        self.abort.abort(reason);
    }
}
