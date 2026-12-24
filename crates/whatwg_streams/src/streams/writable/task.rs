use super::controller::ControllerMsg;
use super::{
    PendingWrite, StreamCommand, StreamState, WritableSink, WritableStreamDefaultController,
    WritableStreamInner,
};
use crate::platform::{MaybeSend, SharedPtr};
use crate::streams::error::StreamError;
use crate::streams::shared::StreamResult;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use futures::channel::oneshot;
use futures::future::poll_fn;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};

// Helper to process each command. Break out to keep task flat.
fn process_command<T, Sink>(
    cmd: StreamCommand<T>,
    inner: &mut WritableStreamInner<T, Sink>,
    backpressure: &SharedPtr<AtomicBool>,
    closed: &SharedPtr<AtomicBool>,
    errored: &SharedPtr<AtomicBool>,
    queue_total_size: &SharedPtr<AtomicUsize>,
    _cx: &mut Context<'_>,
) where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    match cmd {
        StreamCommand::Write { chunk, completion } => {
            if inner.state == StreamState::Errored {
                let _ = completion.send(Err(inner.get_stored_error()));
                return;
            }
            if inner.state == StreamState::Closed {
                let _ = completion.send(Err(StreamError::Closed));
                return;
            }
            if inner.close_requested {
                let _ = completion.send(Err(StreamError::Closing));
                return;
            }
            let chunk_size = inner.strategy.size(&chunk);
            inner.queue.push_back(PendingWrite {
                chunk,
                completion_tx: Some(completion),
            });
            inner.queue_total_size += chunk_size;
            inner.update_backpressure();
            update_atomic_counters(inner, queue_total_size);
            update_flags(inner, backpressure, closed, errored);
        }
        StreamCommand::WriteFireAndForget { chunk } => {
            if inner.state == StreamState::Errored
                || inner.state == StreamState::Closed
                || inner.close_requested
            {
                return;
            }
            let chunk_size = inner.strategy.size(&chunk);
            inner.queue.push_back(PendingWrite {
                chunk,
                completion_tx: None,
            });
            inner.queue_total_size += chunk_size;
            inner.update_backpressure();
            update_atomic_counters(inner, queue_total_size);
            update_flags(inner, backpressure, closed, errored);
        }
        StreamCommand::Close { completion } => {
            if inner.state == StreamState::Errored {
                let _ = completion.send(Err(inner.get_stored_error()));
                return;
            }
            // Already closed or a close is already in-flight — reject per spec
            if inner.state == StreamState::Closed || inner.close_requested {
                let _ = completion.send(Err(StreamError::from(
                    "stream is already closing or closed",
                )));
                return;
            }
            inner.close_requested = true;
            inner.close_completions.push(completion);
            update_atomic_counters(inner, queue_total_size);
            update_flags(inner, backpressure, closed, errored);
        }
        StreamCommand::Abort { reason, completion } => {
            if inner.state == StreamState::Closed || inner.state == StreamState::Errored {
                let _ = completion.send(Ok(()));
                return;
            }

            if inner.abort_requested {
                // Abort already requested: queue completion
                inner.abort_completions.push(completion);
            } else {
                // First abort request: set reason BEFORE state transition
                inner.abort_reason = reason;
                inner.abort_requested = true;
                inner.abort_completions.push(completion);

                {
                    let mut stored_err_guard = inner.stored_error.write();
                    *stored_err_guard = Some(StreamError::Aborted(inner.abort_reason.clone()));
                }
                inner.state = StreamState::Errored;

                // Immediately reject all pending queued writes
                while let Some(pw) = inner.queue.pop_front() {
                    if let Some(tx) = pw.completion_tx {
                        let error = StreamError::Aborted(inner.abort_reason.clone());
                        let _ = tx.send(Err(error));
                    }
                }
            }
            update_atomic_counters(inner, queue_total_size);
            update_flags(inner, backpressure, closed, errored);
        }
        StreamCommand::Flush { completion } => {
            if inner.state == StreamState::Errored {
                let _ = completion.send(Err(inner.get_stored_error()));
                return;
            }

            inner.pending_flush_commands.push(completion);
        }
        StreamCommand::RegisterReadyWaker { waker } => {
            inner.ready_wakers.register(&waker);
            // Immediately check if this waker should be woken
            // Immediately wake if already ready to prevent race conditions
            if !inner.backpressure {
                inner.ready_wakers.wake_all();
            }
        }
        StreamCommand::RegisterClosedWaker { waker } => {
            inner.closed_wakers.register(&waker);
            // Immediately check if this waker should be woken
            // Immediately wake if already closed/errored to prevent race conditions
            if inner.state == StreamState::Closed || inner.state == StreamState::Errored {
                inner.closed_wakers.wake_all();
            }
        }
    }
}

// Inflight operations being driven
enum InFlight<Sink> {
    Write {
        fut: crate::platform::PlatformBoxFutureStatic<(Sink, StreamResult<()>)>,
        completion: Option<oneshot::Sender<StreamResult<()>>>,
        // Held so queue_total_size can be decremented when the write completes,
        // not when it moves from queue to inflight.
        chunk_size: usize,
    },
    Close {
        fut: crate::platform::PlatformBoxFutureStatic<StreamResult<()>>,
        completions: Vec<oneshot::Sender<StreamResult<()>>>,
    },
    Abort {
        fut: crate::platform::PlatformBoxFutureStatic<StreamResult<()>>,
        completions: Vec<oneshot::Sender<StreamResult<()>>>,
    },
}

#[allow(clippy::too_many_arguments)]
#[allow(
    clippy::collapsible_if,
    reason = "let chains would raise the minimum Rust version to 1.88"
)]
pub(super) async fn stream_task<T, Sink>(
    mut command_rx: UnboundedReceiver<StreamCommand<T>>,
    mut inner: WritableStreamInner<T, Sink>,
    backpressure: SharedPtr<AtomicBool>,
    closed: SharedPtr<AtomicBool>,
    errored: SharedPtr<AtomicBool>,
    queue_total_size: SharedPtr<AtomicUsize>,
    mut controller: WritableStreamDefaultController,
    mut ctrl_rx: UnboundedReceiver<ControllerMsg>,
) where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    let mut inflight: Option<InFlight<Sink>> = None;

    if let Some(mut sink) = inner.sink.take() {
        let start_result = sink.start(&mut controller).await;

        match start_result {
            Ok(()) => {
                // Success: restore the sink to inner
                inner.sink = Some(sink);
            }
            Err(error) => {
                // Failed to start: mark errored state
                inner.state = StreamState::Errored;
                inner.set_stored_error(error);
                inner.sink = None; // Drop the sink on failure
                // Optionally you may want to wake closed and ready wakers here
                update_flags(&inner, &backpressure, &closed, &errored);
                // Since start failed, allow the loop to run and reject commands naturally as they would check for the error state.
            }
        }
    }

    poll_fn(|cx| {
        process_controller_msgs(&mut inner, &mut ctrl_rx, cx);
        update_atomic_counters(&inner, &queue_total_size);
        // Dual-layer waker management to handle race conditions in concurrent scenarios:
        //
        // 1. Immediate wake in RegisterWaker command arms (in process_command):
        //    Prevents race where wakers register when condition is already true
        //
        // 2. Batch wake via update_flags() below: Ensures all waiting wakers get
        //    notified when state changes during command processing
        //
        // Both mechanisms are required - stress testing (800-iteration loops) showed:
        // - Only immediate wake in command arms: failures around iteration 119
        // - Only update_flags() wake: failures around iteration 710
        // - Both together: no failures across multiple test runs
        update_flags(&inner, &backpressure, &closed, &errored);

        // Drain all commands, admin and work commands
        loop {
            match command_rx.poll_next_unpin(cx) {
                Poll::Ready(Some(cmd)) => {
                    process_command(
                        cmd,
                        &mut inner,
                        &backpressure,
                        &closed,
                        &errored,
                        &queue_total_size,
                        cx,
                    );
                    while let Some(completion) = inner.pending_flush_commands.pop() {
                        process_flush_command(completion, &mut inner, &inflight);
                    }
                }
                Poll::Ready(None) => return Poll::Ready(()),
                Poll::Pending => break,
            }
        }

        // cancel inflight writes/closes if abort requested but not yet started
        if inner.abort_requested {
            controller.request_abort(inner.abort_reason.clone()); // Signal to any running writes
            // Cancel inflight write or close operations immediately
            if let Some(inflight_op) = &mut inflight {
                match inflight_op {
                    // The in-flight write is left to finish with its own result (spec
                    // WritableStreamFinishInFlightWrite[WithError]); its promise must carry the
                    // write's own outcome, not the abort error, and the abort proceeds once it
                    // settles (handled in the Poll::Ready arm below). Only the stored error that
                    // closed() sees becomes the abort reason, pinned first-wins when abort was
                    // requested.
                    InFlight::Write { .. } => {}
                    InFlight::Close { completions, .. } => {
                        // Reject the in-flight close completions.
                        let abort_reason = inner.abort_reason.take();
                        let abort_err = StreamError::Aborted(abort_reason);
                        for sender in completions.drain(..) {
                            let _ = sender.send(Err(abort_err.clone()));
                        }
                        // Error the stream immediately with the abort reason.
                        // Per spec: sink.abort() is NOT called once sink.close() has started.
                        // Resolve abort completions with Ok so abort() callers don't hang.
                        inner.state = StreamState::Errored;
                        inner.set_stored_error(abort_err);
                        update_flags(&inner, &backpressure, &closed, &errored);
                        inner.abort_requested = false;
                        for sender in inner.abort_completions.drain(..) {
                            let _ = sender.send(Ok(()));
                        }
                        // The close future keeps running; Poll::Ready will see Errored state
                        // and skip the normal close-success path.
                    }
                    _ => {}
                }
            }
        }

        // 2. ---- If not currently working, handle one "work" command ----
        if inflight.is_none() {
            if inner.close_requested {
                // Only start close after all queued writes are done
                if inner.queue.is_empty() {
                    if let Some(sink) = inner.sink.take() {
                        let fut = Box::pin(async move { sink.close().await });
                        let completions = std::mem::take(&mut inner.close_completions);
                        inflight = Some(InFlight::Close { fut, completions });
                    } else {
                        // Update state BEFORE sending completions
                        inner.state = StreamState::Closed;
                        inner.close_requested = false;

                        update_flags(&inner, &backpressure, &closed, &errored);

                        // THEN send completions
                        for c in inner.close_completions.drain(..) {
                            let _ = c.send(Ok(()));
                        }
                    }
                }
            } else if inner.abort_requested {
                if let Some(mut sink) = inner.sink.take() {
                    let reason = inner.abort_reason.take();
                    let fut = Box::pin(async move { sink.abort(reason).await });
                    let completions = std::mem::take(&mut inner.abort_completions);
                    inflight = Some(InFlight::Abort { fut, completions });
                } else {
                    inner.abort_requested = false;
                    update_flags(&inner, &backpressure, &closed, &errored);

                    // THEN send completions
                    for c in inner.abort_completions.drain(..) {
                        let _ = c.send(Ok(()));
                    }
                }
            }
        }

        // 3. ---- Start a pending Write if possible ----
        if inflight.is_none() && inner.state == StreamState::Writable {
            if let Some(pw) = inner.queue.pop_front() {
                let chunk_size = inner.strategy.size(&pw.chunk);
                // Do NOT decrement queue_total_size here — keep the write counted
                // against backpressure until sink.write() completes (spec §4.5.2).
                // The decrement happens in the Poll::Ready arm below.

                if let Some(mut sink) = inner.sink.take() {
                    let mut ctrl = controller.clone();
                    let chunk = pw.chunk;
                    let completion = pw.completion_tx;

                    inflight = Some(InFlight::Write {
                        fut: Box::pin(async move {
                            let result = sink.write(chunk, &mut ctrl).await;
                            (sink, result)
                        }),
                        completion,
                        chunk_size,
                    });
                } else {
                    // Sink missing — undo queue accounting and error the stream
                    inner.queue_total_size -= chunk_size;
                    update_atomic_counters(&inner, &queue_total_size);
                    if let Some(tx) = pw.completion_tx {
                        let _ = tx.send(Err("Sink missing".into()));
                    }
                    inner.state = StreamState::Errored;
                }
            }
        }

        // 4. ---- Poll the in-flight future if present ----
        if let Some(inflight_op) = &mut inflight {
            match inflight_op {
                InFlight::Write {
                    fut,
                    completion,
                    chunk_size,
                } => {
                    match fut.as_mut().poll(cx) {
                        Poll::Ready((mut sink, result)) => {
                            // Decrement here — write is done, release backpressure now.
                            // Use saturating_sub: the stream may have been errored mid-write
                            // (e.g. terminate() inside transform()), which zeroes queue_total_size.
                            inner.queue_total_size =
                                inner.queue_total_size.saturating_sub(*chunk_size);
                            decrement_flush_counters(&mut inner);

                            if inner.abort_requested {
                                // Transition to abort with recovered sink
                                let reason = inner.abort_reason.take();
                                let abort_fut = Box::pin(async move { sink.abort(reason).await });
                                let completions = std::mem::take(&mut inner.abort_completions);

                                // The in-flight write finishes with its own outcome even though an
                                // abort is pending: its promise carries the write's result, not the
                                // abort error (spec WritableStreamFinishInFlightWrite[WithError]).
                                // The abort error stays the stream's stored error (closed()), set
                                // first-wins when the abort was requested.
                                if let Some(sender) = completion.take() {
                                    let _ = sender.send(result);
                                }

                                inflight = Some(InFlight::Abort {
                                    fut: abort_fut,
                                    completions,
                                });
                                // Wake so InFlight::Abort is polled in the next pass
                                cx.waker().wake_by_ref();
                            } else {
                                // A controller.error() raised inside this write's sink body was
                                // sent to ctrl_rx while the future ran; drain it now so it — not
                                // this write's own rejection — becomes the (first-wins) stored
                                // error, matching the spec's synchronous ordering.
                                process_controller_msgs(&mut inner, &mut ctrl_rx, cx);

                                // Normal case: restore sink
                                if result.is_err() {
                                    if let Err(e) = result.clone() {
                                        inner.set_stored_error(e);
                                    }
                                    inner.state = StreamState::Errored;
                                } else if inner.state != StreamState::Errored {
                                    inner.sink = Some(sink);
                                }

                                inner.update_backpressure();
                                update_atomic_counters(&inner, &queue_total_size);
                                update_flags(&inner, &backpressure, &closed, &errored);

                                if let Some(sender) = completion.take() {
                                    let _ = sender.send(result);
                                }

                                // A write failure errors the whole stream: reject the
                                // writes and close still queued behind it, or they hang.
                                if inner.state == StreamState::Errored {
                                    inner.reject_pending_after_error();
                                    update_atomic_counters(&inner, &queue_total_size);
                                    update_flags(&inner, &backpressure, &closed, &errored);
                                }

                                inflight = None;
                                cx.waker().wake_by_ref();
                            }
                        }
                        Poll::Pending => {}
                    }
                }
                InFlight::Close { fut, completions } => match fut.as_mut().poll(cx) {
                    Poll::Ready(res) => {
                        // completions.is_empty() means they were already drained by the abort
                        // handler.  If they're still present we must send them now (normal close
                        // or close that errored via controller.error() / terminate()).
                        if completions.is_empty() && inner.state == StreamState::Errored {
                            // Aborted during close — state and completions already handled.
                        } else {
                            match &res {
                                Ok(()) => inner.state = StreamState::Closed,
                                Err(err) => {
                                    inner.state = StreamState::Errored;
                                    inner.set_stored_error(err.clone());
                                }
                            }
                            for sender in completions.drain(..) {
                                let _ = sender.send(res.clone());
                            }
                        }

                        inner.close_requested = false;
                        inner.queue.clear();
                        inner.queue_total_size = 0;
                        inner.backpressure = false;

                        update_atomic_counters(&inner, &queue_total_size);
                        update_flags(&inner, &backpressure, &closed, &errored);

                        inflight = None;
                        cx.waker().wake_by_ref();
                    }
                    Poll::Pending => {}
                },
                InFlight::Abort { fut, completions } => match fut.as_mut().poll(cx) {
                    Poll::Ready(sink_abort_result) => {
                        let notify_result = match sink_abort_result {
                            Ok(()) => Ok(()),
                            Err(sink_error) => {
                                // Sink abort failed - error the stream with this error (sink error)
                                inner.set_stored_error(sink_error.clone());
                                Err(sink_error)
                            }
                        };

                        inner.abort_requested = false;
                        // Clear remaining state
                        // Queue should already be empty (it was cleared when abort was requested)
                        inner.queue.clear();
                        inner.queue_total_size = 0;
                        inner.backpressure = false;

                        update_atomic_counters(&inner, &queue_total_size);
                        update_flags(&inner, &backpressure, &closed, &errored);

                        for sender in completions.drain(..) {
                            let _ = sender.send(notify_result.clone());
                        }

                        inflight = None;
                        cx.waker().wake_by_ref();
                    }
                    Poll::Pending => {}
                },
            }
        }

        Poll::Pending
    })
    .await;
}

fn update_flags<T, Sink>(
    inner: &WritableStreamInner<T, Sink>,
    backpressure: &AtomicBool,
    closed: &AtomicBool,
    errored: &AtomicBool,
) {
    let new_state = inner.state;

    backpressure.store(inner.backpressure, Ordering::Release);
    closed.store(new_state == StreamState::Closed, Ordering::Release);
    errored.store(new_state == StreamState::Errored, Ordering::Release);

    // Wake closed wakers if we're in a final state
    if new_state == StreamState::Closed || new_state == StreamState::Errored {
        inner.closed_wakers.wake_all();
    }

    // Wake ready wakers if no backpressure
    if !inner.backpressure {
        inner.ready_wakers.wake_all();
    }
}

// Update the stream task to maintain the atomic counters
// this is meant to be called when queue or inflight size is modified before waking wakers i.e before calling `update_flags`
fn update_atomic_counters<T, Sink>(
    inner: &WritableStreamInner<T, Sink>,
    queue_total_size: &SharedPtr<AtomicUsize>,
) {
    queue_total_size.store(inner.queue_total_size, Ordering::Release);
}

// Stream task processing for flush - count writes at this moment!
fn process_flush_command<T: MaybeSend + 'static, Sink>(
    completion: oneshot::Sender<StreamResult<()>>,
    inner: &mut WritableStreamInner<T, Sink>,
    inflight: &Option<InFlight<Sink>>,
) {
    if inner.state == StreamState::Errored {
        let _ = completion.send(Err(inner.get_stored_error()));
        return;
    }

    // Count writes that exist RIGHT NOW when flush is called
    let inflight_writes = match inflight {
        Some(InFlight::Write { .. }) => 1,
        _ => 0,
    };
    let writes_to_wait_for = inner.queue.len() + inflight_writes;

    if writes_to_wait_for == 0 {
        // No writes to wait for - flush complete immediately!
        let _ = completion.send(Ok(()));
    } else {
        // Queue this flush to wait for exactly this many write completions
        inner
            .flush_completions
            .push((completion, writes_to_wait_for));
    }
}

// When ANY write completes, decrement ALL pending flush counters
fn decrement_flush_counters<T, Sink>(inner: &mut WritableStreamInner<T, Sink>) {
    let mut i = 0;
    while i < inner.flush_completions.len() {
        let (_, count) = &mut inner.flush_completions[i];
        *count -= 1;

        if *count == 0 {
            // This flush is complete!
            let (sender, _) = inner.flush_completions.swap_remove(i);
            let _ = sender.send(Ok(()));
            // Don't increment i since we removed an element
        } else {
            i += 1;
        }
    }
}

/// Handle all controller-to-driver messages in a single step.
/// Call this in your poll_fn, before or after handling work.
fn process_controller_msgs<T, Sink>(
    inner: &mut WritableStreamInner<T, Sink>,
    ctrl_rx: &mut UnboundedReceiver<ControllerMsg>,
    cx: &mut Context<'_>,
) {
    // Poll (not try_next) so the task registers a waker on ctrl_rx: a controller.error() that
    // arrives while the task is otherwise idle (no commands, no in-flight write) must still wake
    // it, or the error sits unprocessed and closed()/ready() never settle.
    while let Poll::Ready(Some(msg)) = ctrl_rx.poll_next_unpin(cx) {
        match msg {
            ControllerMsg::Error(err) => {
                // controller.error() only takes effect while the stream is still "writable" (spec
                // WritableStreamDefaultControllerError). Once errored it is a surplus no-op (first
                // error wins); once closed it is a no-op; and while a close is in flight it is
                // discarded in favour of the close outcome — a successful close wins, matching
                // WritableStreamFinishInFlightClose clearing the stored error.
                if inner.state != StreamState::Writable || inner.close_requested {
                    continue;
                }
                *inner.stored_error.write() = Some(err.clone());
                inner.abort_reason = Some(format!("Controller error: {:?}", err));
                inner.state = StreamState::Errored;
                inner.queue.clear();
                inner.queue_total_size = 0;
                inner.ready_wakers.wake_all();
                inner.closed_wakers.wake_all();
            }
        }
    }
}
