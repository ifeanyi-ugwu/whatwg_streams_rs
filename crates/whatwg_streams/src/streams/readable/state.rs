use super::super::platform::{BoxedStrategy, SharedPtr};
use super::super::shared::{
    REQUESTS_PER_POLL, Release, SizePanicked, StreamResult, WakerSet, WakerSlot, remaining_capacity,
};
use super::{CancelRequest, StreamError};
use futures::{channel::oneshot, future::poll_fn, task::AtomicWaker};
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    mem,
    task::{Context, Poll, Waker},
};

/// A chunk on its way to a read.
pub(super) struct Delivered<T> {
    pub(super) chunk: T,
    /// How many chunks came before it, so that one which comes back finds its place among the others.
    place: u64,
    /// What `size()` said of it. `None` if it went to a waiting read unmeasured.
    size: Option<usize>,
}

type ReadResult<T> = StreamResult<Option<Delivered<T>>>;
type ReadCompletion<T> = oneshot::Sender<ReadResult<T>>;
pub(super) type ReadOutcome<T> = oneshot::Receiver<ReadResult<T>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamEnd {
    /// By its controller, or because nobody was left to read.
    Closed,
    /// By a `cancel()` that has yet to settle.
    Cancelling,
    Errored,
}

enum State {
    Readable,
    Closed,
    Errored(StreamError),
}

struct QueuedChunk<T> {
    chunk: T,
    size: usize,
    place: u64,
}

struct Inner<T> {
    state: State,
    /// How the stream ends once its queue has drained. Set by a `close()`, or an
    /// `error_once_drained()`, called while chunks are queued. The spec keeps a closing stream
    /// "readable" until then, so an `error()` in that window still errors it.
    pending_end: Option<StreamResult<()>>,
    queue: VecDeque<QueuedChunk<T>>,
    /// Chunks that reads gave back without a size, in the order of their places. The task measures
    /// them, so that `size()` never runs inside a destructor.
    unmeasured: VecDeque<(u64, T)>,
    /// The place of the chunk that the task has taken out to measure. No later chunk may be read
    /// before it is back.
    measuring: Option<u64>,
    /// Reads that wait, oldest first. While there is one, nothing can be handed to it: the queue is
    /// empty, or what is in it waits behind `measuring`.
    reads: VecDeque<ReadCompletion<T>>,
    /// Total size of the chunks in `queue`. Wider than one size, so the sum stays exact.
    queued_size: u128,
    next_place: u64,
    /// The place of the chunk that a read got last.
    last_place: u64,
    /// Reads in a row that had their answer at once.
    ready_at_once: usize,
    /// `cancel()` has been called. It says nothing about a stream that had closed or errored before.
    cancel_requested: bool,
    /// The source's `cancel()` is to be run, or is running.
    cancelling: bool,
    /// The request the task has yet to take.
    cancel_request: Option<CancelRequest>,
    /// `cancel()` or `error()` discarded the queue, and a chunk that a read gives back belongs to it.
    queue_discarded: bool,
    /// Edge-triggered pull request, mirroring the spec's
    /// ReadableStreamDefaultControllerCallPullIfNeeded. A level-triggered `desired_size > 0` would
    /// pull without end a source whose `pull()` enqueues nothing.
    needs_pull: bool,
    /// How many `ready()` futures are waiting.
    ready_waiting: usize,
    task_gone: bool,
}

/// What a change leaves to do once the lock is released. A waker or a destructor can come back to
/// the stream.
struct Effects<T> {
    /// The first of these has a place of its own: it is nearly always the only one, and a `Vec`
    /// would allocate for every chunk.
    delivery: Option<(ReadCompletion<T>, ReadResult<T>)>,
    more_deliveries: Vec<(ReadCompletion<T>, ReadResult<T>)>,
    abandoned_reads: Vec<ReadCompletion<T>>,
    dropped: Vec<T>,
    /// Errors that the stream did not keep. An error is user code, and so is its destructor.
    errors: Vec<StreamError>,
    cancels: Vec<(oneshot::Sender<StreamResult<()>>, StreamResult<()>)>,
    wake_task: bool,
    wake_ready: bool,
    wake_closed: bool,
    shrank: bool,
}

impl<T> Default for Effects<T> {
    fn default() -> Self {
        Self {
            delivery: None,
            more_deliveries: Vec::new(),
            abandoned_reads: Vec::new(),
            dropped: Vec::new(),
            errors: Vec::new(),
            cancels: Vec::new(),
            wake_task: false,
            wake_ready: false,
            wake_closed: false,
            shrank: false,
        }
    }
}

impl<T> Effects<T> {
    fn send(&mut self, read: ReadCompletion<T>, result: ReadResult<T>) {
        match self.delivery {
            None => self.delivery = Some((read, result)),
            Some(_) => self.more_deliveries.push((read, result)),
        }
    }
}

impl<T> Inner<T> {
    /// Whether a chunk is still to be read.
    fn holds_chunks(&self) -> bool {
        !self.queue.is_empty() || !self.unmeasured.is_empty() || self.measuring.is_some()
    }

    /// Whether the stream is closing, closed or errored, and takes no more chunks.
    fn is_unusable(&self) -> bool {
        !matches!(self.state, State::Readable)
            || self.pending_end.is_some()
            || self.cancel_requested
    }

    /// What a call that needs the task gets once it is gone.
    fn error_without_task(&self) -> StreamError {
        match &self.state {
            State::Errored(error) => error.clone(),
            State::Readable | State::Closed => StreamError::TaskDropped,
        }
    }

    /// Which end the stream has come to or is coming to, as a refused controller call reports it.
    fn refusal(&self) -> Option<StreamError> {
        match self.state {
            State::Errored(_) => Some(StreamError::Errored),
            State::Closed => Some(StreamError::Closed),
            State::Readable if self.pending_end.is_some() => Some(StreamError::Closing),
            State::Readable => self.task_gone.then_some(StreamError::TaskDropped),
        }
    }

    /// Takes the reads that have been dropped off the front of the line.
    fn purge_abandoned_reads(&mut self, effects: &mut Effects<T>) {
        while self.reads.front().is_some_and(|read| read.is_canceled()) {
            effects.abandoned_reads.extend(self.reads.pop_front());
        }
    }

    /// Takes every dropped read out of the line.
    fn purge_all_abandoned_reads(&mut self, effects: &mut Effects<T>) {
        // Rebuilding the line allocates, and there is rarely anything to take out.
        if !self.reads.iter().any(|read| read.is_canceled()) {
            return;
        }
        for read in mem::take(&mut self.reads) {
            if read.is_canceled() {
                effects.abandoned_reads.push(read);
            } else {
                self.reads.push_back(read);
            }
        }
    }

    /// The next chunk in order, unless it has to wait for one that is being measured.
    fn take_chunk(&mut self, effects: &mut Effects<T>) -> Option<Delivered<T>> {
        let queued = self.queue.front().map(|queued| queued.place);
        let returned = self.unmeasured.front().map(|(place, _)| *place);
        let next = queued.into_iter().chain(returned).min()?;
        if self.measuring.is_some_and(|measured| measured < next) {
            return None;
        }
        if queued == Some(next) {
            let QueuedChunk { chunk, size, place } = self.queue.pop_front()?;
            self.queued_size -= size as u128;
            effects.shrank = true;
            let size = Some(size);
            Some(Delivered { chunk, place, size })
        } else {
            let (place, chunk) = self.unmeasured.pop_front()?;
            let size = None;
            Some(Delivered { chunk, place, size })
        }
    }

    fn deliver(&mut self, chunk: Delivered<T>, effects: &mut Effects<T>) {
        let Some(read) = self.reads.pop_front() else {
            return;
        };
        self.last_place = chunk.place;
        // A read's pull steps ask for more, as an enqueue does (spec PullSteps).
        self.needs_pull = true;
        effects.wake_task = true;
        effects.send(read, Ok(Some(chunk)));
    }

    /// Hands chunks to waiting reads, oldest first, and ends a stream that has drained.
    fn serve(&mut self, effects: &mut Effects<T>) {
        loop {
            self.purge_abandoned_reads(effects);
            if self.reads.is_empty() {
                break;
            }
            let Some(chunk) = self.take_chunk(effects) else {
                break;
            };
            self.deliver(chunk, effects);
        }
        if self.holds_chunks() {
            effects.wake_ready = true;
            return;
        }
        match self.state {
            State::Readable => {
                if let Some(end) = self.pending_end.take() {
                    self.end(end, effects);
                }
            }
            // Chunks that came back kept these reads from their end of stream.
            State::Closed | State::Errored(_) => self.finish_reads(effects),
        }
    }

    /// Tells every waiting read how the stream ended.
    fn finish_reads(&mut self, effects: &mut Effects<T>) {
        for read in self.reads.drain(..) {
            let end = match &self.state {
                State::Errored(error) => Err(error.clone()),
                State::Readable | State::Closed => Ok(None),
            };
            effects.send(read, end);
        }
    }

    /// Spec ReadableStreamClose and ReadableStreamError.
    fn end(&mut self, end: StreamResult<()>, effects: &mut Effects<T>) {
        if let Some(Err(replaced)) = self.pending_end.take() {
            effects.errors.push(replaced);
        }
        self.state = match end {
            Ok(()) => State::Closed,
            Err(error) => State::Errored(error),
        };
        effects.wake_closed = true;
        effects.wake_ready = true;
        self.finish_reads(effects);
    }

    fn end_once_drained(&mut self, end: StreamResult<()>, effects: &mut Effects<T>) {
        if self.holds_chunks() {
            self.pending_end = Some(end);
        } else {
            self.end(end, effects);
        }
    }

    /// Spec ReadableStreamDefaultControllerError. The first error wins, and a stream that is still
    /// closing counts as readable.
    fn error(&mut self, error: StreamError, effects: &mut Effects<T>) {
        if !matches!(self.state, State::Readable) {
            effects.errors.push(error);
            return;
        }
        self.discard_queue(effects);
        self.end(Err(error), effects);
    }

    fn discard_queue(&mut self, effects: &mut Effects<T>) {
        self.queue_discarded = true;
        let queued = self.queue.drain(..).map(|queued| queued.chunk);
        effects.dropped.extend(queued);
        let returned = self.unmeasured.drain(..).map(|(_, chunk)| chunk);
        effects.dropped.extend(returned);
        self.measuring = None;
        self.queued_size = 0;
        effects.shrank = true;
    }

    fn push(&mut self, chunk: T, place: u64, size: usize) {
        let index = self.queue.partition_point(|queued| queued.place < place);
        self.queue.insert(index, QueuedChunk { chunk, size, place });
        self.queued_size += size as u128;
    }

    /// Takes back a chunk that a read had been given.
    fn give_back(&mut self, returned: Delivered<T>, effects: &mut Effects<T>) {
        let Delivered { chunk, place, size } = returned;
        if self.queue_discarded || self.task_gone {
            effects.dropped.push(chunk);
            return;
        }
        match size {
            Some(size) => self.push(chunk, place, size),
            None => {
                let index = self.unmeasured.partition_point(|(other, _)| *other < place);
                self.unmeasured.insert(index, (place, chunk));
                effects.wake_task = true;
            }
        }
        self.serve(effects);
    }
}

#[derive(Clone, Copy)]
pub(super) struct TaskView {
    pub(super) readable: bool,
    /// The source's `cancel()` is to be run, or is running.
    pub(super) cancelling: bool,
    /// The task has yet to take the request.
    pub(super) cancel_pending: bool,
    /// A read gave a chunk back that is to be measured.
    pub(super) returned: bool,
}

/// What the stream task, the controllers and the readers of one default stream share. Every call
/// takes effect here, under one lock, when it is made. The task only drives the source.
pub(super) struct SharedState<T> {
    /// No lock is held during `size()`, which is user code and may enqueue on this stream or on
    /// another one.
    strategy: BoxedStrategy<T>,
    high_water_mark: usize,
    /// Nothing is woken or dropped under this lock, and `size()` is not called.
    inner: Mutex<Inner<T>>,
    task_waker: AtomicWaker,
    ready_wakers: WakerSet,
    closed_wakers: WakerSet,
    /// Wakes a tee when its branch's queue gets smaller.
    shrink_waker: AtomicWaker,
}

/// Errors the stream if `size()` unwinds through it, and lets the panic go on.
struct FailOnUnwind<'a, T>(&'a SharedState<T>);

impl<T> Drop for FailOnUnwind<'_, T> {
    fn drop(&mut self) {
        self.0.error(StreamError::other(SizePanicked));
    }
}

impl<T> SharedState<T> {
    pub(super) fn new(strategy: BoxedStrategy<T>) -> Self {
        Self {
            high_water_mark: strategy.high_water_mark(),
            strategy,
            inner: Mutex::new(Inner {
                state: State::Readable,
                pending_end: None,
                queue: VecDeque::new(),
                unmeasured: VecDeque::new(),
                measuring: None,
                reads: VecDeque::new(),
                queued_size: 0,
                next_place: 0,
                last_place: 0,
                ready_at_once: 0,
                cancel_requested: false,
                cancelling: false,
                cancel_request: None,
                queue_discarded: false,
                needs_pull: true,
                ready_waiting: 0,
                task_gone: false,
            }),
            task_waker: AtomicWaker::new(),
            ready_wakers: WakerSet::new(),
            closed_wakers: WakerSet::new(),
            shrink_waker: AtomicWaker::new(),
        }
    }

    fn update<R>(&self, change: impl FnOnce(&mut Inner<T>, &mut Effects<T>) -> R) -> R {
        let mut effects = Effects::default();
        let result = change(&mut self.inner.lock(), &mut effects);
        self.apply(effects);
        result
    }

    fn apply(&self, mut effects: Effects<T>) {
        loop {
            // A read that went away between the choice and the delivery gives its chunk back.
            let mut returned = Vec::new();
            let first = effects.delivery.take().into_iter();
            for (read, outcome) in first.chain(effects.more_deliveries.drain(..)) {
                if let Err(Ok(Some(chunk))) = read.send(outcome) {
                    returned.push(chunk);
                }
            }
            for (cancel, result) in effects.cancels.drain(..) {
                let _ = cancel.send(result);
            }
            if effects.wake_task {
                self.task_waker.wake();
            }
            if effects.wake_ready {
                self.ready_wakers.wake_all();
            }
            if effects.wake_closed {
                self.closed_wakers.wake_all();
            }
            if effects.shrank {
                self.shrink_waker.wake();
            }
            if returned.is_empty() {
                return;
            }
            effects = Effects::default();
            let mut inner = self.inner.lock();
            for chunk in returned {
                inner.give_back(chunk, &mut effects);
            }
        }
    }

    fn measure(&self, chunk: &T) -> usize {
        let guard = FailOnUnwind(self);
        let size = self.strategy.size(chunk);
        mem::forget(guard);
        size
    }

    pub(super) fn enqueue(&self, chunk: T) -> StreamResult<()> {
        let handed = self.update(|inner, effects| {
            // A refused chunk is not measured.
            if inner.is_unusable() || inner.task_gone {
                return Err((chunk, inner.refusal()));
            }
            inner.purge_abandoned_reads(effects);
            if inner.reads.is_empty() || inner.holds_chunks() {
                return Ok(Some(chunk));
            }
            let place = inner.next_place;
            inner.next_place += 1;
            let size = None;
            inner.deliver(Delivered { chunk, place, size }, effects);
            Ok(None)
        });
        let chunk = match handed {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return Ok(()),
            Err((_refused, error)) => return Err(error.unwrap_or(StreamError::Closed)),
        };
        let size = self.measure(&chunk);
        self.update(|inner, effects| {
            // Checked again because the stream may have ended meanwhile, even from `size()`.
            if inner.is_unusable() || inner.task_gone {
                return Err((chunk, inner.refusal()));
            }
            let place = inner.next_place;
            inner.next_place += 1;
            inner.push(chunk, place, size);
            inner.needs_pull = true;
            effects.wake_task = true;
            inner.serve(effects);
            Ok(())
        })
        .map_err(|(_refused, error)| error.unwrap_or(StreamError::Closed))
    }

    /// Measures one chunk that a read gave back unmeasured. Returns whether there was one.
    pub(super) fn measure_returned(&self) -> bool {
        if self.inner.lock().unmeasured.is_empty() {
            return false;
        }
        let taken = self.update(|inner, _| {
            // Once the stream has ended no size matters, and reads take the chunk as it is.
            if !matches!(inner.state, State::Readable) {
                return None;
            }
            let (place, chunk) = inner.unmeasured.pop_front()?;
            inner.measuring = Some(place);
            Some((place, chunk))
        });
        let Some((place, chunk)) = taken else {
            return false;
        };
        let size = self.measure(&chunk);
        self.update(|inner, effects| {
            inner.measuring = None;
            if inner.queue_discarded {
                effects.dropped.push(chunk);
                return;
            }
            inner.push(chunk, place, size);
            inner.serve(effects);
        });
        true
    }

    /// A read, which takes its turn now. Also says whether it has to let other tasks run before it
    /// takes what is already there.
    pub(super) fn read(&self) -> StreamResult<(ReadOutcome<T>, bool)> {
        let (completion, outcome) = oneshot::channel();
        let yields = self.update(|inner, effects| {
            if inner.task_gone {
                return Err(inner.error_without_task());
            }
            // `serve` takes dropped reads off the front only. Behind one that still waits, reads that
            // time out would pile up until the pull ends. Checked when the list is about to grow,
            // which keeps the cost per read low.
            if inner.reads.len() == inner.reads.capacity() {
                inner.purge_all_abandoned_reads(effects);
            }
            inner.reads.push_back(completion);
            inner.serve(effects);
            if !inner.reads.is_empty() {
                inner.ready_at_once = 0;
                inner.needs_pull = true;
                effects.wake_task = true;
                return Ok(false);
            }
            let yields = inner.ready_at_once >= REQUESTS_PER_POLL;
            inner.ready_at_once = if yields { 0 } else { inner.ready_at_once + 1 };
            Ok(yields)
        })?;
        Ok((outcome, yields))
    }

    /// Puts a chunk back where it was in the queue.
    pub(super) fn give_back(&self, chunk: Delivered<T>) {
        self.update(|inner, effects| inner.give_back(chunk, effects));
    }

    /// Puts back the chunk that was read last, for the pipe, which reads one chunk at a time.
    pub(super) fn unread(&self, chunk: T) {
        self.update(|inner, effects| {
            let returned = Delivered {
                chunk,
                place: inner.last_place,
                size: None,
            };
            inner.give_back(returned, effects);
        });
    }

    pub(super) fn close(&self) -> StreamResult<()> {
        self.request_end(Ok(()))
    }

    /// Ends the stream once it is empty, unless it is ending or has ended.
    pub(super) fn request_end(&self, end: StreamResult<()>) -> StreamResult<()> {
        self.update(|inner, effects| {
            if inner.is_unusable() || inner.task_gone {
                effects.errors.extend(end.err());
                return Err(inner.refusal().unwrap_or(StreamError::Closed));
            }
            inner.end_once_drained(end, effects);
            effects.wake_task = true;
            Ok(())
        })
    }

    pub(super) fn error(&self, error: StreamError) {
        self.update(|inner, effects| {
            if inner.task_gone {
                effects.errors.push(error);
            } else {
                inner.error(error, effects);
                effects.wake_task = true;
            }
        });
    }

    /// Closes the stream and leaves the source's `cancel()` to the task. Fails if the task is gone.
    pub(super) fn request_cancel(&self, request: CancelRequest) -> StreamResult<()> {
        self.update(|inner, effects| {
            if inner.task_gone {
                effects.errors.extend(request.reason);
                return Err(inner.error_without_task());
            }
            inner.cancel_requested = true;
            // Even a closed stream can hold a chunk that an abandoned read gave back, or get one
            // later.
            inner.discard_queue(effects);
            // Spec ReadableStreamCancel: a closed stream resolves and an errored one rejects with
            // its error, in both cases without running the source's cancel steps.
            let ended = match &inner.state {
                State::Readable => None,
                State::Closed => Some(Ok(())),
                State::Errored(error) => Some(Err(error.clone())),
            };
            match ended {
                Some(result) => {
                    effects.errors.extend(request.reason);
                    effects.cancels.push((request.completion, result));
                }
                None => {
                    inner.cancelling = true;
                    inner.cancel_request = Some(request);
                    inner.end(Ok(()), effects);
                    effects.wake_task = true;
                }
            }
            Ok(())
        })
    }

    /// What the task has to know before it drives the source.
    pub(super) fn view(&self) -> TaskView {
        let inner = self.inner.lock();
        TaskView {
            readable: matches!(inner.state, State::Readable),
            cancelling: inner.cancelling,
            cancel_pending: inner.cancel_request.is_some(),
            returned: !inner.unmeasured.is_empty(),
        }
    }

    pub(super) fn take_cancel_request(&self) -> Option<CancelRequest> {
        self.inner.lock().cancel_request.take()
    }

    pub(super) fn finish_cancel(&self) {
        self.inner.lock().cancelling = false;
    }

    /// Whether `cancel()` has been called.
    pub(super) fn is_cancel_requested(&self) -> bool {
        self.inner.lock().cancel_requested
    }

    pub(super) fn release_reads(&self, reader: &Release) {
        self.update(|inner, effects| {
            if matches!(inner.state, State::Readable) {
                reader.settle(Err(StreamError::ReaderReleased));
            }
            for read in inner.reads.drain(..) {
                let released = Err(StreamError::ReaderReleased);
                effects.send(read, released);
            }
        });
        reader.wake();
    }

    /// Spends the pull request and returns whether to pull (spec ShouldCallPull).
    pub(super) fn start_pull(&self) -> bool {
        self.update(|inner, effects| {
            let open = matches!(inner.state, State::Readable) && inner.pending_end.is_none();
            if !open || !mem::take(&mut inner.needs_pull) {
                return false;
            }
            inner.purge_all_abandoned_reads(effects);
            let has_room = remaining_capacity(self.high_water_mark, inner.queued_size) > 0;
            let is_awaited =
                !inner.reads.is_empty() || (!inner.holds_chunks() && inner.ready_waiting > 0);
            has_room || is_awaited
        })
    }

    /// Closes a stream that nobody is left to read.
    pub(super) fn abandon(&self) {
        self.update(|inner, effects| {
            if matches!(inner.state, State::Readable) {
                inner.end(Ok(()), effects);
            }
        });
    }

    /// Called however the stream task ends. One that ends with the stream still open died early:
    /// it panicked, or its runtime dropped it.
    pub(super) fn task_ended(&self) {
        let cancel = self.update(|inner, effects| {
            if matches!(inner.state, State::Readable) {
                inner.end(Err(StreamError::TaskDropped), effects);
            }
            inner.task_gone = true;
            inner.discard_queue(effects);
            inner.cancel_request.take()
        });
        drop(cancel);
        drop(self.task_waker.take());
    }

    pub(super) fn register_task(&self, waker: &Waker) {
        self.task_waker.register(waker);
    }

    /// Wakes `waker` once, the next time a chunk stops counting as queued.
    pub(super) fn wake_on_shrink(&self, waker: &Waker) {
        self.shrink_waker.register(waker);
    }

    /// The error the stream has failed with.
    pub(super) fn failure(&self) -> Option<StreamError> {
        self.outcome()?.err()
    }

    /// How the stream has ended. `None` if it is still readable, or if its task is gone.
    pub(super) fn ended(&self) -> Option<StreamEnd> {
        let inner = self.inner.lock();
        if inner.task_gone {
            return None;
        }
        match inner.state {
            State::Readable => None,
            State::Closed if inner.cancelling => Some(StreamEnd::Cancelling),
            State::Closed => Some(StreamEnd::Closed),
            State::Errored(_) => Some(StreamEnd::Errored),
        }
    }

    /// `None` while the stream is still readable.
    fn outcome(&self) -> Option<StreamResult<()>> {
        match &self.inner.lock().state {
            State::Readable => None,
            State::Closed => Some(Ok(())),
            State::Errored(error) => Some(Err(error.clone())),
        }
    }

    pub(super) fn closed(
        self: &SharedPtr<Self>,
    ) -> impl Future<Output = StreamResult<()>> + use<T> {
        let state = self.clone();
        let waiter = state.closed_wakers.slot();
        poll_fn(move |cx| waiter.poll_until(cx, || state.outcome()))
    }

    pub(super) fn ready_waiter(&self) -> WakerSlot {
        self.ready_wakers.slot()
    }

    pub(super) fn poll_ready(
        &self,
        waiter: &WakerSlot,
        cx: &mut Context<'_>,
    ) -> Poll<StreamResult<()>> {
        waiter.poll_until(cx, || {
            // A stream that errored once drained can still hold a chunk that an abandoned read gave
            // back.
            let holds_chunks = self.inner.lock().holds_chunks();
            holds_chunks.then_some(Ok(())).or_else(|| self.outcome())
        })
    }

    /// Makes a waiting `ready()` count as demand, until [`stop_ready_wait`](Self::stop_ready_wait).
    pub(super) fn start_ready_wait(&self) {
        self.update(|inner, effects| {
            inner.ready_waiting += 1;
            inner.needs_pull = true;
            effects.wake_task = true;
        });
    }

    pub(super) fn stop_ready_wait(&self) {
        self.inner.lock().ready_waiting -= 1;
    }

    pub(super) fn is_unusable(&self) -> bool {
        self.inner.lock().is_unusable()
    }

    pub(super) fn desired_size(&self) -> Option<isize> {
        // Spec ReadableStreamDefaultControllerGetDesiredSize: errored is null, closed is 0, else the
        // mark less the queued size. A stream that is closing keeps that until it has drained.
        let inner = self.inner.lock();
        match inner.state {
            State::Errored(_) => None,
            State::Closed => Some(0),
            State::Readable => Some(remaining_capacity(self.high_water_mark, inner.queued_size)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::CountQueuingStrategy;

    /// The oldest read still waits, so nothing takes the dropped ones off the front of the line.
    #[test]
    fn dropped_reads_do_not_pile_up_behind_one_that_waits() {
        let state = SharedState::<u32>::new(Box::new(CountQueuingStrategy::new(0)));
        let _waiting = state.read().unwrap();
        for _ in 0..1_000 {
            drop(state.read().unwrap());
        }
        let in_line = state.inner.lock().reads.len();
        assert!(in_line < 100, "{in_line} reads in line");
    }
}
