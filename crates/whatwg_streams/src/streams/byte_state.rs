use super::platform::SharedPtr;
use super::{
    error::StreamError,
    shared::{REQUESTS_PER_POLL, Release, StreamResult, WakerSet, WakerSlot, remaining_capacity},
};
use bytes::{Bytes, BytesMut};
use futures::{future::poll_fn, task::AtomicWaker};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    iter, mem,
    task::{Context, Poll, Waker, ready},
};

/// What the task, the controllers and the readers of one byte stream all share.
///
/// Everything that describes the stream is behind one lock, so that each call takes effect whole:
/// a chunk goes to a waiting read, or back into the queue, with no moment in between.
///
/// No waker is woken and no chunk is dropped under that lock. Either can run user code that calls
/// back into the stream.
///
/// The one other lock taken under it is that of a tee branch of this stream, to borrow a buffer and to
/// give it back. A branch never takes its source's lock under its own.
pub(crate) struct ByteStreamState {
    inner: Mutex<ByteInner>,
    ready_wakers: WakerSet,
    closed_wakers: WakerSet,
    /// Wakes a tee when its branch's queue gets smaller.
    shrink_waker: AtomicWaker,
}

enum State {
    Readable,
    /// `close()` was called with bytes still queued. The spec keeps such a stream "readable" until
    /// the queue is empty, which is why it can still be errored or cancelled.
    Closing,
    /// The queue can still hold bytes here: those an abandoned read gave back.
    Closed,
    Errored(StreamError),
}

struct ByteInner {
    state: State,
    high_water_mark: usize,
    /// Bytes that came back from abandoned reads, by `place`, and then bytes that no read has been
    /// given yet.
    queue: VecDeque<Chunk>,
    /// The bytes in `queue`. Chunks can share memory, so the sum can exceed a `usize`.
    queued: u64,

    next_read: u64,
    /// The place of the chunk that a read got last.
    last_place: Option<(u64, usize)>,
    /// Reads still waiting for bytes, oldest first.
    waiting: BTreeMap<u64, WaitingRead>,
    /// Reads that were waiting and whose bytes have come, until they are polled again.
    delivered: BTreeMap<u64, Delivery>,
    /// How many reads have had their bytes when they were first polled, since one last had to wait. A
    /// loop of such reads never lets go of its thread, and a producer on another thread can keep it going.
    ready_at_once: usize,
    /// How many `ready()` futures are waiting. They count as demand, as waiting reads do.
    ready_waiting: usize,

    started: bool,
    cancelled: bool,
    /// The cancel closed the stream, so the source is still to be told.
    cancel_source: bool,
    /// Set wherever the spec runs CallPullIfNeeded, and cleared when the task acts on it. A pull
    /// that produces nothing leaves it unset, which is what stops an idle source from being pulled
    /// in a loop.
    needs_pull: bool,
    task: Option<Waker>,
}

struct Chunk {
    bytes: Bytes,
    /// The read the bytes were first given to, and how far into its bytes these begin. Reads are
    /// given bytes in the order of their ids, so this is also the order of the stream.
    place: Option<(u64, usize)>,
}

impl Chunk {
    /// Takes the first `len` bytes off.
    fn split_to(&mut self, len: usize) -> Self {
        let first = Self {
            bytes: self.bytes.split_to(len),
            place: self.place,
        };
        if let Some((_, offset)) = &mut self.place {
            *offset += len;
        }
        first
    }
}

/// How much a read can take.
#[derive(Clone, Copy)]
enum Extent {
    /// One chunk, whole.
    Chunk,
    /// Up to this many bytes, across chunks if they are queued already.
    Bytes(usize),
}

impl Extent {
    fn max(self) -> usize {
        match self {
            Self::Chunk => usize::MAX,
            Self::Bytes(max) => max,
        }
    }
}

struct WaitingRead {
    extent: Extent,
    buffer: ReadBuffer,
    waker: Option<Waker>,
}

/// The buffer that a waiting `read_owned()` brought with it.
enum ReadBuffer {
    /// Another kind of read, or the source never gave the buffer back.
    None,
    Held(BytesMut),
    /// The source is filling it, through a `ByobRequest`.
    Lent,
    /// The read is a byte tee's, which has no buffer of its own: the source is lent that of a read
    /// waiting on a branch, when it asks.
    Tee {
        branches: [SharedPtr<ByteStreamState>; 2],
        /// Whose buffer the source has.
        loan: Option<Loan>,
    },
}

/// A buffer of a tee branch's read.
#[derive(Clone, Copy)]
pub(crate) struct Loan {
    /// 0 or 1, in the order that `tee()` returned the branches.
    pub(crate) branch: usize,
    pub(crate) read: u64,
}

impl ReadBuffer {
    fn held(self) -> Option<BytesMut> {
        match self {
            Self::Held(buffer) => Some(buffer),
            Self::None | Self::Lent | Self::Tee { .. } => None,
        }
    }

    /// Whether the source has the buffer, which the read then waits to get back.
    fn is_lent(&self) -> bool {
        matches!(self, Self::Lent | Self::Tee { loan: Some(_), .. })
    }
}

enum Delivery {
    /// Bytes out of the queue, which the read copies into its buffer if it has one.
    Queued {
        chunk: Chunk,
        /// What a read across chunks has taken after the first one.
        more: Vec<Chunk>,
        buffer: Option<BytesMut>,
    },
    /// The buffer that the source was lent for the read `id`, with the first `len` bytes filled.
    Filled {
        id: u64,
        buffer: BytesMut,
        len: usize,
        /// Set if the buffer is a tee branch's.
        loan: Option<Loan>,
    },
}

impl Delivery {
    fn into_chunks(self) -> impl Iterator<Item = Chunk> {
        let (chunk, more) = match self {
            Self::Queued { chunk, more, .. } => (chunk, more),
            Self::Filled {
                id,
                mut buffer,
                len,
                ..
            } => {
                let bytes = buffer.split_to(len).freeze();
                let place = Some((id, 0));
                (Chunk { bytes, place }, Vec::new())
            }
        };
        iter::once(chunk).chain(more)
    }
}

/// What to do once the lock is released.
#[derive(Default)]
struct Effects {
    wakers: Vec<Waker>,
    /// Wakers to drop without waking.
    spent: Vec<Waker>,
    discarded: Vec<Bytes>,
    /// What giving a buffer back to a tee branch left to do, which also waits for this lock.
    branches: Vec<(SharedPtr<ByteStreamState>, Changed)>,
    ready: bool,
    closed: bool,
}

/// What a change to one stream left to do.
struct Changed {
    effects: Effects,
    shrank: bool,
}

/// How a read ended.
enum Arrival {
    Delivered(Delivery),
    /// End of stream. Holds the read's buffer, if it had one.
    Eof(Option<BytesMut>),
}

impl ByteInner {
    fn is_open(&self) -> bool {
        matches!(self.state, State::Readable | State::Closing)
    }

    /// Whether the end of the stream has settled a waiting read.
    fn has_ended_for(&self, read: &WaitingRead) -> bool {
        match self.state {
            State::Readable | State::Closing => false,
            // A read whose buffer is with the source waits to get it back.
            State::Closed => self.queue.is_empty() && !read.buffer.is_lent(),
            State::Errored(_) => true,
        }
    }

    /// Spec ReadableByteStreamControllerShouldCallPull.
    fn should_pull(&self) -> bool {
        self.started
            && matches!(self.state, State::Readable)
            && (self.queued < self.high_water_mark as u64
                // Queued bytes behind a lent buffer are for the reads that wait behind it.
                || (self.queue.is_empty()
                    && (!self.waiting.is_empty() || self.ready_waiting > 0)))
    }

    /// Spec ReadableByteStreamControllerCallPullIfNeeded, up to the pull itself, which is the
    /// task's to make.
    fn request_pull(&mut self, effects: &mut Effects) {
        self.needs_pull = true;
        if self.should_pull() {
            effects.wakers.extend(self.task.take());
        }
    }

    /// Takes up to `max` bytes off the first chunk. `place` is for a chunk that has none yet.
    fn take_chunk(&mut self, max: usize, place: (u64, usize)) -> Option<Chunk> {
        let first = self.queue.front_mut()?;
        let mut chunk = if first.bytes.len() > max {
            first.split_to(max)
        } else {
            self.queue.pop_front()?
        };
        self.queued -= chunk.bytes.len() as u64;
        self.last_place = Some(*chunk.place.get_or_insert(place));
        Some(chunk)
    }

    /// Counts a read whose bytes are there at its first poll. Returns whether it has to let other tasks
    /// run before it takes them.
    fn has_to_yield(&mut self) -> bool {
        let yields = self.ready_at_once >= REQUESTS_PER_POLL;
        self.ready_at_once = if yields { 0 } else { self.ready_at_once + 1 };
        yields
    }

    /// Takes from the queue for the read `id`. Returns `None` if nothing is queued.
    fn take(&mut self, id: u64, extent: Extent, buffer: &mut Option<BytesMut>) -> Option<Delivery> {
        let chunk = self.take_chunk(extent.max(), (id, 0))?;
        let mut more = Vec::new();
        if let Extent::Bytes(max) = extent {
            let mut taken = chunk.bytes.len();
            while taken < max
                && let Some(next) = self.take_chunk(max - taken, (id, taken))
            {
                taken += next.bytes.len();
                more.push(next);
            }
        }
        Some(Delivery::Queued {
            chunk,
            more,
            buffer: buffer.take(),
        })
    }

    /// Hands queued bytes to waiting reads, oldest first. Returns whether any were handed out.
    fn serve(&mut self, effects: &mut Effects) -> bool {
        let mut served = false;
        while !self.queue.is_empty() {
            let Some(mut oldest) = self.waiting.first_entry() else {
                effects.ready = true;
                break;
            };
            let read = oldest.get_mut();
            // It cannot take bytes without its buffer, and no later read may overtake it.
            if read.buffer.is_lent() {
                break;
            }
            let max = read.extent.max();
            let (id, read) = oldest.remove_entry();
            let Some(chunk) = self.take_chunk(max, (id, 0)) else {
                break;
            };
            effects.wakers.extend(read.waker);
            let buffer = read.buffer.held();
            let delivery = Delivery::Queued {
                chunk,
                more: Vec::new(),
                buffer,
            };
            self.delivered.insert(id, delivery);
            served = true;
        }
        self.close_if_drained(effects);
        served
    }

    fn close_if_drained(&mut self, effects: &mut Effects) {
        if !self.queue.is_empty() {
            return;
        }
        match self.state {
            State::Closing => self.end(State::Closed, effects),
            // Bytes that came back kept these reads from their end of stream.
            State::Closed => self.wake_waiting(effects),
            State::Readable | State::Errored(_) => {}
        }
    }

    /// Moves to a state that nothing leaves. The waiting reads see it when they are next polled.
    fn end(&mut self, state: State, effects: &mut Effects) {
        self.state = state;
        effects.closed = true;
        self.wake_waiting(effects);
        effects.wakers.extend(self.task.take());
    }

    fn wake_waiting(&mut self, effects: &mut Effects) {
        let reads = self.waiting.values_mut();
        effects.wakers.extend(reads.filter_map(|r| r.waker.take()));
    }

    fn clear_queue(&mut self, effects: &mut Effects) {
        let chunks = self.queue.drain(..);
        effects.discarded.extend(chunks.map(|chunk| chunk.bytes));
        self.queued = 0;
    }

    /// Puts back bytes that an abandoned read had been given, where they were in the stream.
    fn put_back(&mut self, chunks: impl IntoIterator<Item = Chunk>, effects: &mut Effects) {
        // cancel() and error() discard the queue, and these bytes belong to it.
        if self.cancelled || matches!(self.state, State::Errored(_)) {
            let chunks = chunks.into_iter();
            effects.discarded.extend(chunks.map(|chunk| chunk.bytes));
            return;
        }
        for chunk in chunks {
            self.queued += chunk.bytes.len() as u64;
            debug_assert!(
                self.queue
                    .iter()
                    .is_sorted_by_key(|queued| queued.place.is_none())
            );
            let earlier =
                |queued: &Chunk| queued.place.is_some_and(|place| Some(place) < chunk.place);
            let index = self.queue.partition_point(earlier);
            self.queue.insert(index, chunk);
        }
        self.serve(effects);
    }

    /// Gives a read back the buffer it lent to the source. With `None` the read goes on without one.
    ///
    /// A tee branch's buffer is back with the branch before this returns. A later `lend_buffer` would
    /// otherwise pass over the branch's read, and lend that of a read behind it.
    fn return_buffer(&mut self, id: u64, buffer: Option<BytesMut>, effects: &mut Effects) {
        let Some(read) = self.waiting.get_mut(&id) else {
            return;
        };
        match &mut read.buffer {
            ReadBuffer::Lent => {
                read.buffer = buffer.map_or(ReadBuffer::None, ReadBuffer::Held);
            }
            ReadBuffer::Tee { branches, loan } => {
                let Some(Loan {
                    branch,
                    read: lender,
                }) = loan.take()
                else {
                    return;
                };
                let branch = branches[branch].clone();
                let changed = branch.take_back(lender, buffer);
                effects.branches.push((branch, changed));
            }
            ReadBuffer::None | ReadBuffer::Held(_) => return,
        }
        if self.serve(effects) {
            self.request_pull(effects);
        }
    }

    /// Polls a read that was in line. `waker` is swapped for the one it replaces, which the
    /// caller drops.
    fn poll_waiting(
        &mut self,
        id: u64,
        waker: &mut Option<Waker>,
        effects: &mut Effects,
    ) -> Poll<StreamResult<Arrival>> {
        if let Some(delivery) = self.delivered.remove(&id) {
            return Poll::Ready(Ok(Arrival::Delivered(delivery)));
        }
        let has_ended = self
            .waiting
            .get(&id)
            .is_some_and(|read| self.has_ended_for(read));
        let Entry::Occupied(mut entry) = self.waiting.entry(id) else {
            return Poll::Ready(Err(StreamError::ReaderReleased));
        };
        let error = match &self.state {
            State::Errored(err) => Some(err.clone()),
            State::Closed if has_ended => None,
            _ => {
                mem::swap(&mut entry.get_mut().waker, waker);
                self.ready_at_once = 0;
                return Poll::Pending;
            }
        };
        let read = entry.remove();
        effects.spent.extend(read.waker);
        Poll::Ready(match error {
            Some(err) => Err(err),
            None => Ok(Arrival::Eof(read.buffer.held())),
        })
    }
}

impl ByteStreamState {
    pub(crate) fn new(high_water_mark: usize) -> SharedPtr<Self> {
        SharedPtr::new(Self {
            inner: Mutex::new(ByteInner {
                state: State::Readable,
                high_water_mark,
                queue: VecDeque::new(),
                queued: 0,
                next_read: 0,
                last_place: None,
                waiting: BTreeMap::new(),
                delivered: BTreeMap::new(),
                ready_at_once: 0,
                ready_waiting: 0,
                started: false,
                cancelled: false,
                cancel_source: false,
                needs_pull: false,
                task: None,
            }),
            ready_wakers: WakerSet::new(),
            closed_wakers: WakerSet::new(),
            shrink_waker: AtomicWaker::new(),
        })
    }

    fn update<R>(&self, change: impl FnOnce(&mut ByteInner, &mut Effects) -> R) -> R {
        let (result, changed) = self.change(change);
        self.finish(changed);
        result
    }

    /// Makes a change under the lock, and returns what is left to do once no lock is held.
    fn change<R>(&self, change: impl FnOnce(&mut ByteInner, &mut Effects) -> R) -> (R, Changed) {
        let mut effects = Effects::default();
        let mut inner = self.inner.lock();
        let queued = inner.queued;
        let result = change(&mut inner, &mut effects);
        let shrank = inner.queued < queued;
        drop(inner);
        (result, Changed { effects, shrank })
    }

    fn finish(&self, Changed { effects, shrank }: Changed) {
        for (branch, changed) in effects.branches {
            branch.finish(changed);
        }
        if shrank {
            self.shrink_waker.wake();
        }
        if effects.closed {
            self.closed_wakers.wake_all();
        }
        if effects.closed || effects.ready {
            self.ready_wakers.wake_all();
        }
        for waker in effects.wakers {
            waker.wake();
        }
    }

    pub(crate) fn desired_size(&self) -> Option<isize> {
        let inner = self.inner.lock();
        match inner.state {
            State::Errored(_) => None,
            State::Closed => Some(0),
            State::Readable | State::Closing => Some(remaining_capacity(
                inner.high_water_mark,
                inner.queued.into(),
            )),
        }
    }

    pub(crate) fn is_closed_or_errored(&self) -> bool {
        !matches!(self.inner.lock().state, State::Readable)
    }

    /// Wakes `waker` once, the next time an update leaves fewer bytes queued.
    pub(crate) fn wake_on_shrink(&self, waker: &Waker) {
        self.shrink_waker.register(waker);
    }

    pub(crate) fn enqueue(&self, chunk: Bytes) -> StreamResult<()> {
        if chunk.is_empty() {
            return Err(StreamError::InvalidArgument(
                "enqueue() must be given at least one byte; close() ends the stream",
            ));
        }
        // Taken only if it is accepted, so that a refused chunk drops after the lock is released.
        let mut chunk = Some(chunk);
        self.update(|inner, effects| {
            match inner.state {
                State::Readable => {}
                State::Closing => return Err(StreamError::Closing),
                State::Closed => return Err(StreamError::Closed),
                State::Errored(_) => return Err(StreamError::Errored),
            }
            let Some(chunk) = chunk.take() else {
                return Ok(());
            };
            inner.queued += chunk.len() as u64;
            inner.queue.push_back(Chunk {
                bytes: chunk,
                place: None,
            });
            inner.serve(effects);
            inner.request_pull(effects);
            Ok(())
        })
    }

    pub(crate) fn close(&self) -> StreamResult<()> {
        self.update(|inner, effects| match inner.state {
            State::Readable => {
                inner.state = State::Closing;
                inner.close_if_drained(effects);
                Ok(())
            }
            State::Closing => Err(StreamError::Closing),
            State::Closed => Err(StreamError::Closed),
            State::Errored(_) => Err(StreamError::Errored),
        })
    }

    /// Does nothing once the stream has closed or errored.
    pub(crate) fn error(&self, err: StreamError) {
        let mut err = Some(err);
        self.update(|inner, effects| {
            if inner.is_open()
                && let Some(err) = err.take()
            {
                inner.clear_queue(effects);
                inner.end(State::Errored(err), effects);
            }
        });
    }

    /// The buffer of the oldest waiting read whose buffer is not lent already, if it has one, along
    /// with the id of that read.
    pub(crate) fn lend_buffer(&self) -> Option<(u64, BytesMut)> {
        let mut inner = self.inner.lock();
        // Bytes that are already queued come before any the source would write into the buffer.
        if !matches!(inner.state, State::Readable) || !inner.queue.is_empty() {
            return None;
        }
        let mut reads = inner.waiting.iter_mut();
        let (id, read) = reads.find(|(_, read)| !read.buffer.is_lent())?;
        let buffer = match &mut read.buffer {
            ReadBuffer::Held(buffer) => {
                let buffer = mem::take(buffer);
                read.buffer = ReadBuffer::Lent;
                buffer
            }
            ReadBuffer::Tee { branches, loan } => {
                let (branch, (lender, buffer)) = (0..)
                    .zip(branches)
                    .find_map(|(branch, state)| Some((branch, state.lend_buffer()?)))?;
                *loan = Some(Loan {
                    branch,
                    read: lender,
                });
                buffer
            }
            ReadBuffer::None | ReadBuffer::Lent => return None,
        };
        Some((*id, buffer))
    }

    /// Not generic, so that a return that leads to another, under a tee of a tee, compiles.
    fn take_back(&self, id: u64, buffer: Option<BytesMut>) -> Changed {
        let change = |inner: &mut ByteInner, effects: &mut Effects| {
            inner.return_buffer(id, buffer, effects);
        };
        self.change(change).1
    }

    pub(crate) fn return_buffer(&self, id: u64, buffer: BytesMut) {
        self.update(|inner, effects| inner.return_buffer(id, Some(buffer), effects));
    }

    /// Spec ReadableByteStreamControllerRespond. A refused response leaves the read waiting.
    pub(crate) fn respond(&self, id: u64, buffer: BytesMut, len: usize) -> StreamResult<()> {
        self.update(|inner, effects| {
            let result = match &inner.state {
                State::Errored(err) => return Err(err.clone()),
                State::Closed if len > 0 => Err(StreamError::InvalidArgument(
                    "respond() must be given 0 once the stream is closed",
                )),
                State::Closed => Ok(()),
                _ if len == 0 => Err(StreamError::InvalidArgument(
                    "respond(0) does not end the stream; call close() on the controller",
                )),
                _ if len > buffer.len() => Err(StreamError::InvalidArgument(
                    "respond() byte count exceeds the request buffer",
                )),
                _ => {
                    let read = inner.waiting.remove(&id);
                    let loan = match read.as_ref().map(|read| &read.buffer) {
                        Some(ReadBuffer::Tee { loan, .. }) => *loan,
                        _ => None,
                    };
                    let delivery = Delivery::Filled {
                        id,
                        buffer,
                        len,
                        loan,
                    };
                    if let Some(read) = read {
                        effects.wakers.extend(read.waker);
                        inner.delivered.insert(id, delivery);
                        inner.serve(effects);
                    } else {
                        inner.put_back(delivery.into_chunks(), effects);
                    }
                    inner.request_pull(effects);
                    return Ok(());
                }
            };
            inner.return_buffer(id, Some(buffer), effects);
            result
        })
    }

    pub(crate) fn mark_started(&self) {
        self.update(|inner, effects| {
            if !inner.started {
                inner.started = true;
                inner.request_pull(effects);
            }
        });
    }

    /// Whether to pull now. If not, `waker` is woken when that may have changed, and when the
    /// stream closes or errors.
    pub(crate) fn poll_pull(&self, waker: &Waker) -> bool {
        // Holds the replaced waker by the time it drops, which is after the lock is released.
        let mut waker = Some(waker.clone());
        let mut inner = self.inner.lock();
        mem::swap(&mut inner.task, &mut waker);
        let pull = mem::take(&mut inner.needs_pull) && inner.should_pull();
        drop(inner);
        pull
    }

    /// Whether the stream has ended in a way that the source does not hear of.
    pub(crate) fn is_done_with_source(&self) -> bool {
        let inner = self.inner.lock();
        !inner.is_open() && !inner.cancel_source
    }

    /// Spec ReadableStreamCancel, up to the source's own cancel(). `None` means that the task has that
    /// still to run.
    pub(crate) fn cancel(&self) -> Option<StreamResult<()>> {
        self.update(|inner, effects| {
            inner.cancelled = true;
            inner.clear_queue(effects);
            match &inner.state {
                State::Closed => {
                    inner.wake_waiting(effects);
                    Some(Ok(()))
                }
                State::Errored(err) => Some(Err(err.clone())),
                State::Readable | State::Closing => {
                    inner.cancel_source = true;
                    inner.end(State::Closed, effects);
                    None
                }
            }
        })
    }

    /// Spec ReadableStreamBYOBReaderRelease and its counterpart: the reads that still wait fail. One that
    /// the stream's end has settled already keeps its place, to learn of that when it is next polled.
    pub(crate) fn release_reads(&self, reader: &Release) {
        // Bound to a name so that their buffers drop after the lock is released.
        let (_released, open) = self.update(|inner, effects| {
            let (settled, mut released) = mem::take(&mut inner.waiting)
                .into_iter()
                .partition(|(_, read)| inner.has_ended_for(read));
            inner.waiting = settled;
            let released_reads: &mut BTreeMap<u64, WaitingRead> = &mut released;
            let wakers = released_reads.values_mut().filter_map(|r| r.waker.take());
            effects.wakers.extend(wakers);
            let open = inner.is_open();
            if open {
                reader.settle(Err(StreamError::ReaderReleased));
            }
            (released, open)
        });
        if open {
            reader.wake();
        }
    }

    /// Lets the reads whose buffers the source still has go on without them.
    pub(crate) fn give_up_lent_buffers(&self) {
        self.update(|inner, effects| {
            let lent = inner
                .waiting
                .iter()
                .filter(|(_, read)| read.buffer.is_lent());
            for id in lent.map(|(id, _)| *id).collect::<Vec<_>>() {
                inner.return_buffer(id, None, effects);
            }
            inner.serve(effects);
        });
    }

    /// `None` while the stream is still open.
    fn outcome(&self) -> Option<StreamResult<()>> {
        match &self.inner.lock().state {
            State::Readable | State::Closing => None,
            State::Closed => Some(Ok(())),
            State::Errored(err) => Some(Err(err.clone())),
        }
    }

    pub(crate) fn ready_waiter(&self) -> WakerSlot {
        self.ready_wakers.slot()
    }

    /// Puts back the chunk that a read got last.
    pub(crate) fn unread(&self, bytes: Bytes) {
        self.update(|inner, effects| {
            let place = inner.last_place;
            inner.put_back([Chunk { bytes, place }], effects);
        });
    }

    pub(crate) fn poll_ready(
        &self,
        waiter: &WakerSlot,
        cx: &mut Context<'_>,
    ) -> Poll<StreamResult<()>> {
        waiter.poll_until(cx, || {
            let inner = self.inner.lock();
            let has_bytes = !inner.queue.is_empty() && inner.waiting.is_empty();
            drop(inner);
            if has_bytes {
                Some(Ok(()))
            } else {
                self.outcome()
            }
        })
    }

    pub(crate) fn start_ready_wait(&self) {
        self.update(|inner, effects| {
            inner.ready_waiting += 1;
            inner.request_pull(effects);
        });
    }

    pub(crate) fn stop_ready_wait(&self) {
        self.inner.lock().ready_waiting -= 1;
    }

    pub(crate) fn closed(self: &SharedPtr<Self>) -> impl Future<Output = StreamResult<()>> + use<> {
        let state = self.clone();
        let waiter = state.closed_wakers.slot();
        poll_fn(move |cx| waiter.poll_until(cx, || state.outcome()))
    }
}

/// What a [`ByteRead::for_tee`] read got.
pub(crate) enum TeeRead {
    /// The source wrote the first `len` bytes of a branch's buffer.
    Filled {
        loan: Loan,
        buffer: BytesMut,
        len: usize,
    },
    Chunk(Bytes),
    End,
}

/// One read of a byte stream.
///
/// It takes what is queued, or its place in line, when it is made. Dropping it gives that place up,
/// and puts any bytes that had come for it back in the queue, ahead of all that came after them.
pub(crate) struct ByteRead {
    stream: SharedPtr<ByteStreamState>,
    progress: Progress,
    /// It has its bytes, but lets other tasks run at its first poll.
    yields: bool,
    polled: bool,
}

enum Progress {
    /// Waits under this id, or has its bytes in `delivered`.
    InLine(u64),
    /// Was over as soon as it was made.
    Settled(StreamResult<Arrival>),
    Finished,
}

impl ByteRead {
    /// Reads one chunk.
    pub(crate) fn chunk(stream: SharedPtr<ByteStreamState>) -> Self {
        Self::begin(stream, Extent::Chunk, ReadBuffer::None)
    }

    /// Reads up to `max` bytes, for a buffer that is there when the read is polled.
    pub(crate) fn bytes(stream: SharedPtr<ByteStreamState>, max: usize) -> Self {
        Self::begin(stream, Extent::Bytes(max), ReadBuffer::None)
    }

    /// Reads into a buffer that the source may be lent.
    pub(crate) fn owned(stream: SharedPtr<ByteStreamState>, buffer: BytesMut) -> Self {
        Self::begin(
            stream,
            Extent::Bytes(buffer.len()),
            ReadBuffer::Held(buffer),
        )
    }

    /// Reads one chunk for a tee, whose source can instead fill the buffer of a read that waits on
    /// one of `branches`.
    pub(crate) fn for_tee(
        stream: SharedPtr<ByteStreamState>,
        branches: [SharedPtr<ByteStreamState>; 2],
    ) -> Self {
        let buffer = ReadBuffer::Tee {
            branches,
            loan: None,
        };
        Self::begin(stream, Extent::Chunk, buffer)
    }

    pub(crate) fn poll_tee(&mut self, cx: &mut Context<'_>) -> Poll<StreamResult<TeeRead>> {
        Poll::Ready(Ok(match ready!(self.poll(cx))? {
            Arrival::Delivered(Delivery::Filled {
                buffer,
                len,
                loan: Some(loan),
                ..
            }) => TeeRead::Filled { loan, buffer, len },
            Arrival::Delivered(delivery) => {
                let chunk = delivery.into_chunks().next();
                chunk.map_or(TeeRead::End, |chunk| TeeRead::Chunk(chunk.bytes))
            }
            Arrival::Eof(_) => TeeRead::End,
        }))
    }

    fn begin(stream: SharedPtr<ByteStreamState>, extent: Extent, buffer: ReadBuffer) -> Self {
        let mut yields = false;
        let progress = stream.update(|inner, effects| {
            let mut buffer = buffer;
            if let State::Errored(err) = &inner.state {
                return Progress::Settled(Err(err.clone()));
            }
            if inner.queue.is_empty() && matches!(inner.state, State::Closed) {
                return Progress::Settled(Ok(Arrival::Eof(buffer.held())));
            }
            let id = inner.next_read;
            inner.next_read += 1;
            let at_once = inner.waiting.is_empty() && !inner.queue.is_empty();
            let progress = if at_once
                && let Some(delivery) = inner.take(
                    id,
                    extent,
                    &mut mem::replace(&mut buffer, ReadBuffer::None).held(),
                ) {
                inner.close_if_drained(effects);
                yields = inner.has_to_yield();
                Progress::Settled(Ok(Arrival::Delivered(delivery)))
            } else {
                let read = WaitingRead {
                    extent,
                    buffer,
                    waker: None,
                };
                inner.waiting.insert(id, read);
                Progress::InLine(id)
            };
            inner.request_pull(effects);
            progress
        });
        Self {
            stream,
            progress,
            yields,
            polled: false,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<StreamResult<Arrival>> {
        if mem::take(&mut self.yields) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let first_poll = !mem::replace(&mut self.polled, true);
        let id = match mem::replace(&mut self.progress, Progress::Finished) {
            Progress::Settled(result) => return Poll::Ready(result),
            Progress::InLine(id) => id,
            Progress::Finished => unreachable!("a read is not polled after its end"),
        };
        let mut waker = Some(cx.waker().clone());
        let arrival = self.stream.update(|inner, effects| {
            // Another thread can have brought the bytes since the read was made.
            if first_poll && inner.delivered.contains_key(&id) && inner.has_to_yield() {
                effects.wakers.extend(waker.take());
                return Poll::Pending;
            }
            inner.poll_waiting(id, &mut waker, effects)
        });
        if arrival.is_pending() {
            self.progress = Progress::InLine(id);
        }
        arrival
    }

    fn put_back(&self, chunks: impl IntoIterator<Item = Chunk>) {
        self.stream
            .update(|inner, effects| inner.put_back(chunks, effects));
    }

    /// Reads one chunk, whole. `None` is the end of the stream.
    pub(crate) fn poll_read_chunk(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<StreamResult<Option<Bytes>>> {
        Poll::Ready(Ok(match ready!(self.poll(cx))? {
            Arrival::Delivered(delivery) => {
                let mut chunks = delivery.into_chunks().peekable();
                let first = chunks.next();
                // An AsyncRead caller can have begun the read, across chunks.
                if chunks.peek().is_some() {
                    self.put_back(chunks);
                }
                first.map(|chunk| chunk.bytes)
            }
            Arrival::Eof(_) => None,
        }))
    }

    /// Reads into the front of `buf`, which must not be empty. 0 is the end of the stream.
    pub(crate) fn poll_read_into(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<StreamResult<usize>> {
        Poll::Ready(Ok(match ready!(self.poll(cx))? {
            Arrival::Delivered(delivery) => {
                let mut filled = 0;
                let mut left_over = Vec::new();
                for mut chunk in delivery.into_chunks() {
                    let len = chunk.bytes.len().min(buf.len() - filled);
                    buf[filled..filled + len].copy_from_slice(&chunk.split_to(len).bytes);
                    filled += len;
                    if !chunk.bytes.is_empty() {
                        left_over.push(chunk);
                    }
                }
                // An AsyncRead caller may come back with a smaller buffer than it waited with.
                if !left_over.is_empty() {
                    self.put_back(left_over);
                }
                filled
            }
            Arrival::Eof(_) => 0,
        }))
    }

    /// Reads into the buffer that the read was made with, and hands it back cut to what was read.
    pub(crate) fn poll_read_owned(&mut self, cx: &mut Context<'_>) -> Poll<StreamResult<BytesMut>> {
        let (mut buffer, len) = match ready!(self.poll(cx))? {
            Arrival::Delivered(Delivery::Queued {
                chunk,
                more,
                buffer: Some(mut buffer),
            }) => {
                let mut len = 0;
                for Chunk { bytes, .. } in iter::once(chunk).chain(more) {
                    buffer[len..len + bytes.len()].copy_from_slice(&bytes);
                    len += bytes.len();
                }
                (buffer, len)
            }
            // The source never gave the buffer back. The read had waited, so there is one chunk.
            Arrival::Delivered(Delivery::Queued { chunk, .. }) => {
                let len = chunk.bytes.len();
                (BytesMut::from(chunk.bytes), len)
            }
            Arrival::Delivered(Delivery::Filled { buffer, len, .. }) => (buffer, len),
            Arrival::Eof(buffer) => (buffer.unwrap_or_default(), 0),
        };
        buffer.truncate(len);
        Poll::Ready(Ok(buffer))
    }
}

impl Drop for ByteRead {
    fn drop(&mut self) {
        let id = match mem::replace(&mut self.progress, Progress::Finished) {
            Progress::InLine(id) => id,
            Progress::Settled(Ok(Arrival::Delivered(delivery))) => {
                self.put_back(delivery.into_chunks());
                return;
            }
            Progress::Settled(_) | Progress::Finished => return,
        };
        // Bound to a name so that its waker drops after the lock is released.
        let _removed = self.stream.update(|inner, effects| {
            if let Some(delivery) = inner.delivered.remove(&id) {
                inner.put_back(delivery.into_chunks(), effects);
                return None;
            }
            let removed = inner.waiting.remove(&id);
            // If its buffer was with the source, it may have been holding up later reads.
            if inner.serve(effects) {
                inner.request_pull(effects);
            }
            removed
        });
    }
}
