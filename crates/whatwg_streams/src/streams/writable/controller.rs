use super::Completion;
use crate::platform::SharedPtr;
use crate::streams::error::StreamError;
use crate::streams::shared::StreamResult;
use futures::FutureExt;
use futures::channel::mpsc::UnboundedSender;
use futures::future::poll_fn;
use futures::task::AtomicWaker;
use parking_lot::RwLock;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

pub(super) enum ControllerMsg {
    Error(StreamError),
    Abort {
        reason: Option<String>,
        completion: Completion,
    },
}

#[derive(Clone)]
pub struct WritableStreamDefaultController {
    tx: UnboundedSender<ControllerMsg>,
    abort_requested: SharedPtr<AtomicBool>,
    abort_reason: SharedPtr<RwLock<Option<String>>>,
    abort_waker: SharedPtr<AtomicWaker>,
}

impl WritableStreamDefaultController {
    pub(super) fn new(sender: UnboundedSender<ControllerMsg>) -> Self {
        Self {
            tx: sender,
            abort_requested: SharedPtr::new(AtomicBool::new(false)),
            abort_reason: SharedPtr::new(RwLock::new(None)),
            abort_waker: SharedPtr::new(AtomicWaker::new()),
        }
    }

    /// Signal an error on the stream
    pub fn error(&self, error: StreamError) {
        // ignore send failure if receiver is dropped
        let _ = self.tx.unbounded_send(ControllerMsg::Error(error));
    }

    pub(super) fn send_abort(
        &self,
        reason: Option<String>,
        completion: Completion,
    ) -> StreamResult<()> {
        self.tx
            .unbounded_send(ControllerMsg::Abort { reason, completion })
            .map_err(|_| StreamError::TaskDropped)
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
    pub fn abort_reason(&self) -> Option<String> {
        self.abort_reason.read().clone()
    }

    /// Fires the abort signal that the sink's running call can watch. Later calls do
    /// nothing, so the reason a sink has read stays the reason.
    ///
    /// The reason is stored before the flag so a waiter that observes the flag also sees
    /// the reason.
    pub(super) fn request_abort(&self, reason: Option<String>) {
        if self.is_aborted() {
            return;
        }
        *self.abort_reason.write() = reason;
        self.abort_requested.store(true, Ordering::Release);
        self.abort_waker.wake();
    }

    /// Returns a future that resolves once the stream is aborted.
    ///
    /// # Usage
    ///
    /// Sink implementors should `select!` or `tokio::select!` on this future
    /// alongside their actual write work, so they can stop promptly if
    /// the stream aborts:
    ///
    /// ```ignore
    /// async fn write(
    ///     &mut self,
    ///     chunk: Vec<u8>,
    ///     controller: &mut WritableStreamDefaultController,
    /// ) -> StreamResult<()> {
    ///     tokio::select! {
    ///         _ = controller.abort_future() => {
    ///             Err(StreamError::Aborted(None))
    ///         }
    ///         _ = async {
    ///             // do actual I/O
    ///         } => {
    ///             Ok(())
    ///         }
    ///     }
    /// }
    /// ```
    pub fn abort_future(&self) -> impl std::future::Future<Output = ()> {
        let waker = self.abort_waker.clone();
        let flag = self.abort_requested.clone();
        poll_fn(move |cx| {
            if flag.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                // register waker so it will be woken when request_abort() calls wake()
                waker.register(cx.waker());
                Poll::Pending
            }
        })
    }

    /// Races a future against the abort signal.
    ///
    /// If the abort fires first, returns `Err(StreamError::Aborted)`.
    /// Otherwise, returns the result of the future wrapped in `Ok`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// async fn write(
    ///     &mut self,
    ///     chunk: Vec<u8>,
    ///     controller: &mut WritableStreamDefaultController,
    /// ) -> StreamResult<()> {
    ///     controller.with_abort(async move {
    ///         // simulate slow write
    ///         tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    ///         Ok::<_, StreamError>(())
    ///     }).await
    /// }
    /// ```
    pub fn with_abort<F, T>(&self, fut: F) -> impl Future<Output = Result<T, StreamError>>
    where
        F: Future<Output = T> + 'static,
        T: 'static,
    {
        let abort_fut = self.abort_future();

        // Box::pin makes it Unpin
        let fut = Box::pin(fut);
        let abort_fut = Box::pin(abort_fut);

        futures::future::select(fut, abort_fut).map(|either| match either {
            futures::future::Either::Left((value, _)) => Ok(value),
            futures::future::Either::Right((_unit, _)) => Err(StreamError::Aborted(None)),
        })
    }
}
