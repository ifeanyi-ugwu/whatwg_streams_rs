use super::platform::SharedPtr;
use super::{
    error::StreamError,
    shared::{REQUESTS_PER_POLL, StreamResult, WakerSet, WakerSlot, remaining_capacity},
};
use bytes::{Bytes, BytesMut};
use futures::{future::poll_fn, task::AtomicWaker};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    mem,
    task::{Context, Poll, Waker, ready},
};

/// What the task, the controllers and the readers of one byte stream all share.
///
/// Everything that describes the stream is behind one lock, so that each call takes effect whole:
/// a chunk goes to a waiting read, or back into the queue, with no moment in between.
///
/// No waker is woken and no chunk is dropped under that lock. Either can run user code that calls
/// back into the stream.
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
    /// Reads still waiting for bytes, oldest first.
    waiting: BTreeMap<u64, WaitingRead>,
    /// Reads whose bytes have come, until they are polled again.
    delivered: BTreeMap<u64, Delivery>,
    /// How many reads have taken from the queue since one last had to wait. A loop of such reads never
    /// lets go of its thread, and a producer on another thread can keep it going.
    taken_at_once: usize,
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

struct WaitingRead {
    /// The most bytes the read can take.
    max: usize,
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
}

impl ReadBuffer {
    fn held(self) -> Option<BytesMut> {
        match self {
            Self::Held(buffer) => Some(buffer),
            Self::None | Self::Lent => None,
        }
    }
}

enum Delivery {
    /// Bytes out of the queue, which the read copies into its buffer if it has one.
    Queued {
        chunk: Chunk,
        buffer: Option<BytesMut>,
    },
    /// The buffer of the read `id`, with the first `len` bytes filled by the source.
    Filled {
        id: u64,
        buffer: BytesMut,
        len: usize,
    },
}

impl Delivery {
    fn into_chunk(self) -> Chunk {
        match self {
            Self::Queued { chunk, .. } => chunk,
            Self::Filled {
                id,
                mut buffer,
                len,
            } => Chunk {
                bytes: buffer.split_to(len).freeze(),
                place: Some((id, 0)),
            },
        }
    }
}

/// What to do once the lock is released.
#[derive(Default)]
struct Effects {
    wakers: Vec<Waker>,
    /// Wakers to drop without waking.
    spent: Vec<Waker>,
    discarded: Vec<Bytes>,
    ready: bool,
    closed: bool,
}

/// How a read ended.
enum Arrival<R> {
    /// It took from the queue without waiting.
    Taken(R),
    Delivered(Delivery),
    /// End of stream. Holds the read's buffer, if it had waited with one.
    Eof(Option<BytesMut>),
}

impl ByteInner {
    fn is_open(&self) -> bool {
        matches!(self.state, State::Readable | State::Closing)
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

    /// Takes up to `max` bytes off the first chunk.
    fn take_chunk(&mut self, max: usize) -> Option<Chunk> {
        let first = self.queue.front_mut()?;
        let chunk = if first.bytes.len() > max {
            first.split_to(max)
        } else {
            self.queue.pop_front()?
        };
        self.queued -= chunk.bytes.len() as u64;
        Some(chunk)
    }

    /// Fills `buffer` from as many chunks as it takes. Returns how many bytes it wrote.
    fn drain_into(&mut self, buffer: &mut [u8], effects: &mut Effects) -> usize {
        let mut filled = 0;
        while filled < buffer.len() {
            let Some(Chunk { bytes, .. }) = self.take_chunk(buffer.len() - filled) else {
                break;
            };
            buffer[filled..filled + bytes.len()].copy_from_slice(&bytes);
            filled += bytes.len();
            effects.discarded.push(bytes);
        }
        filled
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
            if matches!(read.buffer, ReadBuffer::Lent) {
                break;
            }
            let max = read.max;
            let (id, read) = oldest.remove_entry();
            let Some(mut chunk) = self.take_chunk(max) else {
                break;
            };
            chunk.place.get_or_insert((id, 0));
            effects.wakers.extend(read.waker);
            let buffer = read.buffer.held();
            self.delivered
                .insert(id, Delivery::Queued { chunk, buffer });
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
    fn put_back(&mut self, chunk: Chunk, effects: &mut Effects) {
        // cancel() and error() discard the queue, and these bytes belong to it.
        if self.cancelled || matches!(self.state, State::Errored(_)) {
            effects.discarded.push(chunk.bytes);
            return;
        }
        self.queued += chunk.bytes.len() as u64;
        debug_assert!(
            self.queue
                .iter()
                .is_sorted_by_key(|queued| queued.place.is_none())
        );
        let earlier = |queued: &Chunk| queued.place.is_some_and(|place| Some(place) < chunk.place);
        let index = self.queue.partition_point(earlier);
        self.queue.insert(index, chunk);
        self.serve(effects);
    }

    /// Puts back the bytes that were taken last. No read may be in line or have bytes delivered.
    fn unread(&mut self, bytes: Bytes, effects: &mut Effects) {
        if self.cancelled || matches!(self.state, State::Errored(_)) {
            effects.discarded.push(bytes);
            return;
        }
        debug_assert!(self.waiting.is_empty() && self.delivered.is_empty());
        // This chunk has no place, and goes ahead of chunks that may have one. Places only order what
        // reads give back, and no read has anything now. A later one gives what it takes a later
        // place, so the queue can start again without any.
        for queued in &mut self.queue {
            if queued.place.take().is_none() {
                break;
            }
        }
        self.queued += bytes.len() as u64;
        self.queue.push_front(Chunk { bytes, place: None });
        effects.ready = true;
    }

    /// Gives a read back the buffer it lent to the source.
    fn return_buffer(&mut self, id: u64, buffer: BytesMut, effects: &mut Effects) {
        if let Some(read) = self.waiting.get_mut(&id)
            && matches!(read.buffer, ReadBuffer::Lent)
        {
            read.buffer = ReadBuffer::Held(buffer);
            if self.serve(effects) {
                self.request_pull(effects);
            }
        }
    }

    /// Polls a read that is already in line. `waker` is swapped for the one it replaces, which the
    /// caller drops.
    fn poll_waiting<R>(
        &mut self,
        id: u64,
        waker: &mut Option<Waker>,
        effects: &mut Effects,
    ) -> Poll<StreamResult<Arrival<R>>> {
        if let Some(delivery) = self.delivered.remove(&id) {
            return Poll::Ready(Ok(Arrival::Delivered(delivery)));
        }
        let Entry::Occupied(mut entry) = self.waiting.entry(id) else {
            unreachable!("a read stays in line until it is polled to its end or dropped");
        };
        let error = match &self.state {
            State::Errored(err) => Some(err.clone()),
            // A read whose buffer is with the source waits to get it back.
            State::Closed
                if self.queue.is_empty() && !matches!(entry.get().buffer, ReadBuffer::Lent) =>
            {
                None
            }
            _ => {
                mem::swap(&mut entry.get_mut().waker, waker);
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
                waiting: BTreeMap::new(),
                delivered: BTreeMap::new(),
                taken_at_once: 0,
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
        let mut effects = Effects::default();
        let mut inner = self.inner.lock();
        let queued = inner.queued;
        let result = change(&mut inner, &mut effects);
        let shrank = inner.queued < queued;
        drop(inner);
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
        result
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

    /// The buffer of the oldest waiting read whose buffer is not lent already, if it has one.
    pub(crate) fn lend_buffer(&self) -> Option<(u64, BytesMut)> {
        let mut inner = self.inner.lock();
        // Bytes that are already queued come before any the source would write into the buffer.
        if !matches!(inner.state, State::Readable) || !inner.queue.is_empty() {
            return None;
        }
        let mut reads = inner.waiting.iter_mut();
        let (id, read) = reads.find(|(_, read)| !matches!(read.buffer, ReadBuffer::Lent))?;
        let ReadBuffer::Held(buffer) = &mut read.buffer else {
            return None;
        };
        let buffer = mem::take(buffer);
        read.buffer = ReadBuffer::Lent;
        Some((*id, buffer))
    }

    pub(crate) fn return_buffer(&self, id: u64, buffer: BytesMut) {
        self.update(|inner, effects| inner.return_buffer(id, buffer, effects));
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
                    let delivery = Delivery::Filled { id, buffer, len };
                    if let Some(read) = inner.waiting.remove(&id) {
                        effects.wakers.extend(read.waker);
                        inner.delivered.insert(id, delivery);
                        inner.serve(effects);
                    } else {
                        inner.put_back(delivery.into_chunk(), effects);
                    }
                    inner.request_pull(effects);
                    return Ok(());
                }
            };
            inner.return_buffer(id, buffer, effects);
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

    /// Lets the reads whose buffers the source still has go on without them.
    pub(crate) fn give_up_lent_buffers(&self) {
        self.update(|inner, effects| {
            for read in inner.waiting.values_mut() {
                if matches!(read.buffer, ReadBuffer::Lent) {
                    read.buffer = ReadBuffer::None;
                    effects.wakers.extend(read.waker.take());
                }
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

    pub(crate) fn unread(&self, bytes: Bytes) {
        self.update(|inner, effects| inner.unread(bytes, effects));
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

    pub(crate) async fn closed(&self) -> StreamResult<()> {
        let waiter = self.closed_wakers.slot();
        poll_fn(|cx| waiter.poll_until(cx, || self.outcome())).await
    }

    pub(crate) async fn read_into(self: &SharedPtr<Self>, buf: &mut [u8]) -> StreamResult<usize> {
        let mut read = ByteRead::new(self.clone());
        poll_fn(|cx| read.poll_read_into(cx, buf)).await
    }

    pub(crate) async fn read_owned(
        self: &SharedPtr<Self>,
        buf: BytesMut,
    ) -> StreamResult<(BytesMut, usize)> {
        if buf.is_empty() {
            return Err(StreamError::InvalidArgument(
                "read_owned() fills the length of its buffer, which is 0; use BytesMut::zeroed(n)",
            ));
        }
        let mut read = ByteRead::new(self.clone());
        let mut buf = Some(buf);
        poll_fn(|cx| read.poll_read_owned(cx, &mut buf)).await
    }
}

/// One read of a byte stream.
///
/// It takes its place in line when it first has to wait. Dropping it gives that place up, and puts
/// any bytes that had come for it back in the queue, ahead of all that came after them.
pub(crate) struct ByteRead {
    stream: SharedPtr<ByteStreamState>,
    /// Its place in line, while it has one.
    id: Option<u64>,
}

impl ByteRead {
    pub(crate) fn new(stream: SharedPtr<ByteStreamState>) -> Self {
        Self { stream, id: None }
    }

    /// `take` runs if the read can take from the queue at once. Otherwise it waits for up to `max`
    /// bytes, and `buffer` waits with it.
    fn poll<R>(
        &mut self,
        cx: &mut Context<'_>,
        max: usize,
        buffer: &mut Option<BytesMut>,
        take: impl FnOnce(&mut ByteInner, &mut Effects, &mut Option<BytesMut>) -> R,
    ) -> Poll<StreamResult<Arrival<R>>> {
        let mut waker = Some(cx.waker().clone());
        let arrival = self.stream.update(|inner, effects| {
            if let Some(id) = self.id {
                return inner.poll_waiting(id, &mut waker, effects);
            }
            if let State::Errored(err) = &inner.state {
                return Poll::Ready(Err(err.clone()));
            }
            if inner.queue.is_empty() {
                if matches!(inner.state, State::Closed) {
                    return Poll::Ready(Ok(Arrival::Eof(buffer.take())));
                }
            } else if inner.waiting.is_empty() && inner.taken_at_once < REQUESTS_PER_POLL {
                inner.taken_at_once += 1;
                let taken = take(inner, effects, buffer);
                inner.close_if_drained(effects);
                inner.request_pull(effects);
                return Poll::Ready(Ok(Arrival::Taken(taken)));
            }
            let id = inner.next_read;
            inner.next_read += 1;
            self.id = Some(id);
            let read = WaitingRead {
                max,
                buffer: buffer.take().map_or(ReadBuffer::None, ReadBuffer::Held),
                waker: waker.take(),
            };
            inner.waiting.insert(id, read);
            inner.taken_at_once = 0;
            // Gives a read that waits only to let other tasks run its bytes now, and wakes it.
            inner.serve(effects);
            inner.request_pull(effects);
            Poll::Pending
        });
        if arrival.is_ready() {
            self.id = None;
        }
        arrival
    }

    /// Reads one chunk, whole. `None` is the end of the stream.
    pub(crate) fn poll_read_chunk(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<StreamResult<Option<Bytes>>> {
        let arrival = self.poll(cx, usize::MAX, &mut None, |inner, _, _| {
            inner.take_chunk(usize::MAX)
        });
        Poll::Ready(Ok(match ready!(arrival)? {
            Arrival::Taken(chunk) => chunk.map(|chunk| chunk.bytes),
            Arrival::Delivered(delivery) => Some(delivery.into_chunk().bytes),
            Arrival::Eof(_) => None,
        }))
    }

    /// Reads into the front of `buf`. 0 is the end of the stream, unless `buf` is empty.
    pub(crate) fn poll_read_into(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<StreamResult<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let arrival = self.poll(cx, buf.len(), &mut None, |inner, effects, _| {
            inner.drain_into(buf, effects)
        });
        Poll::Ready(Ok(match ready!(arrival)? {
            Arrival::Taken(len) => len,
            Arrival::Delivered(delivery) => {
                let mut chunk = delivery.into_chunk();
                // An AsyncRead caller may come back with a smaller buffer than it waited with.
                let len = chunk.bytes.len().min(buf.len());
                buf[..len].copy_from_slice(&chunk.split_to(len).bytes);
                if !chunk.bytes.is_empty() {
                    self.stream
                        .update(|inner, effects| inner.put_back(chunk, effects));
                }
                len
            }
            Arrival::Eof(_) => 0,
        }))
    }

    /// Reads into the front of the buffer in `buf`, which is handed back with the result.
    fn poll_read_owned(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut Option<BytesMut>,
    ) -> Poll<StreamResult<(BytesMut, usize)>> {
        let max = buf.as_ref().map_or(0, |buf| buf.len());
        let arrival = self.poll(cx, max, buf, |inner, effects, buf| {
            let mut buf = buf.take().unwrap_or_default();
            let len = inner.drain_into(&mut buf, effects);
            (buf, len)
        });
        Poll::Ready(Ok(match ready!(arrival)? {
            Arrival::Taken(filled) => filled,
            Arrival::Delivered(Delivery::Queued { chunk, buffer }) => {
                let bytes = chunk.bytes;
                let len = bytes.len();
                let buffer = match buffer {
                    Some(mut buffer) => {
                        buffer[..len].copy_from_slice(&bytes);
                        buffer
                    }
                    None => BytesMut::from(bytes),
                };
                (buffer, len)
            }
            Arrival::Delivered(Delivery::Filled { buffer, len, .. }) => (buffer, len),
            Arrival::Eof(buffer) => (buffer.unwrap_or_default(), 0),
        }))
    }
}

impl Drop for ByteRead {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };
        // Bound to a name so that its waker drops after the lock is released.
        let _removed = self.stream.update(|inner, effects| {
            if let Some(delivery) = inner.delivered.remove(&id) {
                inner.put_back(delivery.into_chunk(), effects);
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
