use super::super::error::StreamError;
use super::super::platform::SharedPtr;
use super::super::shared::{AbortController, AbortSignal, StreamResult, debug_by_name};
use super::Completion;
use futures::task::AtomicWaker;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::mem;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Context;

pub(super) struct ControllerMsg {
    /// How many writes and closes the stream had accepted by then.
    pub(super) after: u64,
    /// How many commands had been sent by then.
    pub(super) commands: u64,
    pub(super) failure: Failure,
}

pub(super) enum Failure {
    Error(StreamError),
    /// An [`Error`](Self::Error) from a `size()` that panicked.
    SizePanicked(StreamError),
    Abort {
        reason: Option<StreamError>,
        completion: Completion,
    },
}

/// Counts what has been asked of the stream, and carries its errors and aborts to the task.
///
/// Writes, flushes and the close reach the task through a channel. The counts tell the task which of
/// them came before a failure.
#[derive(Clone, Default)]
pub(super) struct Requests(SharedPtr<Counts>);

#[derive(Default)]
struct Counts {
    /// Writes, and the close.
    accepted: AtomicU64,
    /// Those, and the flushes. Counted right before each is sent.
    commands: AtomicU64,
    /// No waker is woken and no error is dropped under this lock. Either can run user code that calls
    /// back into the stream.
    failures: Mutex<Failures>,
    task: AtomicWaker,
}

/// Errors and aborts.
///
/// `failing` and `messages` change together. A caller that sees the stream fail can ask for something
/// next, and the task has to find the failure ahead of it.
#[derive(Default)]
struct Failures {
    failing: Failing,
    messages: VecDeque<ControllerMsg>,
    /// How many have gone into `messages`.
    sent: u64,
    /// The task takes no more messages.
    task_gone: bool,
    /// The error of a `size()` panic, if that is what failed the stream. It is kept after the stream
    /// ends, for a transform stream to end its readable side with.
    size_panic: Option<StreamError>,
}

/// What the first failure fails the stream with. New calls see it before the task does.
#[derive(Default)]
enum Failing {
    #[default]
    No,
    With(StreamError),
    /// The stream has ended, and its state says how.
    Over,
}

impl Failures {
    fn fail_with(&mut self, error: &StreamError) {
        if let Failing::No = self.failing {
            self.failing = Failing::With(error.clone());
        }
    }
}

impl Requests {
    /// Returns the number of the request, counted from 1.
    pub(super) fn accept(&self) -> u64 {
        self.0.accepted.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(super) fn accepted(&self) -> u64 {
        self.0.accepted.load(Ordering::Acquire)
    }

    pub(super) fn count_command(&self) {
        self.0.commands.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn is_failing(&self) -> bool {
        matches!(self.0.failures.lock().failing, Failing::With(_))
    }

    pub(super) fn failure(&self) -> Option<StreamError> {
        match &self.0.failures.lock().failing {
            Failing::With(error) => Some(error.clone()),
            Failing::No | Failing::Over => None,
        }
    }

    /// Returns whether the stream had failed or ended before.
    pub(super) fn send(&self, failure: Failure) -> StreamResult<bool> {
        let mut failures = self.0.failures.lock();
        if failures.task_gone {
            return Err(StreamError::TaskDropped);
        }
        let failed_before = !matches!(failures.failing, Failing::No);
        match &failure {
            Failure::Error(error) => failures.fail_with(error),
            Failure::SizePanicked(error) => {
                if !failed_before {
                    failures.size_panic = Some(error.clone());
                }
                failures.fail_with(error);
            }
            Failure::Abort { reason, .. } => {
                failures.fail_with(reason.as_ref().unwrap_or(&StreamError::Aborted));
            }
        }
        failures.sent += 1;
        failures.messages.push_back(ControllerMsg {
            after: self.accepted(),
            commands: self.0.commands.load(Ordering::Acquire),
            failure,
        });
        drop(failures);
        self.0.task.wake();
        Ok(failed_before)
    }

    /// The next failure for the task to handle. Without one, the task is woken when it comes.
    pub(super) fn next_failure(&self, cx: &mut Context<'_>) -> Option<ControllerMsg> {
        let next = || self.0.failures.lock().messages.pop_front();
        next().or_else(|| {
            self.0.task.register(cx.waker());
            // Checked again because a message may have come before the waker was in place.
            next()
        })
    }

    /// How many errors and aborts have been sent.
    pub(super) fn failures(&self) -> u64 {
        self.0.failures.lock().sent
    }

    pub(super) fn size_panic(&self) -> Option<StreamError> {
        self.0.failures.lock().size_panic.clone()
    }

    /// Fails the stream with the error of a sink call, for a task that has handled this many failures.
    /// Returns false if there are more, which came first.
    pub(super) fn sink_failed(&self, error: &StreamError, handled: u64) -> bool {
        let mut failures = self.0.failures.lock();
        let first = failures.sent == handled;
        if first {
            failures.fail_with(error);
        }
        first
    }

    /// Lets go of the failure, whose state the stream has by now.
    pub(super) fn stream_ended(&self) {
        // Bound to a name so that it drops after the lock is released, because that runs user code.
        let _failing = mem::replace(&mut self.0.failures.lock().failing, Failing::Over);
    }

    /// Refuses failures from now on. Those that the task has not handled are dropped with the result.
    pub(super) fn task_ended(&self) -> VecDeque<ControllerMsg> {
        let mut failures = self.0.failures.lock();
        failures.task_gone = true;
        failures.fail_with(&StreamError::TaskDropped);
        mem::take(&mut failures.messages)
    }
}

/// How a [`WritableSink`](super::WritableSink) errors its stream, and learns that it has been aborted.
///
/// A clone can be kept outside the sink.
#[derive(Clone)]
pub struct WritableStreamDefaultController {
    requests: Requests,
    abort: AbortController,
}

debug_by_name!(WritableStreamDefaultController);

impl WritableStreamDefaultController {
    pub(super) fn new(requests: Requests) -> Self {
        Self {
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
        let _task_gone = self.requests.send(Failure::Error(error));
    }

    /// What the stream has failed with or is about to, if it has not ended yet.
    pub(crate) fn failure(&self) -> Option<StreamError> {
        self.requests.failure()
    }

    /// The error of a `size()` panic that failed the stream, also once the stream has ended.
    pub(crate) fn size_panic(&self) -> Option<StreamError> {
        self.requests.size_panic()
    }

    pub(super) fn send_abort(
        &self,
        reason: Option<StreamError>,
        completion: Completion,
    ) -> StreamResult<bool> {
        self.requests.send(Failure::Abort { reason, completion })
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
