use super::controller::ControllerMsg;
use super::{
    Completion, PendingWrite, Shared, StreamCommand, StreamState, WritableSink,
    WritableStreamDefaultController,
};
use crate::platform::{BoxedStrategyStatic, MaybeSend, PlatformBoxFutureStatic, SharedPtr};
use crate::streams::error::StreamError;
use crate::streams::shared::StreamResult;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use futures::future::poll_fn;
use std::collections::VecDeque;
use std::task::{Context, Poll, ready};

/// The one sink call that may be running.
struct InFlight<Sink> {
    /// Hands the sink back, except from `close()`, which consumes it, and `abort()`, after
    /// which it is not needed.
    fut: PlatformBoxFutureStatic<(Option<Sink>, StreamResult<()>)>,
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
    reason: Option<String>,
    /// The stream had already failed, so `sink.abort()` is skipped and the caller gets that
    /// earlier error.
    already_errored: bool,
    completions: Vec<Completion>,
}

/// Tells everyone waiting on the stream that nothing more will happen to it.
///
/// It runs on every way out of the task: its normal end, a panic in the sink, and a runtime that
/// drops the task, even one that never polled it.
struct TaskEnd(SharedPtr<Shared>);

impl Drop for TaskEnd {
    fn drop(&mut self) {
        if matches!(self.0.state(), StreamState::Writable) {
            self.0
                .finish(StreamState::Errored(StreamError::TaskDropped));
        }
    }
}

pub(super) struct StreamTask<T, Sink> {
    /// Fields drop in order, so waiting calls hear of the task's end before the sink's own
    /// `Drop` runs.
    _end: TaskEnd,
    shared: SharedPtr<Shared>,
    strategy: BoxedStrategyStatic<T>,
    controller: WritableStreamDefaultController,
    command_rx: UnboundedReceiver<StreamCommand<T>>,
    ctrl_rx: UnboundedReceiver<ControllerMsg>,

    sink: Option<Sink>,
    in_flight: Option<InFlight<Sink>>,
    queue: VecDeque<PendingWrite<T>>,
    /// A `close()` that `sink.close()` has not started for.
    queued_close: Option<Completion>,
    pending_abort: Option<AbortRequest>,
    /// Each flush waits for this many more writes to succeed.
    flushes: Vec<(Completion, usize)>,
    /// The first abort or controller error raised while `sink.close()` runs. It counts only if
    /// that close fails.
    error_during_close: Option<StreamError>,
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
        strategy: BoxedStrategyStatic<T>,
        shared: SharedPtr<Shared>,
        controller: WritableStreamDefaultController,
        command_rx: UnboundedReceiver<StreamCommand<T>>,
        ctrl_rx: UnboundedReceiver<ControllerMsg>,
    ) -> Self {
        let mut start_controller = controller.clone();
        let start = InFlight {
            fut: Box::pin(async move {
                let result = sink.start(&mut start_controller).await;
                (Some(sink), result)
            }),
            operation: Operation::Start,
        };
        Self {
            _end: TaskEnd(SharedPtr::clone(&shared)),
            shared,
            strategy,
            controller,
            command_rx,
            ctrl_rx,
            sink: None,
            in_flight: Some(start),
            queue: VecDeque::new(),
            queued_close: None,
            pending_abort: None,
            flushes: Vec::new(),
            error_during_close: None,
            abandoned: false,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while !self.abandoned {
            match self.command_rx.poll_next_unpin(cx) {
                Poll::Ready(Some(command)) => self.handle_command(command),
                Poll::Ready(None) => self.abandoned = true,
                Poll::Pending => break,
            }
        }
        // After the commands, so an abort sent just before the last handle dropped is seen.
        self.handle_controller_msgs(cx);

        if self.in_flight.is_none() {
            self.in_flight = self.next_operation();
        }
        let Some(in_flight) = &mut self.in_flight else {
            return if self.abandoned {
                Poll::Ready(())
            } else {
                Poll::Pending
            };
        };
        let (sink, result) = ready!(in_flight.fut.as_mut().poll(cx));
        self.sink = sink;

        // Errors the sink raised through its controller during this call came before the
        // call's own result, so they are taken first.
        self.handle_controller_msgs(cx);
        if let Some(finished) = self.in_flight.take() {
            self.finish(finished.operation, result);
        }

        // One sink call per poll, so a long queue does not hold the executor.
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    /// Picks the next sink call. An abort comes before queued writes, and those before a close.
    fn next_operation(&mut self) -> Option<InFlight<Sink>> {
        match self.shared.state() {
            StreamState::Closed => None,
            StreamState::Errored(error) => {
                let sink = self.sink.take();
                let request = self.pending_abort.take()?;
                match sink {
                    Some(mut sink) if !request.already_errored => {
                        let reason = request.reason;
                        Some(InFlight {
                            fut: Box::pin(async move { (None, sink.abort(reason).await) }),
                            operation: Operation::Abort {
                                completions: request.completions,
                            },
                        })
                    }
                    _ => {
                        settle(request.completions, Err(error));
                        None
                    }
                }
            }
            StreamState::Writable => {
                if let Some(write) = self.queue.pop_front() {
                    let mut sink = self.sink.take()?;
                    let mut controller = self.controller.clone();
                    let chunk = write.chunk;
                    return Some(InFlight {
                        fut: Box::pin(async move {
                            let result = sink.write(chunk, &mut controller).await;
                            (Some(sink), result)
                        }),
                        operation: Operation::Write {
                            size: write.size,
                            completion: write.completion,
                        },
                    });
                }
                let completion = self.queued_close.take()?;
                let sink = self.sink.take()?;
                Some(InFlight {
                    fut: Box::pin(async move { (None, sink.close().await) }),
                    operation: Operation::Close { completion },
                })
            }
        }
    }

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
                        self.shared.release(size);
                        self.count_write_for_flushes();
                    }
                    Err(error) => self.start_erroring(error.clone()),
                }
                if let Some(completion) = completion {
                    let _ = completion.send(result);
                }
            }
            Operation::Close { completion } => {
                match &result {
                    Ok(()) => self.shared.finish(StreamState::Closed),
                    Err(error) => {
                        let first = self.error_during_close.take();
                        self.start_erroring(first.unwrap_or_else(|| error.clone()));
                    }
                }
                let _ = completion.send(result.clone());
                if let Some(request) = self.pending_abort.take() {
                    settle(request.completions, result);
                }
            }
            Operation::Abort { completions } => settle(completions, result),
        }
    }

    /// The only way into the errored state. The first error to get here is the one every
    /// waiting call, and every later one, reports.
    fn start_erroring(&mut self, error: StreamError) {
        if !matches!(self.shared.state(), StreamState::Writable) {
            return;
        }
        if self.is_closing_sink() {
            self.error_during_close.get_or_insert(error);
            return;
        }
        self.shared.finish(StreamState::Errored(error.clone()));

        let writes = self.queue.drain(..).filter_map(|write| write.completion);
        let flushes = self.flushes.drain(..).map(|(completion, _)| completion);
        settle(
            writes.chain(self.queued_close.take()).chain(flushes),
            Err(error),
        );
    }

    fn is_closing_sink(&self) -> bool {
        matches!(
            self.in_flight,
            Some(InFlight {
                operation: Operation::Close { .. },
                ..
            })
        )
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

    fn handle_command(&mut self, command: StreamCommand<T>) {
        match command {
            StreamCommand::Write { chunk, completion } => {
                if let Some(rejection) = self.shared.write_rejection() {
                    if let Some(completion) = completion {
                        let _ = completion.send(Err(rejection));
                    }
                    return;
                }
                let size = self.strategy.size(&chunk);
                self.shared.reserve(size);
                self.queue.push_back(PendingWrite {
                    chunk,
                    size,
                    completion,
                });
            }
            StreamCommand::Flush { completion } => {
                if let StreamState::Errored(error) = self.shared.state() {
                    let _ = completion.send(Err(error));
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
                    writes => self.flushes.push((completion, writes)),
                }
            }
            StreamCommand::Close { completion } => match self.shared.start_closing() {
                Ok(()) => self.queued_close = Some(completion),
                Err(rejection) => {
                    let _ = completion.send(Err(rejection));
                }
            },
        }
    }

    fn handle_controller_msgs(&mut self, cx: &mut Context<'_>) {
        // The controller this task holds keeps the channel open, so it never yields `None`.
        while let Poll::Ready(Some(msg)) = self.ctrl_rx.poll_next_unpin(cx) {
            match msg {
                ControllerMsg::Error(error) => self.start_erroring(error),
                ControllerMsg::Abort { reason, completion } => self.abort(reason, completion),
            }
        }
    }

    fn abort(&mut self, reason: Option<String>, completion: Completion) {
        let already_errored = match self.shared.state() {
            StreamState::Writable => false,
            StreamState::Closed => {
                let _ = completion.send(Ok(()));
                return;
            }
            StreamState::Errored(_) => true,
        };
        // An errored stream whose sink call is still running has not finished failing: that
        // call can still react to the signal, and this abort waits for it.
        let sink_call_running = matches!(
            self.in_flight,
            Some(InFlight {
                operation: Operation::Start | Operation::Write { .. },
                ..
            })
        );
        if already_errored && !sink_call_running && self.pending_abort.is_none() {
            let _ = completion.send(Ok(()));
            return;
        }

        self.controller.request_abort(reason.clone());
        if let Some(request) = &mut self.pending_abort {
            request.completions.push(completion);
            return;
        }
        self.pending_abort = Some(AbortRequest {
            reason: reason.clone(),
            already_errored,
            completions: vec![completion],
        });
        self.start_erroring(StreamError::Aborted(reason));
    }
}

fn settle(completions: impl IntoIterator<Item = Completion>, result: StreamResult<()>) {
    for completion in completions {
        let _ = completion.send(result.clone());
    }
}
