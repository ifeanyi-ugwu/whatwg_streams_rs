use super::super::platform::{MaybeSend, PlatformBoxFutureStatic, SharedPtr};
use super::super::shared::{REQUESTS_PER_POLL, StreamResult};
use super::state::{SharedState, TaskView};
use super::{CancelBytes, CancelRequest, ReadableSource, ReadableStreamDefaultController};
use futures::{
    channel::{mpsc::UnboundedReceiver, oneshot},
    future::{Either, poll_fn, select},
    pin_mut,
    stream::StreamExt,
};
use std::{
    future::Future,
    task::{Context, Poll},
};

/// Drives `start()` or `pull()` until it settles or `cancel` is dropped, whichever is first.
///
/// Returning on cancel drops the source's future, which gives up its borrow of the source. That is
/// what lets the task call `source.cancel()` without waiting for a stuck `start()` or `pull()`.
/// Cancellation is checked first, so a call that fails at the same moment cannot win.
async fn unless_cancelled(
    call: impl Future<Output = StreamResult<()>>,
    cancel: oneshot::Receiver<()>,
) -> StreamResult<()> {
    pin_mut!(call);
    match select(cancel, call).await {
        Either::Left(_) => Ok(()),
        Either::Right((result, _)) => result,
    }
}

pub(super) struct ReadableStreamTask<T: MaybeSend + 'static, Source> {
    /// Ends once every handle is gone. A default stream sends nothing on it.
    handles: UnboundedReceiver<CancelBytes>,
    handles_dropped: bool,
    controller: ReadableStreamDefaultController<T>,
    shared: SharedPtr<SharedState<T>>,

    /// Absent while a `source_call` or the `cancel_call` has it, and once a failure of `start()` or
    /// `pull()` has taken effect.
    source: Option<Source>,
    /// `start()` or `pull()` has failed. A `cancel()` that came before the failure still calls the
    /// source.
    source_failed: bool,
    /// The `start()` or `pull()` in flight.
    source_call: Option<PlatformBoxFutureStatic<(Source, StreamResult<()>)>>,
    /// Dropping this stops the `source_call`, which then returns the source.
    source_call_guard: Option<oneshot::Sender<()>>,
    cancel_call: Option<PlatformBoxFutureStatic<()>>,
}

impl<T, Source> ReadableStreamTask<T, Source>
where
    T: MaybeSend + 'static,
    Source: ReadableSource<T>,
{
    pub(super) fn new(
        mut source: Source,
        handles: UnboundedReceiver<CancelBytes>,
        controller: ReadableStreamDefaultController<T>,
    ) -> Self {
        let (guard, cancelled) = oneshot::channel();
        let mut ctrl = controller.clone();
        let start = Box::pin(async move {
            let result = unless_cancelled(source.start(&mut ctrl), cancelled).await;
            (source, result)
        });
        Self {
            handles,
            handles_dropped: false,
            shared: controller.shared.clone(),
            controller,
            source: None,
            source_failed: false,
            source_call: Some(start),
            source_call_guard: Some(guard),
            cancel_call: None,
        }
    }

    pub(super) async fn run(mut self) {
        poll_fn(|cx| self.poll(cx)).await
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        // First, so that no change made during this poll goes unnoticed.
        self.shared.register_task(cx.waker());
        if !self.handles_dropped && matches!(self.handles.poll_next_unpin(cx), Poll::Ready(None)) {
            self.handles_dropped = true;
        }
        let mut view = self.shared.view();
        if self.is_abandoned(view) {
            return self.finish();
        }

        if view.returned {
            let mut measured = 0;
            while measured < REQUESTS_PER_POLL && self.shared.measure_returned() {
                measured += 1;
            }
            if measured == REQUESTS_PER_POLL {
                cx.waker().wake_by_ref();
            }
            view = self.shared.view();
        }

        // What runs here is the source's own code, which can cancel, close or fail the stream.
        if self.poll_source_call(cx, view.cancelling) {
            view = self.shared.view();
        }
        if self.source_failed && !view.readable && !view.cancelling {
            self.source = None;
        }
        if view.cancel_pending || self.cancel_call.is_some() {
            self.poll_cancel(cx);
            view = self.shared.view();
        }
        if self.is_abandoned(view) {
            return self.finish();
        }

        if self.start_pull_if_needed() {
            self.poll_source_call(cx, false);
            if self.source_call.is_none() {
                // The pull settled at once. Yield before the next one, so that a source which is
                // always ready does not starve the executor.
                cx.waker().wake_by_ref();
            }
        }
        Poll::Pending
    }

    /// Nobody can read any more. A cancel that was requested first still runs to its end.
    fn is_abandoned(&self, view: TaskView) -> bool {
        self.handles_dropped && !view.cancelling
    }

    /// Ends the task, which drops the source. Closing tells a controller kept outside it.
    fn finish(&mut self) -> Poll<()> {
        self.shared.abandon();
        Poll::Ready(())
    }

    /// Returns whether the source had a call to run.
    fn poll_source_call(&mut self, cx: &mut Context<'_>, cancelling: bool) -> bool {
        // A cancel stops the call in progress before it can run any further.
        if cancelling {
            self.source_call_guard = None;
        }
        let Some(call) = self.source_call.as_mut() else {
            return false;
        };
        if let Poll::Ready((source, result)) = call.as_mut().poll(cx) {
            self.source_call = None;
            self.source_call_guard = None;
            self.source = Some(source);
            if let Err(err) = result {
                self.source_failed = true;
                self.controller.error(err);
            }
        }
        true
    }

    fn poll_cancel(&mut self, cx: &mut Context<'_>) {
        if self.source_call.is_some() {
            return;
        }
        if let Some(CancelRequest { reason, completion }) = self.shared.take_cancel_request() {
            let source = self.source.take();
            self.cancel_call = Some(Box::pin(async move {
                let result = match source {
                    Some(mut source) => source.cancel(reason).await,
                    None => Ok(()),
                };
                let _ = completion.send(result);
            }));
        }
        let cancel_call = self.cancel_call.as_mut();
        if cancel_call.is_some_and(|call| call.as_mut().poll(cx).is_ready()) {
            self.cancel_call = None;
            self.shared.finish_cancel();
        }
    }

    /// Only an armed request leads here, never merely a desired_size that stays positive, so a
    /// source whose pull() enqueues nothing is pulled exactly once, not in a busy loop.
    fn start_pull_if_needed(&mut self) -> bool {
        // The source is away while a call of its own, or `cancel()`, has it.
        let Some(mut source) = self.source.take() else {
            return false;
        };
        if !self.shared.start_pull() {
            self.source = Some(source);
            return false;
        }
        let (guard, cancelled) = oneshot::channel();
        let mut ctrl = self.controller.clone();
        self.source_call_guard = Some(guard);
        self.source_call = Some(Box::pin(async move {
            let result = unless_cancelled(source.pull(&mut ctrl), cancelled).await;
            (source, result)
        }));
        true
    }
}

impl<T: MaybeSend + 'static, Source> Drop for ReadableStreamTask<T, Source> {
    fn drop(&mut self) {
        self.shared.task_ended();
    }
}
