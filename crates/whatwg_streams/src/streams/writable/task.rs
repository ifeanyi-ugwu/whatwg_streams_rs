use super::super::error::StreamError;
use super::super::platform::{MaybeSend, PlatformBoxFutureStatic, SharedPtr};
use super::super::shared::{REQUESTS_PER_POLL, StreamResult};
use super::controller::{ControllerMsg, Failure};
use super::{
    Completion, PendingClose, PendingWrite, Shared, StreamCommand, StreamState, WritableSink,
    WritableStreamDefaultController,
};
use futures::channel::mpsc::UnboundedReceiver;
use futures::future::{MaybeDone, maybe_done, poll_fn};
use futures::{FutureExt, StreamExt};
use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

type SinkCall<Sink> = MaybeDone<PlatformBoxFutureStatic<(Option<Sink>, StreamResult<()>)>>;

/// The one sink call that may be running.
struct InFlight<Sink> {
    /// Hands the sink back, except from `close()`, which consumes it, and `abort()`, after
    /// which it is not needed.
    fut: SinkCall<Sink>,
    operation: Operation,
}

enum Operation {
    Start,
    Write {
        size: usize,
        completion: Option<Completion>,
    },
    Close {
        completion: Completion,
    },
    Abort {
        completions: Vec<Completion>,
    },
}

/// An `abort()` waiting for the running sink call to finish.
struct AbortRequest {
    reason: Option<StreamError>,
    /// The stream was already failing, so `sink.abort()` is skipped and the caller gets that
    /// earlier error.
    already_erroring: bool,
    completions: Vec<Completion>,
}

/// Tells everyone waiting on the stream that nothing more will happen to it.
///
/// It runs on every way out of the task: its normal end, a panic in the sink, and a runtime that
/// drops the task, even one that never polled it.
struct TaskEnd<T>(SharedPtr<Shared<T>>);

impl<T> Drop for TaskEnd<T> {
    fn drop(&mut self) {
        // Dropped last, so that whoever waits for an abort finds the stream in its final state.
        let _unhandled = self.0.requests.task_ended();
        let status = self.0.status.lock();
        let error = match &status.state {
            StreamState::Closed | StreamState::Errored(_) => return,
            _ => status.error().unwrap_or(StreamError::TaskDropped),
        };
        drop(status);
        self.0.finish(StreamState::Errored(error));
    }
}

pub(super) struct StreamTask<T, Sink> {
    /// Fields drop in order, so waiting calls hear of the task's end before the sink's own
    /// `Drop` runs.
    _end: TaskEnd<T>,
    shared: SharedPtr<Shared<T>>,
    controller: WritableStreamDefaultController,
    command_rx: UnboundedReceiver<StreamCommand<T>>,
    /// Commands taken from `command_rx`.
    commands_received: u64,
    /// Taken from the requests, and waiting for the commands sent before it.
    next_failure: Option<ControllerMsg>,
    failures_handled: u64,
    /// How many more commands and failures this poll may handle.
    budget: usize,

    sink: Option<Sink>,
    in_flight: Option<InFlight<Sink>>,
    queue: VecDeque<PendingWrite<T>>,
    /// A `close()` that `sink.close()` has not started for.
    queued_close: Option<PendingClose>,
    pending_abort: Option<AbortRequest>,
    /// Each flush waits for this many more writes to succeed.
    flushes: Vec<(Completion, usize)>,
    /// Every handle is gone. What they asked for is still carried out, then the task ends.
    abandoned: bool,
}

pub(super) async fn stream_task<T, Sink>(mut task: StreamTask<T, Sink>)
where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    poll_fn(|cx| task.poll(cx)).await
}

impl<T, Sink> StreamTask<T, Sink>
where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    pub(super) fn new(
        mut sink: Sink,
        shared: SharedPtr<Shared<T>>,
        controller: WritableStreamDefaultController,
        command_rx: UnboundedReceiver<StreamCommand<T>>,
    ) -> Self {
        let mut start_controller = controller.clone();
        let start = InFlight {
            fut: sink_call(async move {
                let result = sink.start(&mut start_controller).await;
                (Some(sink), result)
            }),
            operation: Operation::Start,
        };
        Self {
            _end: TaskEnd(SharedPtr::clone(&shared)),
            shared,
            controller,
            command_rx,
            commands_received: 0,
            next_failure: None,
            failures_handled: 0,
            budget: 0,
            sink: None,
            in_flight: Some(start),
            queue: VecDeque::new(),
            queued_close: None,
            pending_abort: None,
            flushes: Vec::new(),
            abandoned: false,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.budget = REQUESTS_PER_POLL;
        self.handle_requests(cx);
        let has_more = self.budget == 0;
        if has_more {
            cx.waker().wake_by_ref();
        }

        // A failure that is still waiting came before any call that would start now. The task is woken
        // for it.
        let has_failure = self.has_failure();
        if self.in_flight.is_none() && !has_failure {
            self.in_flight = self.next_operation();
        }
        let Some(in_flight) = &mut self.in_flight else {
            return if self.abandoned && !has_more && !has_failure {
                Poll::Ready(())
            } else {
                Poll::Pending
            };
        };
        ready!(in_flight.fut.poll_unpin(cx));
        let Some((sink, result)) = Pin::new(&mut in_flight.fut).take_output() else {
            return Poll::Pending;
        };
        self.sink = sink;

        // Errors the sink raised through its controller during this call came before the
        // call's own result, so they are taken first. So is one that comes from elsewhere before the
        // stream fails with that result.
        loop {
            self.handle_failures_so_far(cx);
            let Err(error) = &result else { break };
            let requests = &self.shared.requests;
            if requests.sink_failed(error, self.failures_handled) {
                break;
            }
        }
        if let Some(finished) = self.in_flight.take() {
            self.finish(finished.operation, result);
        }

        // One sink call per poll, so a long queue does not hold the executor.
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    /// Picks the next sink call for a stream that is still writable: a queued write, else a
    /// close.
    fn next_operation(&mut self) -> Option<InFlight<Sink>> {
        if !matches!(self.shared.state(), StreamState::Writable) {
            return None;
        }
        if let Some(write) = self.queue.pop_front() {
            let mut sink = self.sink.take()?;
            let mut controller = self.controller.clone();
            let chunk = write.chunk;
            return Some(InFlight {
                fut: sink_call(async move {
                    let result = sink.write(chunk, &mut controller).await;
                    (Some(sink), result)
                }),
                operation: Operation::Write {
                    size: write.size,
                    completion: write.completion,
                },
            });
        }
        // A write accepted before the close may still be on its way here.
        if !self.shared.all_written() {
            return None;
        }
        let PendingClose { completion, .. } = self.queued_close.take()?;
        let sink = self.sink.take()?;
        Some(InFlight {
            fut: sink_call(async move { (None, sink.close().await) }),
            operation: Operation::Close { completion },
        })
    }

    /// Settles a sink call that has returned. The stream's state changes before anyone hears of
    /// the result, so a caller that looks at the stream next sees where it left it.
    fn finish(&mut self, operation: Operation, result: StreamResult<()>) {
        match operation {
            Operation::Start => {
                if let Err(error) = result {
                    self.start_erroring(error);
                }
            }
            Operation::Write { size, completion } => {
                match &result {
                    Ok(()) => {
                        self.shared.written(size);
                        self.count_write_for_flushes();
                    }
                    Err(error) => self.start_erroring(error.clone()),
                }
                settle(completion, result);
            }
            Operation::Close { completion } => {
                match &result {
                    // An error raised while the sink was closing no longer matters.
                    Ok(()) => self.shared.finish(StreamState::Closed),
                    Err(error) => self.start_erroring(error.clone()),
                }
                let aborts = self.pending_abort.take().map(|abort| abort.completions);
                settle([completion], result.clone());
                settle(aborts.into_iter().flatten(), result);
            }
            Operation::Abort { completions } => self.finish_errored(completions, result),
        }
        self.advance_erroring();
    }

    fn fail(&mut self, error: StreamError) {
        self.start_erroring(error);
        self.advance_erroring();
    }

    fn start_erroring(&mut self, error: StreamError) {
        if let Some(error) = self.shared.start_erroring(error) {
            let flushes = self.flushes.drain(..).map(|(completion, _)| completion);
            settle(flushes, Err(error));
        }
    }

    /// Takes a failing stream on once the sink's running call has returned: queued writes reject,
    /// and then `sink.abort()` runs if an abort is what failed the stream.
    fn advance_erroring(&mut self) {
        let StreamState::Erroring(error) = self.shared.state() else {
            return;
        };
        if self.in_flight.is_some() {
            return;
        }
        match (self.pending_abort.take(), self.sink.take()) {
            (Some(request), Some(mut sink)) if !request.already_erroring => {
                self.shared.start_aborting_sink();
                self.reject_queued_writes(&error);
                let reason = request.reason;
                self.in_flight = Some(InFlight {
                    fut: sink_call(async move { (None, sink.abort(reason).await) }),
                    operation: Operation::Abort {
                        completions: request.completions,
                    },
                });
            }
            (request, _sink) => {
                let completions = request.map_or_else(Vec::new, |request| request.completions);
                self.finish_errored(completions, Err(error));
            }
        }
    }

    /// Ends a failing stream that the sink has nothing more to do for.
    fn finish_errored(&mut self, aborts: Vec<Completion>, aborted: StreamResult<()>) {
        let StreamState::Erroring(error) = self.shared.state() else {
            return;
        };
        self.shared.finish(StreamState::Errored(error.clone()));
        self.reject_queued_writes(&error);
        settle(aborts, aborted);
        let close = self.queued_close.take().map(|close| close.completion);
        settle(close, Err(error));
    }

    fn reject_queued_writes(&mut self, error: &StreamError) {
        let writes = self.queue.drain(..).filter_map(|write| write.completion);
        settle(writes, Err(error.clone()));
    }

    fn count_write_for_flushes(&mut self) {
        for (completion, writes_left) in std::mem::take(&mut self.flushes) {
            if writes_left == 1 {
                let _ = completion.send(Ok(()));
            } else {
                self.flushes.push((completion, writes_left - 1));
            }
        }
    }

    /// Takes in commands and failures, as far as the budget goes. A failure comes after every command
    /// that was sent before it.
    fn handle_requests(&mut self, cx: &mut Context<'_>) {
        while self.budget > 0 {
            // The failure is looked for first, because the commands sent before it have then come.
            self.receive_failure(cx);
            let failure_is_next = self
                .next_failure
                .as_ref()
                .is_some_and(|failure| failure.commands <= self.commands_received);
            if failure_is_next || !self.receive_command(cx) {
                let Some(failure) = self.next_failure.take() else {
                    break;
                };
                self.handle_failure(failure, cx);
            }
            self.budget -= 1;
        }
    }

    /// Handles every failure sent before this call, whatever the budget.
    fn handle_failures_so_far(&mut self, cx: &mut Context<'_>) {
        let sent = self.shared.requests.failures();
        while self.failures_handled < sent {
            self.receive_failure(cx);
            let Some(failure) = self.next_failure.take() else {
                break;
            };
            while self.commands_received < failure.commands && self.receive_command(cx) {}
            self.handle_failure(failure, cx);
        }
    }

    fn has_failure(&self) -> bool {
        self.failures_handled < self.shared.requests.failures()
    }

    fn receive_failure(&mut self, cx: &mut Context<'_>) {
        if self.next_failure.is_none() {
            self.next_failure = self.shared.requests.next_failure(cx);
        }
    }

    /// Returns whether there may be more to receive. The end of the channel counts as a command,
    /// because an abort can have been sent just before the last handle dropped.
    fn receive_command(&mut self, cx: &mut Context<'_>) -> bool {
        if self.abandoned {
            return false;
        }
        match self.command_rx.poll_next_unpin(cx) {
            Poll::Ready(Some(command)) => {
                self.commands_received += 1;
                self.handle_command(command);
            }
            Poll::Ready(None) => self.abandoned = true,
            Poll::Pending => return false,
        }
        true
    }

    fn handle_command(&mut self, command: StreamCommand<T>) {
        match command {
            // A write that comes after the failure does not wait for the sink's running call, as
            // the ones queued before it do.
            StreamCommand::Write(write) => match self.shared.state().error() {
                Some(error) => settle(write.completion, Err(error.clone())),
                None => self.queue.push_back(write),
            },
            StreamCommand::Flush { completion } => {
                if let Some(error) = self.shared.state().error() {
                    settle([completion], Err(error.clone()));
                    return;
                }
                let writing = matches!(
                    self.in_flight,
                    Some(InFlight {
                        operation: Operation::Write { .. },
                        ..
                    })
                );
                match self.queue.len() + usize::from(writing) {
                    0 => {
                        let _ = completion.send(Ok(()));
                    }
                    writes => push_waiter(&mut self.flushes, (completion, writes), |(flush, _)| {
                        flush.is_canceled()
                    }),
                }
            }
            StreamCommand::Close(close) => match self.shared.state() {
                StreamState::Errored(error) => settle([close.completion], Err(error)),
                _ => self.queued_close = Some(close),
            },
        }
    }

    fn handle_failure(&mut self, message: ControllerMsg, cx: &mut Context<'_>) {
        self.failures_handled += 1;
        self.start_operation_requested_by(message.after, cx);
        match message.failure {
            Failure::Error(error) | Failure::SizePanicked(error) => self.fail(error),
            Failure::Abort { reason, completion } => self.abort(reason, completion),
        }
    }

    /// Starts the next sink call if it was requested before a failure that is about to be handled.
    /// In the spec such a call starts within the request, so the sink has the chunk before the
    /// abort signal fires, and the failure finds the call running.
    fn start_operation_requested_by(&mut self, last: u64, cx: &mut Context<'_>) {
        if self.in_flight.is_some() {
            return;
        }
        let next = match (self.queue.front(), &self.queued_close) {
            (Some(write), _) => write.request,
            (None, Some(close)) => close.request,
            (None, None) => return,
        };
        if next <= last {
            self.in_flight = self.next_operation();
            if let Some(in_flight) = &mut self.in_flight {
                let _ = in_flight.fut.poll_unpin(cx);
            }
        }
    }

    fn abort(&mut self, reason: Option<StreamError>, completion: Completion) {
        let aborting_sink = matches!(
            self.in_flight,
            Some(InFlight {
                operation: Operation::Abort { .. },
                ..
            })
        );
        let already_erroring = match self.shared.state() {
            StreamState::Writable => false,
            // The sink call still running can react to the signal, and this abort waits for it.
            StreamState::Erroring(_) if !aborting_sink => true,
            _ => {
                let _ = completion.send(Ok(()));
                return;
            }
        };

        self.controller.request_abort(reason.clone());
        if let Some(request) = &mut self.pending_abort {
            push_waiter(
                &mut request.completions,
                completion,
                Completion::is_canceled,
            );
            return;
        }
        self.pending_abort = Some(AbortRequest {
            reason: reason.clone(),
            already_erroring,
            completions: vec![completion],
        });
        self.fail(reason.unwrap_or(StreamError::Aborted));
    }
}

/// Adds a waiter to a list that is emptied only when the sink makes progress. Callers can give up
/// on their calls and repeat them without limit until then, so the abandoned ones are dropped each
/// time the list has doubled.
fn push_waiter<W>(waiters: &mut Vec<W>, waiter: W, is_abandoned: impl Fn(&W) -> bool) {
    if waiters.len() == waiters.capacity() {
        waiters.retain(|waiter| !is_abandoned(waiter));
        waiters.reserve(waiters.len() + 1);
    }
    waiters.push(waiter);
}

fn sink_call<Sink>(
    call: impl Future<Output = (Option<Sink>, StreamResult<()>)> + MaybeSend + 'static,
) -> SinkCall<Sink> {
    let call: PlatformBoxFutureStatic<_> = Box::pin(call);
    maybe_done(call)
}

fn settle(completions: impl IntoIterator<Item = Completion>, result: StreamResult<()>) {
    for completion in completions {
        let _ = completion.send(result.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::super::Requests;
    use super::*;
    use crate::common::CountQueuingStrategy;
    use futures::channel::{mpsc::unbounded, oneshot};
    use futures::future::pending;

    const ABANDONED: usize = 10_000;

    struct StuckSink;

    impl WritableSink<u32> for StuckSink {
        async fn start(
            &mut self,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            pending().await
        }

        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    fn stuck_task() -> StreamTask<u32, StuckSink> {
        let (_, command_rx) = unbounded();
        let requests = Requests::default();
        let controller = WritableStreamDefaultController::new(requests.clone());
        let strategy = Box::new(CountQueuingStrategy::new(1));
        let shared = SharedPtr::new(Shared::new(strategy, requests));
        StreamTask::new(StuckSink, shared, controller, command_rx)
    }

    /// Makes one call that is still waited for among many that are not, and returns its result.
    fn call_repeatedly(mut call: impl FnMut(Completion)) -> oneshot::Receiver<StreamResult<()>> {
        let (completion, waiting) = oneshot::channel();
        call(completion);
        for _ in 0..ABANDONED {
            call(oneshot::channel().0);
        }
        waiting
    }

    #[test]
    fn abandoned_flushes_are_let_go() {
        let mut task = stuck_task();
        task.queue.push_back(PendingWrite {
            chunk: 1,
            size: 1,
            request: 1,
            completion: None,
        });

        let mut waiting =
            call_repeatedly(|completion| task.handle_command(StreamCommand::Flush { completion }));

        let kept = task.flushes.len();
        assert!(kept < 10, "{kept} of {ABANDONED} abandoned flushes kept");
        task.count_write_for_flushes();
        assert!(matches!(waiting.try_recv(), Ok(Some(Ok(())))));
    }

    #[test]
    fn abandoned_aborts_are_let_go() {
        let mut task = stuck_task();

        let mut waiting = call_repeatedly(|completion| task.abort(None, completion));

        let request = task.pending_abort.take().unwrap();
        let kept = request.completions.len();
        assert!(kept < 10, "{kept} of {ABANDONED} abandoned aborts kept");
        settle(request.completions, Ok(()));
        assert!(matches!(waiting.try_recv(), Ok(Some(Ok(())))));
    }
}
