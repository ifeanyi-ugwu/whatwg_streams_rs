use super::super::platform::{MaybeSend, PlatformBoxFutureStatic, SharedPtr};
use super::super::shared::{REQUESTS_PER_POLL, StreamResult};
use super::controller::{ControllerMsg, SharedState, StreamEnd};
use super::{
    CancelRequest, ReadCompletion, ReadableSource, ReadableStreamDefaultController, StreamCommand,
    StreamError, StreamState,
};
use futures::{
    channel::{mpsc::UnboundedReceiver, oneshot},
    future::{Either, poll_fn, select},
    pin_mut,
    stream::StreamExt,
};
use std::{
    collections::VecDeque,
    future::Future,
    task::{Context, Poll},
};

struct QueuedChunk<T> {
    chunk: T,
    size: usize,
    /// How many chunks came before it, so that one which comes back finds its place among the others.
    place: u64,
}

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
    command_rx: UnboundedReceiver<StreamCommand<T>>,
    controller: ReadableStreamDefaultController<T>,
    shared: SharedPtr<SharedState<T>>,

    /// Taken from the inbox and still to be applied.
    next_message: Option<ControllerMsg<T>>,
    /// Taken from `command_rx` and still to be handled, once this many messages have been applied.
    next_command: Option<(u64, StreamCommand<T>)>,
    /// How many messages have been applied.
    applied: u64,
    /// How many more messages and commands this poll may handle.
    budget: usize,

    state: StreamState,
    queue: VecDeque<QueuedChunk<T>>,
    pending_reads: VecDeque<ReadCompletion<T>>,
    next_place: u64,
    /// The place of the chunk that a read got last.
    last_place: u64,

    /// Absent while a `source_call` or the `cancel_call` has it, and once a failure of `start()` or
    /// `pull()` has taken effect.
    source: Option<Source>,
    /// `start()` or `pull()` has failed. The error has its place among the controller calls, and a
    /// `cancel()` that came before it still calls the source.
    source_failed: bool,
    /// The `start()` or `pull()` in flight.
    source_call: Option<PlatformBoxFutureStatic<(Source, StreamResult<()>)>>,
    /// Dropping this stops the `source_call`, which then returns the source.
    source_call_guard: Option<oneshot::Sender<()>>,
    /// A cancel waiting for the source to come back.
    cancel_request: Option<CancelRequest>,
    cancel_call: Option<PlatformBoxFutureStatic<()>>,

    /// Edge-triggered pull request, mirroring the spec's
    /// ReadableStreamDefaultControllerCallPullIfNeeded. Armed at each spec call site (after start,
    /// after an enqueue, after a read's pull steps), and when a ready() starts to wait, and consumed when the gate services it. Without
    /// this, a level-triggered `desired_size > 0` gate re-pulls forever on a source whose pull()
    /// enqueues nothing (busy loop). Starts armed for the post-start pull.
    needs_pull: bool,
    /// How the stream ends once its queue has drained. Set by a close(), or an
    /// error_once_drained(), requested while the queue still holds chunks. The spec keeps a closing
    /// stream "readable" until the queue drains, so a controller.error() in that window still
    /// errors the stream. The transition is deferred until the read that empties the queue.
    pending_end: Option<StreamResult<()>>,
    /// cancel() or error() discarded the queue, and a chunk that a read gives back belongs to it.
    queue_discarded: bool,
    /// Set once every handle is gone, to the number of messages posted by then.
    handles_dropped_after: Option<u64>,
}

impl<T, Source> ReadableStreamTask<T, Source>
where
    T: MaybeSend + 'static,
    Source: ReadableSource<T>,
{
    pub(super) fn new(
        mut source: Source,
        command_rx: UnboundedReceiver<StreamCommand<T>>,
        controller: ReadableStreamDefaultController<T>,
    ) -> Self {
        let (guard, cancelled) = oneshot::channel();
        let mut ctrl = controller.clone();
        let start = Box::pin(async move {
            let result = unless_cancelled(source.start(&mut ctrl), cancelled).await;
            (source, result)
        });
        Self {
            command_rx,
            shared: controller.shared.clone(),
            controller,
            next_message: None,
            next_command: None,
            applied: 0,
            budget: 0,
            state: StreamState::Readable,
            queue: VecDeque::new(),
            pending_reads: VecDeque::new(),
            next_place: 0,
            last_place: 0,
            source: None,
            source_failed: false,
            source_call: Some(start),
            source_call_guard: Some(guard),
            cancel_request: None,
            cancel_call: None,
            needs_pull: true,
            pending_end: None,
            queue_discarded: false,
            handles_dropped_after: None,
        }
    }

    pub(super) async fn run(mut self) {
        poll_fn(|cx| self.poll(cx)).await
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.budget = REQUESTS_PER_POLL;
        self.handle_requests(cx);
        if self.is_abandoned() {
            return self.finish();
        }

        self.poll_source_call(cx);
        if self.source_failed && self.state != StreamState::Readable && !self.is_cancelling() {
            self.source = None;
        }
        self.poll_cancel(cx);
        if self.is_abandoned() {
            return self.finish();
        }

        if self.start_pull_if_needed() {
            self.poll_source_call(cx);
            if self.source_call.is_none() {
                // The pull settled at once. Yield before the next one, so that a source which is
                // always ready does not starve the executor.
                cx.waker().wake_by_ref();
            }
        }
        if self.budget == 0 {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    /// Nobody can read any more. A cancel that was requested first still runs to its end.
    fn is_abandoned(&self) -> bool {
        let dropped = self.handles_dropped_after;
        dropped.is_some_and(|after| after <= self.applied) && !self.is_cancelling()
    }

    fn is_cancelling(&self) -> bool {
        self.cancel_request.is_some() || self.cancel_call.is_some()
    }

    fn ended(&self) -> Option<StreamEnd> {
        match self.state {
            StreamState::Readable => None,
            StreamState::Closed if self.is_cancelling() => Some(StreamEnd::Cancelling),
            StreamState::Closed => Some(StreamEnd::Closed),
            StreamState::Errored => Some(StreamEnd::Errored),
        }
    }

    /// Ends the task, which drops the source. Closing tells a controller kept outside it.
    fn finish(&mut self) -> Poll<()> {
        if self.state == StreamState::Readable {
            self.close();
        }
        Poll::Ready(())
    }

    /// Applies the controller calls and the readers' calls in the order they were made, as far as the
    /// budget goes.
    fn handle_requests(&mut self, cx: &mut Context<'_>) {
        while self.budget > 0 {
            // The message comes first: whatever a thread sent before it is then in the channel, and
            // carries a lower number.
            if self.next_message.is_none() {
                self.next_message = self.shared.next_message(cx);
            }
            if self.next_command.is_none() && self.handles_dropped_after.is_none() {
                match self.command_rx.poll_next_unpin(cx) {
                    Poll::Ready(Some(command)) => {
                        let after = match &command {
                            StreamCommand::Read { after, .. }
                            | StreamCommand::ReleaseReads { after, .. } => *after,
                            StreamCommand::CancelBytes { .. } => self.shared.posted(),
                        };
                        self.next_command = Some((after, command));
                    }
                    Poll::Ready(None) => self.handles_dropped_after = Some(self.shared.posted()),
                    Poll::Pending => {}
                }
            }
            let applied = self.applied;
            let can_overtake = self.can_overtake();
            if let Some((_, command)) = self
                .next_command
                .take_if(|(after, _)| *after <= applied || can_overtake)
            {
                self.handle_command(command);
            } else if let Some(message) = self.next_message.take() {
                self.applied += 1;
                self.apply(message);
            } else if self.next_command.is_none() {
                break;
            }
            self.budget -= 1;
        }
    }

    /// Whether the next command can go ahead of the messages posted before it.
    ///
    /// A read takes the first chunk of the queue. Only an error or a cancel can keep that from it, or a
    /// chunk that comes back. Without this it would wait for every chunk that a fast producer had enqueued before it.
    fn can_overtake(&self) -> bool {
        matches!(self.next_command, Some((_, StreamCommand::Read { .. })))
            && !self.queue.is_empty()
            && !self.shared.is_error_requested()
            && !self.shared.is_cancel_requested()
            && !matches!(self.next_message, Some(ControllerMsg::Unread { .. }))
            && !self.shared.is_chunk_returning()
    }

    fn handle_command(&mut self, command: StreamCommand<T>) {
        match command {
            StreamCommand::Read { completion, .. } => self.read(completion),
            StreamCommand::ReleaseReads { reader, .. } => {
                if self.state == StreamState::Readable {
                    reader.settle(Err(StreamError::ReaderReleased));
                    reader.wake();
                }
                for completion in self.pending_reads.drain(..) {
                    let _ = completion.send(Err(StreamError::ReaderReleased));
                }
            }
            StreamCommand::CancelBytes { request, .. } => self.cancel(request),
        }
    }

    fn apply(&mut self, message: ControllerMsg<T>) {
        match message {
            ControllerMsg::Enqueue { chunk, size } => {
                // A cancel() or an error ended the stream after enqueue() had accepted the chunk, and
                // discarded the queue. A close() cannot have come first, because enqueue() refuses a
                // chunk from then on.
                if self.state != StreamState::Readable {
                    self.shared.uncount(size);
                    return;
                }
                let place = self.next_place;
                self.next_place += 1;
                if let Some(chunk) = self.offer_to_waiting_read(chunk, place) {
                    self.queue.push_back(QueuedChunk { chunk, size, place });
                    self.queue_changed();
                } else {
                    self.shared.uncount(size);
                }
                // Enqueue re-arms the pull (spec: enqueue calls CallPullIfNeeded). This is what lets
                // an autonomous source pull again after enqueueing while a pull was in flight — the
                // analogue of [[pullAgain]].
                self.needs_pull = true;
            }
            ControllerMsg::Close => self.end_once_drained(Ok(())),
            ControllerMsg::ErrorOnceDrained(err) => self.end_once_drained(Err(err)),
            ControllerMsg::Error(err) => self.error(err),
            ControllerMsg::Cancel(request) => self.cancel(request),
            ControllerMsg::Unread { chunk, place } => {
                self.unread(chunk, place.unwrap_or(self.last_place));
            }
            ControllerMsg::ReportEnd(report) => {
                let _ = report.send(self.ended());
            }
            ControllerMsg::ReadyWaiting => self.needs_pull = true,
        }
    }

    fn read(&mut self, completion: ReadCompletion<T>) {
        // A read abandoned before it got here must neither take a chunk nor count as demand.
        if completion.is_canceled() {
            return;
        }
        // The queue comes first, because a stream that ended once it had drained can still hold a
        // chunk that an abandoned read gave back.
        let Some(QueuedChunk { chunk, size, place }) = self.queue.pop_front() else {
            match self.state {
                StreamState::Closed => {
                    let _ = completion.send(Ok(None));
                }
                StreamState::Errored => {
                    let _ = completion.send(Err(self.shared.stored_error()));
                }
                StreamState::Readable => {
                    // Reads that time out during a long pull would otherwise pile up until it ends.
                    // Checked only when the queue is about to grow, which keeps the cost per read
                    // low.
                    if self.pending_reads.len() == self.pending_reads.capacity() {
                        self.pending_reads.retain(|read| !read.is_canceled());
                    }
                    self.pending_reads.push_back(completion);
                    self.needs_pull = true;
                }
            }
            return;
        };
        if let Err(Ok(Some((chunk, place)))) = completion.send(Ok(Some((chunk, place)))) {
            self.queue.push_front(QueuedChunk { chunk, size, place });
            return;
        }
        self.last_place = place;
        self.shared.uncount(size);
        self.queue_changed();
        // A read's pull steps re-arm the pull (spec: PullSteps calls CallPullIfNeeded), whether it
        // dequeued or parked as a pending read.
        self.needs_pull = true;
        // Draining the last chunk of a stream that was closing finalizes the deferred close (spec:
        // the queue is empty, so ReadableStreamClose runs).
        if !self.queue.is_empty() {
            return;
        }
        if let Some(end) = self.pending_end.take() {
            self.end(end);
        }
    }

    fn end_once_drained(&mut self, end: StreamResult<()>) {
        if self.state != StreamState::Readable {
            return;
        }
        if self.queue.is_empty() {
            self.end(end);
        } else if self.pending_end.is_none() {
            // No read is waiting here, or it would have taken a chunk from the queue.
            self.pending_end = Some(end);
        }
    }

    fn end(&mut self, end: StreamResult<()>) {
        match end {
            Ok(()) => self.close(),
            Err(err) => self.set_errored(err),
        }
    }

    /// Takes back a chunk that a read had been given.
    fn unread(&mut self, chunk: T, place: u64) {
        if self.queue_discarded {
            return;
        }
        if let Some(chunk) = self.offer_to_waiting_read(chunk, place) {
            let size = self.shared.measure(&chunk);
            self.shared.count(size);
            let index = self.queue.partition_point(|queued| queued.place < place);
            self.queue.insert(index, QueuedChunk { chunk, size, place });
            self.queue_changed();
        }
    }

    /// Hands the chunk to the oldest read still waiting. Returns it if there is none.
    fn offer_to_waiting_read(&mut self, mut chunk: T, place: u64) -> Option<T> {
        while let Some(completion) = self.pending_reads.pop_front() {
            match completion.send(Ok(Some((chunk, place)))) {
                Err(Ok(Some((returned, _)))) => chunk = returned,
                _ => {
                    self.last_place = place;
                    return None;
                }
            }
        }
        Some(chunk)
    }

    fn cancel(&mut self, request: CancelRequest) {
        // Even a closed stream can hold a chunk that an abandoned read gave back, or get one later.
        self.discard_queue();
        // Spec ReadableStreamCancel: a closed stream resolves with undefined,
        // an errored stream rejects with the stored error — in both cases
        // without running the controller's cancel steps.
        match self.state {
            StreamState::Closed => {
                let _ = request.completion.send(Ok(()));
            }
            StreamState::Errored => {
                let _ = request.completion.send(Err(self.shared.stored_error()));
            }
            StreamState::Readable => {
                self.close();
                self.cancel_request = Some(request);
                self.source_call_guard = None;
            }
        }
    }

    /// Spec ReadableStreamClose.
    fn close(&mut self) {
        self.pending_end = None;
        self.state = StreamState::Closed;
        self.shared.set_closed();
        for completion in self.pending_reads.drain(..) {
            let _ = completion.send(Ok(None));
        }
    }

    /// Spec ReadableStreamDefaultControllerError. The first error wins, and a stream that is still
    /// closing counts as readable (the terminate()-then-throw case).
    fn error(&mut self, err: StreamError) {
        if self.state != StreamState::Readable {
            self.shared.error_ignored();
            return;
        }
        self.discard_queue();
        self.set_errored(err);
    }

    fn set_errored(&mut self, err: StreamError) {
        self.pending_end = None;
        self.state = StreamState::Errored;
        self.shared.set_errored(err.clone());
        for completion in self.pending_reads.drain(..) {
            let _ = completion.send(Err(err.clone()));
        }
    }

    fn discard_queue(&mut self) {
        self.queue_discarded = true;
        for QueuedChunk { size, .. } in self.queue.drain(..) {
            self.shared.uncount(size);
        }
        self.queue_changed();
    }

    fn queue_changed(&self) {
        self.shared.set_readable_chunks(self.queue.len());
    }

    fn poll_source_call(&mut self, cx: &mut Context<'_>) {
        let Some(call) = self.source_call.as_mut() else {
            return;
        };
        if let Poll::Ready((source, result)) = call.as_mut().poll(cx) {
            self.source_call = None;
            self.source_call_guard = None;
            self.source = Some(source);
            if let Err(err) = result {
                self.source_failed = true;
                self.controller.error(err);
            }
            self.handle_requests(cx);
        }
    }

    fn poll_cancel(&mut self, cx: &mut Context<'_>) {
        if self.source_call.is_some() {
            return;
        }
        if let Some(CancelRequest { reason, completion }) = self.cancel_request.take() {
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
        }
    }

    /// Spec ReadableStreamDefaultControllerCallPullIfNeeded. Returns whether a pull started.
    ///
    /// Only an armed request leads here, never merely a desired_size that stays positive, so a
    /// source whose pull() enqueues nothing is pulled exactly once, not in a busy loop.
    fn start_pull_if_needed(&mut self) -> bool {
        // A close(), an error or a cancel() may be among the requests that this poll has not got to.
        if self.budget == 0 {
            return false;
        }
        // A closing stream stays "readable" while its queue drains, but pull() must not fire once
        // close() has been requested (spec ShouldCallPull → false when closeRequested).
        if !self.needs_pull
            || self.state != StreamState::Readable
            || self.pending_end.is_some()
            || self.source_call.is_some()
        {
            return false;
        }
        self.needs_pull = false;
        self.pending_reads.retain(|read| !read.is_canceled());
        let has_room = self.shared.desired_size().unwrap_or(0) > 0;
        let is_awaited = !self.pending_reads.is_empty()
            || (self.queue.is_empty() && self.shared.is_ready_awaited());
        if !has_room && !is_awaited {
            return false;
        }
        let Some(mut source) = self.source.take() else {
            return false;
        };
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
