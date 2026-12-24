use super::controller::ControllerMsg;
use super::{
    ReadableSource, ReadableStreamDefaultController, ReadableStreamInner, StreamCommand,
    StreamError, StreamState,
};
use crate::platform::{MaybeSend, SharedPtr};
use crate::streams::shared::StreamResult;
use futures::{
    channel::{
        mpsc::{UnboundedReceiver, UnboundedSender},
        oneshot,
    },
    future::poll_fn,
    stream::StreamExt,
};
use parking_lot::RwLock;
use std::{
    sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering},
    task::Poll,
};

fn update_desired_size(
    queue_total_size: &SharedPtr<AtomicUsize>,
    high_water_mark: &SharedPtr<AtomicUsize>,
    desired_size: &SharedPtr<AtomicIsize>,
    closed: &SharedPtr<AtomicBool>,
    errored: &SharedPtr<AtomicBool>,
) {
    if closed.load(Ordering::Acquire) || errored.load(Ordering::Acquire) {
        desired_size.store(0, Ordering::Release);
        return;
    }

    let hwm = high_water_mark.load(Ordering::Acquire) as isize;
    let current = queue_total_size.load(Ordering::Acquire) as isize;
    let new_desired_size = hwm - current;

    desired_size.store(new_desired_size, Ordering::Release);
}

// Drives source.pull() while also listening for an internal cancel signal.
//
// Using select! here means that when the cancel channel fires, the pull future
// is dropped (releasing the &mut borrow on source), and the source is returned
// to the caller intact. This lets the task call source.cancel() afterwards
// without ever losing access to the source — no API change to ReadableSource needed.
async fn pull_with_cancel<T, Source>(
    source: &mut Source,
    controller: &mut ReadableStreamDefaultController<T>,
    cancel: oneshot::Receiver<()>,
) -> StreamResult<()>
where
    T: MaybeSend + 'static,
    Source: ReadableSource<T>,
{
    use futures::FutureExt;

    let pull_fut = source.pull(controller).fuse();
    let mut cancel_fut = cancel.fuse();
    futures::pin_mut!(pull_fut);

    futures::select! {
        r = pull_fut => r,
        // Cancel signal fired — return Ok so the caller treats this as a clean
        // early exit rather than a stream error.
        _ = cancel_fut => Ok(()),
    }
}

// ----------- Stream Task Implementation -----------
#[allow(clippy::too_many_arguments)]
#[allow(
    clippy::collapsible_if,
    reason = "let chains would raise the minimum Rust version to 1.88"
)]
pub(super) async fn readable_stream_task<T, Source>(
    mut command_rx: UnboundedReceiver<StreamCommand<T>>,
    mut ctrl_rx: UnboundedReceiver<ControllerMsg<T>>,
    mut inner: ReadableStreamInner<T, Source>,
    queue_total_size: SharedPtr<AtomicUsize>,
    high_water_mark: SharedPtr<AtomicUsize>,
    desired_size: SharedPtr<AtomicIsize>,
    closed: SharedPtr<AtomicBool>,
    errored: SharedPtr<AtomicBool>,
    stored_error: SharedPtr<RwLock<Option<StreamError>>>,
    _ctrl_tx: UnboundedSender<ControllerMsg<T>>,
    mut controller: ReadableStreamDefaultController<T>,
) where
    T: MaybeSend + 'static,
    Source: ReadableSource<T>,
{
    // Call start() first before processing any commands
    if let Some(mut source) = inner.source.take() {
        match source.start(&mut controller).await {
            Ok(()) => {
                // Start succeeded, put source back and continue
                inner.source = Some(source);
            }
            Err(err) => {
                // Start failed, error the stream immediately
                inner.state = StreamState::Errored;
                errored.store(true, Ordering::Release);
                inner.stored_error = Some(err.clone());
                {
                    let mut guard = stored_error.write();
                    *guard = Some(err.clone());
                }
                desired_size.store(0, Ordering::Release);
                inner.closed_wakers.wake_all();
                inner.ready_wakers.wake_all();
                // Don't return here - we still need to handle any pending commands
            }
        }
    }

    let mut pull_future: Option<
        crate::platform::PlatformBoxFutureStatic<(Source, StreamResult<()>)>,
    > = None;
    // Sender half of the in-flight pull's cancel channel. Dropping it signals
    // pull_with_cancel to abort the pull and return the source cleanly.
    let mut pull_cancel_tx: Option<oneshot::Sender<()>> = None;
    let mut cancel_future: Option<crate::platform::PlatformBoxFutureStatic<StreamResult<()>>> =
        None;

    // Edge-triggered pull request, mirroring the spec's ReadableStreamDefaultControllerCallPullIfNeeded.
    // Armed at each spec call site (after start, after an enqueue, after a read's pull steps) and
    // consumed when the gate services it. Without this, a level-triggered `desired_size > 0` gate
    // re-pulls forever on a source whose pull() enqueues nothing (busy loop). Starts armed for the
    // post-start pull.
    let mut needs_pull = true;

    // A close() requested while the queue still holds chunks. The spec keeps the stream
    // "readable" (closing) until the queue drains, so a controller.error() in that window still
    // errors the stream. The Closed transition is deferred until the read that empties the queue.
    let mut close_pending = false;

    poll_fn(|cx| {
        // Process controller messages first
        while let Poll::Ready(Some(msg)) = ctrl_rx.poll_next_unpin(cx) {
            match msg {
                ControllerMsg::Enqueue { chunk } => {
                    // No chunk may enter the queue once the stream is closing (close_pending),
                    // closed, or errored. The controller's enqueue() rejects this synchronously in
                    // the usual single-task case; this also drops a stray enqueue from a cross-task
                    // enqueue/close race (the controller is Clone and Send, so that race is real in
                    // Rust even though it cannot happen in single-threaded JS).
                    if close_pending || inner.state != StreamState::Readable {
                        continue;
                    }
                    if let Some(tx) = inner.pending_reads.pop_front() {
                        let _ = tx.send(Ok(Some(chunk)));
                    } else {
                        let chunk_size = inner.strategy.size(&chunk);
                        inner.queue.push_back(chunk);
                        inner.queue_total_size += chunk_size;
                        queue_total_size.store(inner.queue_total_size, Ordering::Release);
                        update_desired_size(
                            &queue_total_size,
                            &high_water_mark,
                            &desired_size,
                            &closed,
                            &errored,
                        );
                        inner.ready_wakers.wake_all();
                    }
                    // Enqueue re-arms the pull (spec: enqueue calls CallPullIfNeeded). This is
                    // what lets an autonomous source pull again after enqueueing while a pull
                    // was in flight — the analogue of [[pullAgain]].
                    needs_pull = true;
                }
                ControllerMsg::Close => {
                    if inner.state == StreamState::Readable {
                        // Closing: no more chunks can be accepted, so desiredSize is 0.
                        desired_size.store(0, Ordering::Release);
                        if inner.queue.is_empty() {
                            inner.state = StreamState::Closed;
                            closed.store(true, Ordering::Release);
                            while let Some(tx) = inner.pending_reads.pop_front() {
                                let _ = tx.send(Ok(None));
                            }
                            inner.closed_wakers.wake_all();
                            inner.ready_wakers.wake_all();
                        } else {
                            // Queue not empty: stay "readable" (closing) so a later
                            // controller.error() still applies. The read that drains the last
                            // chunk finalizes the close. (pending_reads is empty here — a pending
                            // read would have dequeued from the queue.)
                            close_pending = true;
                        }
                    }
                }
                ControllerMsg::Error(err) => {
                    // First error wins: apply only while the stream can still error — i.e. while
                    // "readable" (which includes the closing/close_pending window, so a later
                    // error() still applies — the terminate()-then-throw case). An error on an
                    // already-errored stream is a no-op (matching the spec and the writable side);
                    // this also makes a concurrent two-clone error() race first-wins rather than
                    // last-wins.
                    if inner.state == StreamState::Readable {
                        close_pending = false;
                        inner.state = StreamState::Errored;
                        errored.store(true, Ordering::Release);
                        inner.stored_error = Some(err.clone());
                        desired_size.store(0, Ordering::Release);
                        {
                            let mut guard = stored_error.write();
                            *guard = Some(err.clone());
                        }
                        inner.queue.clear();
                        inner.queue_total_size = 0;
                        queue_total_size.store(0, Ordering::Release);
                        while let Some(tx) = inner.pending_reads.pop_front() {
                            let _ = tx.send(Err(err.clone()));
                        }
                        inner.closed_wakers.wake_all();
                        inner.ready_wakers.wake_all();
                    }
                }
            }
        }

        // Process stream commands
        while let Poll::Ready(Some(cmd)) = command_rx.poll_next_unpin(cx) {
            match cmd {
                StreamCommand::Read { completion } => {
                    if inner.state == StreamState::Errored {
                        let _ = completion.send(Err(inner.get_stored_error()));
                        continue;
                    }
                    if inner.state == StreamState::Closed && inner.queue.is_empty() {
                        let _ = completion.send(Ok(None));
                        continue;
                    }
                    if let Some(chunk) = inner.queue.pop_front() {
                        let chunk_size = inner.strategy.size(&chunk);
                        inner.queue_total_size -= chunk_size;
                        queue_total_size.store(inner.queue_total_size, Ordering::Release);
                        update_desired_size(
                            &queue_total_size,
                            &high_water_mark,
                            &desired_size,
                            &closed,
                            &errored,
                        );
                        let _ = completion.send(Ok(Some(chunk)));
                        // Draining the last chunk of a stream that was closing finalizes the
                        // deferred close (spec: the queue is empty, so ReadableStreamClose runs).
                        if close_pending && inner.queue.is_empty() {
                            close_pending = false;
                            inner.state = StreamState::Closed;
                            closed.store(true, Ordering::Release);
                            desired_size.store(0, Ordering::Release);
                            inner.closed_wakers.wake_all();
                            inner.ready_wakers.wake_all();
                        }
                    } else {
                        inner.pending_reads.push_back(completion);
                    }
                    // A read's pull steps re-arm the pull (spec: PullSteps calls
                    // CallPullIfNeeded), whether it dequeued or parked as a pending read.
                    needs_pull = true;
                }
                StreamCommand::Cancel { reason, completion } => {
                    // Spec ReadableStreamCancel: a closed stream resolves with undefined,
                    // an errored stream rejects with the stored error — in both cases
                    // without running the controller's cancel steps.
                    if inner.state == StreamState::Closed {
                        let _ = completion.send(Ok(()));
                        continue;
                    }
                    if inner.state == StreamState::Errored {
                        let _ = completion.send(Err(inner.get_stored_error()));
                        continue;
                    }
                    if inner.cancel_requested {
                        inner.cancel_completions.push(completion);
                    } else {
                        close_pending = false;
                        inner.cancel_requested = true;
                        inner.cancel_reason = reason.clone();
                        inner.cancel_completions.push(completion);
                        inner.state = StreamState::Closed;
                        closed.store(true, Ordering::Release);
                        inner.queue.clear();
                        inner.queue_total_size = 0;
                        queue_total_size.store(0, Ordering::Release);
                        while let Some(tx) = inner.pending_reads.pop_front() {
                            let _ = tx.send(Err(StreamError::Canceled));
                        }
                        inner.closed_wakers.wake_all();
                        inner.ready_wakers.wake_all();
                        if let Some(mut source) = inner.source.take() {
                            let reason_clone = reason;
                            cancel_future =
                                Some(Box::pin(async move { source.cancel(reason_clone).await }));
                        } else if let Some(tx) = pull_cancel_tx.take() {
                            // Source is inside pull_with_cancel. Signal the cancel channel:
                            // pull_with_cancel will drop the pull future (releasing source)
                            // and return Ok(()), restoring source to inner.source.
                            // The poll_fn re-enters and the Ok(()) branch below starts
                            // cancel_future so source.cancel() is called normally.
                            drop(tx);
                        }
                    }
                }
                StreamCommand::RegisterReadyWaker { waker } => {
                    inner.ready_wakers.register(&waker);
                    if !inner.queue.is_empty()
                        || inner.state == StreamState::Closed
                        || inner.state == StreamState::Errored
                    {
                        inner.ready_wakers.wake_all();
                    }
                }
                StreamCommand::RegisterClosedWaker { waker } => {
                    inner.closed_wakers.register(&waker);
                    if inner.state == StreamState::Closed || inner.state == StreamState::Errored {
                        inner.closed_wakers.wake_all();
                    }
                }
            }
        }

        // Poll cancel future if in progress
        if let Some(ref mut fut) = cancel_future {
            match fut.as_mut().poll(cx) {
                Poll::Ready(result) => {
                    inner.cancel_requested = false;
                    for tx in inner.cancel_completions.drain(..) {
                        let _ = tx.send(result.clone());
                    }
                    cancel_future = None;
                    cx.waker().wake_by_ref();
                }
                Poll::Pending => {}
            }
        }

        // Pull data if needed — spec: ReadableStreamDefaultControllerCallPullIfNeeded.
        // Edge-triggered: only when a request is armed (needs_pull), never merely because
        // desired_size stays positive. Servicing the request consumes it — a fresh enqueue,
        // read, or pull-again re-arms it — so a source whose pull() enqueues nothing is
        // pulled exactly once, not in a busy loop.
        let current_ds = desired_size.load(std::sync::atomic::Ordering::Acquire);
        if needs_pull
            && inner.state == StreamState::Readable
            // A closing stream stays "readable" while its queue drains, but pull() must
            // not fire once close() has been requested (spec ShouldCallPull → false when
            // closeRequested). Draining a chunk re-arms needs_pull and reopens
            // desired_size, so without this guard a pull would fire during the close.
            && !close_pending
            && !inner.pulling
            && !inner.cancel_requested
        {
            needs_pull = false;
            if (current_ds > 0 || !inner.pending_reads.is_empty()) && inner.source.is_some() {
                let source = inner.source.take().unwrap();
                inner.pulling = true;
                let mut ctrl = controller.clone();
                let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
                pull_cancel_tx = Some(cancel_tx);
                pull_future = Some(Box::pin(async move {
                    let mut source = source;
                    let result = pull_with_cancel(&mut source, &mut ctrl, cancel_rx).await;
                    (source, result)
                }));
            }
        }

        // Poll pull future if in progress
        if let Some(ref mut fut) = pull_future {
            match fut.as_mut().poll(cx) {
                Poll::Ready((source, result)) => {
                    inner.pulling = false;
                    pull_cancel_tx = None; // pull is done; cancel channel no longer needed
                    match result {
                        Ok(()) => {
                            // This branch covers both normal pull completion AND the case
                            // where pull_with_cancel returned Ok(()) because the cancel
                            // signal fired. Either way, source is back and cancel_future
                            // can be started if cancel was requested.
                            inner.source = Some(source);
                            if inner.cancel_requested && cancel_future.is_none() {
                                if let Some(mut src) = inner.source.take() {
                                    let reason = inner.cancel_reason.clone();
                                    cancel_future =
                                        Some(Box::pin(async move { src.cancel(reason).await }));
                                }
                            }
                        }
                        Err(err) => {
                            inner.state = StreamState::Errored;
                            errored.store(true, Ordering::Release);
                            inner.stored_error = Some(err.clone());
                            {
                                let mut guard = stored_error.write();
                                *guard = Some(err.clone());
                            }
                            while let Some(tx) = inner.pending_reads.pop_front() {
                                let _ = tx.send(Err(err.clone()));
                            }
                            // Pull failed while cancel was pending: stream is now errored,
                            // source is dropped, so resolve cancel completions immediately.
                            if inner.cancel_requested {
                                inner.cancel_requested = false;
                                for tx in inner.cancel_completions.drain(..) {
                                    let _ = tx.send(Ok(()));
                                }
                            }
                            inner.closed_wakers.wake_all();
                            inner.ready_wakers.wake_all();
                        }
                    }
                    pull_future = None;
                    cx.waker().wake_by_ref();
                }
                Poll::Pending => {}
            }
        }

        Poll::Pending::<()>
    })
    .await;
}
