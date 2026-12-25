use super::Completion;
use crate::platform::SharedPtr;
use crate::streams::error::StreamError;
use crate::streams::shared::{StreamResult, WakerSet};
use futures::channel::mpsc::UnboundedSender;
use futures::future::{Either, poll_fn, select};
use parking_lot::RwLock;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::Poll;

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

#[derive(Clone)]
pub struct WritableStreamDefaultController {
    tx: UnboundedSender<ControllerMsg>,
    requests: Requests,
    abort_requested: SharedPtr<AtomicBool>,
    abort_reason: SharedPtr<RwLock<Option<StreamError>>>,
    abort_wakers: WakerSet,
}

impl WritableStreamDefaultController {
    pub(super) fn new(sender: UnboundedSender<ControllerMsg>, requests: Requests) -> Self {
        Self {
            tx: sender,
            requests,
            abort_requested: SharedPtr::new(AtomicBool::new(false)),
            abort_reason: SharedPtr::new(RwLock::new(None)),
            abort_wakers: WakerSet::new(),
        }
    }

    /// Signal an error on the stream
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

    /// Returns `true` if the stream has been aborted.
    ///
    /// This is a synchronous check of the abort flag.
    pub fn is_aborted(&self) -> bool {
        self.abort_requested.load(Ordering::Acquire)
    }

    /// The reason the stream was aborted, if any.
    ///
    /// `None` until the stream is aborted, and `None` when it was aborted
    /// without a reason. A sink reacting to [`abort_future()`] or
    /// [`with_abort()`] can read this to learn *why* it was aborted.
    ///
    /// [`abort_future()`]: Self::abort_future
    /// [`with_abort()`]: Self::with_abort
    pub fn abort_reason(&self) -> Option<StreamError> {
        self.abort_reason.read().clone()
    }

    /// Fires the abort signal that the sink's running call can watch. Later calls do
    /// nothing, so the reason a sink has read stays the reason.
    ///
    /// The reason is stored before the flag so a waiter that observes the flag also sees
    /// the reason.
    pub(super) fn request_abort(&self, reason: Option<StreamError>) {
        if self.is_aborted() {
            return;
        }
        *self.abort_reason.write() = reason;
        self.abort_requested.store(true, Ordering::Release);
        self.abort_wakers.wake_all();
    }

    /// Returns a future that resolves once the stream is aborted.
    ///
    /// # Usage
    ///
    /// Sink implementors should `select!` on this future alongside their actual write work,
    /// so they can stop promptly if the stream aborts. It does not borrow the controller, so
    /// it can move into a spawned task.
    ///
    /// ```
    /// # use whatwg_streams::{StreamError, StreamResult, WritableSink, WritableStreamDefaultController};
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
    ///         tokio::select! {
    ///             _ = controller.abort_future() => {
    ///                 Err(controller.abort_reason().unwrap_or(StreamError::Aborted))
    ///             }
    ///             saved = self.save(chunk) => saved,
    ///         }
    ///     }
    /// }
    /// ```
    pub fn abort_future(&self) -> impl Future<Output = ()> + use<> {
        let waiter = self.abort_wakers.slot();
        let flag = self.abort_requested.clone();
        poll_fn(move |cx| {
            if flag.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            waiter.register(cx.waker());
            // The abort may have fired between the check and the registration.
            if flag.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
    }

    /// Races a future against the abort signal.
    ///
    /// If the abort fires first, drops the future and returns the abort's reason, or
    /// [`StreamError::Aborted`] if it has none. Otherwise, returns the result of the future wrapped
    /// in `Ok`.
    ///
    /// # Example
    ///
    /// ```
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
    ///         controller.with_abort(self.save(chunk)).await?
    ///     }
    /// }
    /// ```
    pub fn with_abort<F, T>(
        &self,
        fut: F,
    ) -> impl Future<Output = Result<T, StreamError>> + use<F, T>
    where
        F: Future<Output = T>,
    {
        let abort = self.abort_future();
        let controller = self.clone();
        async move {
            futures::pin_mut!(fut, abort);
            match select(fut, abort).await {
                Either::Left((value, _)) => Ok(value),
                Either::Right(((), _)) => {
                    Err(controller.abort_reason().unwrap_or(StreamError::Aborted))
                }
            }
        }
    }
}
