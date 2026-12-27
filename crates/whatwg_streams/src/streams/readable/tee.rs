use super::super::byte_state::{ByteRead, ByteStreamState, Loan, TeeRead};
use super::super::platform::{BoxedStrategy, MaybeSend, MaybeSync, PlatformFuture, SharedPtr};
use super::super::shared::{StreamResult, debug_by_name};
use super::{
    ByteStream, DefaultStream, ReadableByteSource, ReadableByteStreamController, ReadableSource,
    ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader, StreamError,
    StreamTypeMarker,
};
use crate::common::{
    BackpressureMode, ByteLengthQueuingStrategy, CountQueuingStrategy, QueuingStrategy,
};
use bytes::{Bytes, BytesMut};
use futures::{
    future::{Either, maybe_done, poll_fn, select},
    task::AtomicWaker,
};
use parking_lot::Mutex;
use std::{
    error::Error,
    fmt,
    future::Future,
    marker::PhantomData,
    pin::pin,
    task::{Context, Poll, Waker},
};

// The tee follows the spec model (whatwg ReadableStreamDefaultTee): the coordinator
// reads one chunk from the source and enqueues it directly into both branch
// controllers. Each branch is a real ReadableStream whose only buffer is its own
// queue, so pulling is gated by the branches' real `desiredSize` — pull counts are
// exact and backpressure is automatic. Each branch's `TeeSource` is a pure signal that
// asks the coordinator for a chunk when the branch wants data.
//
// A byte tee also follows ReadableByteStreamTee in that the source can fill the buffer of a read on a
// branch. The buffer leaves the branch only when the source asks for it with `byob_request()`, so a
// read is held up no longer than it would be on the source itself.

/// How a branch stopped taking chunks.
enum Departure {
    Cancelled(Option<StreamError>),
    Dropped,
}

#[derive(Default)]
struct BranchState {
    /// Its `pull()` has run since the last chunk went out.
    wants_chunk: bool,
    left: Option<Departure>,
}

impl BranchState {
    fn is_waiting(&self) -> bool {
        self.wants_chunk && self.left.is_none()
    }
}

#[derive(Default)]
struct TeeState {
    branches: [BranchState; 2],
    /// What the source's `cancel()` returned, or `Ok` if the tee ended without calling it.
    source_cancelled: Option<StreamResult<()>>,
}

impl TeeState {
    fn both_left(&self) -> bool {
        self.branches.iter().all(|branch| branch.left.is_some())
    }

    /// The reason to cancel the source with, or `None` if no branch was cancelled.
    fn cancel_reason(&self) -> Option<Option<StreamError>> {
        let mut cancelled = false;
        let mut reasons = None;
        for branch in &self.branches {
            if let Some(Departure::Cancelled(reason)) = &branch.left {
                cancelled = true;
                reasons = match (reasons, reason.clone()) {
                    (Some(first), Some(second)) if first != second => {
                        Some(StreamError::other(TeeCancelReasons { first, second }))
                    }
                    (first, second) => first.or(second),
                };
            }
        }
        cancelled.then_some(reasons)
    }
}

/// Why the source of a [`tee`](ReadableStream::tee) was cancelled, if its branches gave different
/// reasons. The specification passes an array here.
///
/// The source gets it inside its [`StreamError`]:
///
/// ```
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
/// use whatwg_streams::{StreamError, TeeCancelReasons};
///
/// /// Returns what each branch said, given the reason that `cancel()` was called with.
/// fn each_reason(reason: &StreamError) -> Vec<&StreamError> {
///     match reason.downcast_ref::<TeeCancelReasons>() {
///         Some(reasons) => vec![reasons.first(), reasons.second()],
///         None => vec![reason],
///     }
/// }
/// ```
///
/// It displays both, joined by `"; "`. Its [`source`](Error::source) is that of the first reason,
/// because an error has only one and the message already holds the reason itself.
#[derive(Debug, Clone)]
pub struct TeeCancelReasons {
    first: StreamError,
    second: StreamError,
}

impl TeeCancelReasons {
    /// The reason of the first branch that `tee()` returned, whichever was cancelled first.
    pub fn first(&self) -> &StreamError {
        &self.first
    }

    /// The reason of the second branch that `tee()` returned.
    pub fn second(&self) -> &StreamError {
        &self.second
    }
}

impl fmt::Display for TeeCancelReasons {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}; {}", self.first, self.second)
    }
}

impl Error for TeeCancelReasons {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.first.source()
    }
}

/// What the two branches and the coordinator tell each other. No waker runs under the lock.
#[derive(Default)]
struct TeeShared {
    state: Mutex<TeeState>,
    /// Wakes the coordinator when a branch asks or leaves.
    coordinator: AtomicWaker,
    /// Wakes the branch `cancel()` that waits for `source_cancelled`.
    last_cancel: AtomicWaker,
}

impl TeeShared {
    fn ask(&self, branch: usize) {
        let mut state = self.state.lock();
        state.branches[branch].wants_chunk = true;
        drop(state);
        self.coordinator.wake();
    }

    /// Records that a branch has left, unless it already had. Returns whether both have now.
    fn leave(&self, branch: usize, departure: Departure) -> bool {
        let mut state = self.state.lock();
        state.branches[branch].left.get_or_insert(departure);
        let both_left = state.both_left();
        drop(state);
        self.coordinator.wake();
        both_left
    }

    /// Settles the branch `cancel()` that waits for the source. The first result stays.
    fn finish_cancel(&self, result: StreamResult<()>) {
        self.state.lock().source_cancelled.get_or_insert(result);
        self.last_cancel.wake();
    }

    async fn source_cancelled(&self) -> StreamResult<()> {
        poll_fn(|cx| {
            self.last_cancel.register(cx.waker());
            let result = self.state.lock().source_cancelled.clone();
            result.map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
}

/// One tee branch's controller, as the coordinator drives it. Both controllers are
/// `Clone` and mutate through shared state, so the coordinator holds a clone and
/// enqueues into the branch directly — the spec's shared pull algorithm enqueueing into
/// both branch controllers. A concrete `B: TeeBranch<T>` (not `Box<dyn ...>`) keeps the
/// coordinator off trait objects, which drag `+ Send` boxing across the `MaybeSend`
/// platform abstraction.
trait TeeBranch<T>: Clone {
    fn enqueue(&self, chunk: T) -> StreamResult<()>;
    fn desired_size(&self) -> Option<isize>;
    /// Wakes `waker` once `desired_size()` has grown.
    fn wake_on_room(&self, waker: &Waker);
    fn close(&self) -> StreamResult<()>;
    fn error(&self, error: StreamError);
    /// The state of a byte branch, whose reads can lend the source a buffer.
    fn byte_state(&self) -> Option<&SharedPtr<ByteStreamState>>;
}

/// What one read of the source gave.
enum SourceRead<T> {
    Chunk(T),
    /// The source wrote the first `len` bytes of a branch's buffer.
    Filled {
        loan: Loan,
        buffer: BytesMut,
        len: usize,
    },
    End,
}

impl<T: MaybeSend + 'static> TeeBranch<T> for ReadableStreamDefaultController<T> {
    fn enqueue(&self, chunk: T) -> StreamResult<()> {
        ReadableStreamDefaultController::enqueue(self, chunk)
    }
    fn desired_size(&self) -> Option<isize> {
        ReadableStreamDefaultController::desired_size(self)
    }
    fn wake_on_room(&self, waker: &Waker) {
        self.shared.wake_on_shrink(waker);
    }
    fn close(&self) -> StreamResult<()> {
        ReadableStreamDefaultController::close(self)
    }
    fn error(&self, error: StreamError) {
        ReadableStreamDefaultController::error(self, error);
    }
    fn byte_state(&self) -> Option<&SharedPtr<ByteStreamState>> {
        None
    }
}

impl TeeBranch<Bytes> for SharedPtr<ByteStreamState> {
    fn enqueue(&self, chunk: Bytes) -> StreamResult<()> {
        ByteStreamState::enqueue(self, chunk)
    }
    fn desired_size(&self) -> Option<isize> {
        ByteStreamState::desired_size(self)
    }
    fn wake_on_room(&self, waker: &Waker) {
        self.wake_on_shrink(waker);
    }
    fn close(&self) -> StreamResult<()> {
        ByteStreamState::close(self)
    }
    fn error(&self, error: StreamError) {
        ByteStreamState::error(self, error);
    }
    fn byte_state(&self) -> Option<&SharedPtr<ByteStreamState>> {
        Some(self)
    }
}

/// The source of one tee branch. It holds no buffer: its `pull()` only signals the
/// coordinator that this branch wants a chunk, and the coordinator enqueues into the
/// branch's controller externally. The branch's own queue is the single buffer.
struct TeeSource<T: MaybeSend + 'static> {
    shared: SharedPtr<TeeShared>,
    /// Which branch this is, as an index into [`TeeState::branches`].
    branch: usize,
    _phantom: PhantomData<fn() -> T>,
}

impl<T: MaybeSend + 'static> TeeSource<T> {
    /// The source is cancelled once neither branch reads it. The branch that is last to leave waits
    /// for that and reports the result. One that leaves the other behind has nothing to wait for.
    async fn cancel_branch(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        if self.shared.leave(self.branch, Departure::Cancelled(reason)) {
            self.shared.source_cancelled().await
        } else {
            Ok(())
        }
    }
}

impl<T: MaybeSend + 'static> Drop for TeeSource<T> {
    fn drop(&mut self) {
        self.shared.leave(self.branch, Departure::Dropped);
    }
}

impl<T: MaybeSend + 'static> ReadableSource<T> for TeeSource<T> {
    async fn pull(
        &mut self,
        _controller: &mut ReadableStreamDefaultController<T>,
    ) -> StreamResult<()> {
        // Ask the coordinator for a chunk; it reads one from the source and enqueues
        // directly into this branch's controller. This pull enqueues nothing. The
        // default task's pull gate is edge-triggered (spec [[pullAgain]]), so it won't
        // re-fire until that enqueue (or a read) re-arms it — one signal per demand, no
        // busy loop, so nothing to wait on here.
        self.shared.ask(self.branch);
        Ok(())
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.cancel_branch(reason).await
    }
}

// A byte stream's tee yields byte (BYOB-capable) branches: the coordinator enqueues each
// chunk into the branch's byte controller. The branches refcount-share a chunk that the
// source enqueued rather than copying (the spec clones via CloneAsUint8Array because JS ArrayBuffers are
// mutable; Bytes is immutable, so sharing is observably identical and safe — BYOB reads
// copy into the caller's own buffer, never mutating the shared chunk).
impl ReadableByteSource for TeeSource<Bytes> {
    async fn pull(&mut self, _controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        // As in the default branch: ask the coordinator and return. A pull that enqueues
        // nothing is not repeated until there is new demand.
        self.shared.ask(self.branch);
        Ok(())
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.cancel_branch(reason).await
    }
}

/// What the branches need from the coordinator.
enum Demand {
    /// A chunk, which there is room for.
    Chunk,
    /// The end of the stream, which needs no room. There is none for a chunk.
    End,
    /// Nothing more.
    BothLeft,
}

struct TeeCoordinator<T, K, B>
where
    T: MaybeSend + Clone + 'static,
    K: StreamTypeMarker,
    B: TeeBranch<T>,
{
    reader: ReadableStreamDefaultReader<T, K>,
    branches: [B; 2],
    high_water_marks: [usize; 2],
    backpressure_mode: BackpressureMode,
    shared: SharedPtr<TeeShared>,
    /// Set once the branches have been told how the tee ended.
    finished: bool,
}

impl<T, K, B> TeeCoordinator<T, K, B>
where
    T: MaybeSend + Clone + 'static,
    K: StreamTypeMarker,
    B: TeeBranch<T>,
{
    /// Whether to read another chunk, given the two branches' real `desiredSize`. Because
    /// the branch queue is the only buffer, `desiredSize` is exact — the tee pulls no more
    /// than the branches can hold. `unwrap_or(0)`: an errored branch (None) has no demand.
    fn should_pull(&self) -> bool {
        // How many more chunks each branch can take, or `None` once it has left.
        let room = {
            let state = self.shared.state.lock();
            [0, 1].map(|i| {
                let branch = &state.branches[i];
                // A queue that holds nothing never has room, so the read waiting on it, which is
                // why the branch asked, counts as room for one chunk.
                let waiting_read = self.high_water_marks[i] == 0 && branch.wants_chunk;
                branch.left.is_none().then_some(isize::from(waiting_read))
            })
        };
        let room = [0, 1]
            .map(|i| room[i].map(|extra| self.branches[i].desired_size().unwrap_or(0) + extra));
        let mut active = room.into_iter().flatten().peekable();
        if active.peek().is_none() {
            return false;
        }

        match self.backpressure_mode {
            BackpressureMode::Unbounded => true,
            BackpressureMode::SpecCompliant => active.any(|room| room > 0),
            BackpressureMode::SlowestConsumer => active.all(|room| room > 0),
            BackpressureMode::Aggregate => active.map(|room| room as i128).sum::<i128>() > 0,
        }
    }

    /// Marks what the branches asked so far as answered, and returns which of them have not left.
    /// Called before the chunk goes out, so that a branch which wants another one after it is heard.
    fn answer_demand(&self) -> [bool; 2] {
        let mut state = self.shared.state.lock();
        state.branches.each_mut().map(|branch| {
            branch.wants_chunk = false;
            branch.left.is_none()
        })
    }

    fn distribute_chunk(&self, chunk: T) {
        let active = self.answer_demand();
        // Enqueue fails only if a branch is already closed or errored. Its TeeSource reports that it
        // has left, so nothing is recorded here.
        if active[0] {
            let _ = self.branches[0].enqueue(chunk.clone());
        }
        if active[1] {
            let _ = self.branches[1].enqueue(chunk);
        }
    }

    /// Passes on the `len` bytes that the source wrote into a branch's buffer: the buffer to the read
    /// that lent it, and a copy to the other branch.
    fn distribute_filled(&self, loan: Loan, mut buffer: BytesMut, len: usize) {
        let active = self.answer_demand();
        let (lender, other) = (loan.branch, 1 - loan.branch);
        let chunk = |bytes| self.reader.0.byte_chunk(bytes);
        let Some(state) = self.branches[lender]
            .byte_state()
            .filter(|_| active[lender])
        else {
            // Nothing reads the buffer any more, so its bytes can move.
            buffer.truncate(len);
            if active[other] {
                let _ = self.branches[other].enqueue(chunk(buffer.freeze()));
            }
            return;
        };
        if active[other] {
            let copy = Bytes::copy_from_slice(&buffer[..len]);
            let _ = self.branches[other].enqueue(chunk(copy));
        }
        // Refused only if the branch has been cancelled or has failed since, and then its read has
        // no use for the bytes.
        let _ = state.respond(loan.read, buffer, len);
    }

    /// Reads the source once. With `may_fill`, the source of a byte tee can answer by filling a
    /// branch's buffer.
    async fn read_source(&self, may_fill: bool) -> StreamResult<SourceRead<T>> {
        let branches = self.branches.each_ref().map(TeeBranch::byte_state);
        let [Some(first), Some(second)] = branches.map(|state| state.filter(|_| may_fill)) else {
            let chunk = self.reader.0.read().await?;
            return Ok(chunk.map_or(SourceRead::End, SourceRead::Chunk));
        };
        let source = self.reader.0.byte_stream().clone();
        let mut read = ByteRead::for_tee(source, [first.clone(), second.clone()]);
        Ok(match poll_fn(|cx| read.poll_tee(cx)).await? {
            TeeRead::Filled { loan, buffer, len } => SourceRead::Filled { loan, buffer, len },
            TeeRead::Chunk(bytes) => SourceRead::Chunk(self.reader.0.byte_chunk(bytes)),
            TeeRead::End => SourceRead::End,
        })
    }

    fn close_branches(&self) {
        for branch in &self.branches {
            let _ = branch.close();
        }
    }

    fn error_branches(&self, err: StreamError) {
        for branch in &self.branches {
            branch.error(err.clone());
        }
    }

    /// What to do next, or `None` if that is to wait. With `source_closed`, a branch that has asked
    /// for a chunk is worth a read even if the mode has no room for one.
    fn poll_demand(&self, cx: &mut Context<'_>, source_closed: bool) -> Option<Demand> {
        self.shared.coordinator.register(cx.waker());
        // A branch that asked may have to wait for the other one to make room, and one that is
        // over its high-water mark takes a chunk without asking for the next.
        for branch in &self.branches {
            branch.wake_on_room(cx.waker());
        }
        let (waiting, both_left) = {
            let state = self.shared.state.lock();
            let waiting = state.branches.iter().any(BranchState::is_waiting);
            (waiting, state.both_left())
        };
        if both_left {
            return Some(Demand::BothLeft);
        }
        // Reading only for a branch that has asked since the last chunk went out is what keeps
        // the pull count exact: one whose queue that chunk has filled does not ask.
        if !waiting {
            None
        } else if self.should_pull() {
            Some(Demand::Chunk)
        } else {
            source_closed.then_some(Demand::End)
        }
    }

    async fn wait_until_both_left(&self) {
        poll_fn(|cx| {
            self.shared.coordinator.register(cx.waker());
            if self.shared.state.lock().both_left() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }

    async fn run(mut self) {
        let result = self.run_inner().await;
        self.finished = true;
        self.shared.finish_cancel(result);
    }

    /// Runs until the source ends or both branches leave. Returns what a branch `cancel()` that
    /// waits for the source should report.
    async fn run_inner(&self) -> StreamResult<()> {
        let mut source_closed = pin!(maybe_done(self.reader.closed()));
        // A chunk that was read in search of the end of stream, and waits for room.
        let mut held = None;
        loop {
            let holds_chunk = held.is_some();
            let demand = poll_fn(|cx| {
                let _ = source_closed.as_mut().poll(cx);
                let closed = source_closed.as_mut().output_mut();
                let look_for_end = matches!(closed, Some(Ok(()))) && !holds_chunk;
                if let Some(demand) = self.poll_demand(cx, look_for_end) {
                    return Poll::Ready(Ok(demand));
                }
                // The branches fail with the source, even while they are full and nothing is read.
                match closed {
                    Some(Err(err)) => Poll::Ready(Err(err.clone())),
                    _ => Poll::Pending,
                }
            })
            .await;
            let has_room = match demand {
                Ok(Demand::Chunk) => true,
                Ok(Demand::End) => false,
                Ok(Demand::BothLeft) => break,
                Err(err) => {
                    self.error_branches(err);
                    return Ok(());
                }
            };
            if let Some(chunk) = held.take() {
                self.distribute_chunk(chunk);
                continue;
            }

            // The source may have nothing for a long time, or ever.
            let both_left = pin!(self.wait_until_both_left());
            let read = pin!(self.read_source(has_room));
            match select(both_left, read).await {
                Either::Left(_) => break,
                Either::Right((Ok(SourceRead::Chunk(chunk)), _)) if has_room => {
                    self.distribute_chunk(chunk);
                }
                // A closed source can still hold a chunk that an abandoned read gave back.
                Either::Right((Ok(SourceRead::Chunk(chunk)), _)) => held = Some(chunk),
                Either::Right((Ok(SourceRead::Filled { loan, buffer, len }), _)) => {
                    self.distribute_filled(loan, buffer, len);
                }
                Either::Right((Ok(SourceRead::End), _)) => {
                    self.close_branches();
                    return Ok(());
                }
                Either::Right((Err(err), _)) => {
                    self.error_branches(err);
                    return Ok(());
                }
            }
        }

        let reason = self.shared.state.lock().cancel_reason();
        match reason {
            Some(reason) => self.reader.cancel(reason).await,
            // Dropping is not cancelling: the source is dropped with the reader.
            None => Ok(()),
        }
    }
}

impl<T, K, B> Drop for TeeCoordinator<T, K, B>
where
    T: MaybeSend + Clone + 'static,
    K: StreamTypeMarker,
    B: TeeBranch<T>,
{
    fn drop(&mut self) {
        // It panicked, or its runtime dropped it. Nothing will feed the branches any more.
        if !self.finished {
            self.error_branches(StreamError::TaskDropped);
            self.shared.finish_cancel(Err(StreamError::TaskDropped));
        }
    }
}

fn tee_sources<T: MaybeSend + 'static>(
    shared: &SharedPtr<TeeShared>,
) -> (TeeSource<T>, TeeSource<T>) {
    let source = |branch| TeeSource {
        shared: SharedPtr::clone(shared),
        branch,
        _phantom: PhantomData,
    };
    (source(0), source(1))
}

/// Sets up the two branches of a [`tee`](ReadableStream::tee), which `spawn`, `spawn_parts` or
/// `prepare` makes.
#[must_use = "nothing reads the stream until `spawn` or `prepare` makes the branches"]
pub struct TeeBuilder<T, K = DefaultStream>
where
    T: MaybeSend + Clone + 'static,
    K: StreamTypeMarker,
{
    mode: BackpressureMode,
    stream: ReadableStream<T, K>,
    /// `None` takes the default, which depends on the type of stream.
    branch1_strategy: Option<BoxedStrategy<T>>,
    branch2_strategy: Option<BoxedStrategy<T>>,
}

debug_by_name!([T: MaybeSend + Clone + 'static, K: StreamTypeMarker] TeeBuilder<T, K>);

impl<T, K> TeeBuilder<T, K>
where
    T: MaybeSend + Clone + 'static,
    K: StreamTypeMarker,
{
    fn new(stream: ReadableStream<T, K>) -> Self {
        Self {
            stream,
            mode: BackpressureMode::SpecCompliant,
            branch1_strategy: None,
            branch2_strategy: None,
        }
    }

    /// Sets how the branches share the demand on the source. The default is
    /// [`BackpressureMode::SpecCompliant`].
    pub fn backpressure_mode(mut self, mode: BackpressureMode) -> Self {
        self.mode = mode;
        self
    }
}

// Terminal methods for a default-stream tee: the branches are default streams.
impl<T: MaybeSend + Clone + 'static> TeeBuilder<T> {
    /// Sets the queuing strategy of the first branch.
    pub fn branch1_strategy<Strategy: QueuingStrategy<T> + MaybeSend + MaybeSync + 'static>(
        mut self,
        strategy: Strategy,
    ) -> Self {
        self.branch1_strategy = Some(Box::new(strategy));
        self
    }

    /// Sets the queuing strategy of the second branch.
    pub fn branch2_strategy<Strategy: QueuingStrategy<T> + MaybeSend + MaybeSync + 'static>(
        mut self,
        strategy: Strategy,
    ) -> Self {
        self.branch2_strategy = Some(Box::new(strategy));
        self
    }

    /// Sets the queuing strategy of both branches.
    pub fn strategy<Strategy: QueuingStrategy<T> + MaybeSend + MaybeSync + 'static + Clone>(
        mut self,
        strategy: Strategy,
    ) -> Self {
        self.branch1_strategy = Some(Box::new(strategy.clone()));
        self.branch2_strategy = Some(Box::new(strategy));
        self
    }

    /// Prepare without spawning: returns streams + futures for coordinator and branches
    pub fn prepare(
        self,
    ) -> (
        ReadableStream<T>,
        ReadableStream<T>,
        impl Future<Output = ()>, // coordinator future
        impl Future<Output = ()>, // branch1 future
        impl Future<Output = ()>, // branch2 future
    ) {
        let [strategy1, strategy2] = [self.branch1_strategy, self.branch2_strategy]
            .map(|strategy| strategy.unwrap_or_else(|| Box::new(CountQueuingStrategy::new(1))));
        self.stream.tee_inner(self.mode, strategy1, strategy2)
    }

    /// Spawn the coordinator and both branches in a single task
    ///
    /// The task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn<F, R>(self, spawn_fn: F) -> (ReadableStream<T>, ReadableStream<T>)
    where
        F: FnOnce(PlatformFuture<'static, ()>) -> R,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare();
        let fut = async move {
            futures::join!(coord_fut, rfut1, rfut2);
        };
        spawn_fn(Box::pin(fut));
        (stream1, stream2)
    }

    /// Spawn each part separately
    ///
    /// Each task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn_parts<R1, R2, R3, F1, F2, F3>(
        self,
        coordinator_spawn: F1,
        branch1_spawn: F2,
        branch2_spawn: F3,
    ) -> (ReadableStream<T>, ReadableStream<T>)
    where
        F1: FnOnce(PlatformFuture<'static, ()>) -> R1,
        F2: FnOnce(PlatformFuture<'static, ()>) -> R2,
        F3: FnOnce(PlatformFuture<'static, ()>) -> R3,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare();
        coordinator_spawn(Box::pin(coord_fut));
        branch1_spawn(Box::pin(rfut1));
        branch2_spawn(Box::pin(rfut2));
        (stream1, stream2)
    }
}

// Terminal methods for a byte-stream tee: the branches are byte streams, so a consumer
// can `get_byob_reader()` on either branch.
impl TeeBuilder<Bytes, ByteStream> {
    /// Sets the high-water mark of the first branch, in bytes. The default is 0.
    pub fn branch1_high_water_mark(mut self, bytes: usize) -> Self {
        self.branch1_strategy = Some(Box::new(ByteLengthQueuingStrategy::new(bytes)));
        self
    }

    /// Sets the high-water mark of the second branch, in bytes. The default is 0.
    pub fn branch2_high_water_mark(mut self, bytes: usize) -> Self {
        self.branch2_strategy = Some(Box::new(ByteLengthQueuingStrategy::new(bytes)));
        self
    }

    /// Sets the high-water mark of both branches, in bytes. The default is 0.
    pub fn high_water_mark(self, bytes: usize) -> Self {
        self.branch1_high_water_mark(bytes)
            .branch2_high_water_mark(bytes)
    }

    /// Prepare without spawning: returns byte branches + futures for coordinator and branches
    pub fn prepare(
        self,
    ) -> (
        ReadableStream<Bytes, ByteStream>,
        ReadableStream<Bytes, ByteStream>,
        impl Future<Output = ()>, // coordinator future
        impl Future<Output = ()>, // branch1 future
        impl Future<Output = ()>, // branch2 future
    ) {
        let high_water_marks = [self.branch1_strategy, self.branch2_strategy]
            .map(|strategy| strategy.map_or(0, |strategy| strategy.high_water_mark()));
        self.stream.tee_inner_bytes(self.mode, high_water_marks)
    }

    /// Spawn the coordinator and both branches in a single task
    ///
    /// The task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn<F, R>(
        self,
        spawn_fn: F,
    ) -> (
        ReadableStream<Bytes, ByteStream>,
        ReadableStream<Bytes, ByteStream>,
    )
    where
        F: FnOnce(PlatformFuture<'static, ()>) -> R,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare();
        let fut = async move {
            futures::join!(coord_fut, rfut1, rfut2);
        };
        spawn_fn(Box::pin(fut));
        (stream1, stream2)
    }

    /// Spawn each part separately
    ///
    /// Each task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn_parts<R1, R2, R3, F1, F2, F3>(
        self,
        coordinator_spawn: F1,
        branch1_spawn: F2,
        branch2_spawn: F3,
    ) -> (
        ReadableStream<Bytes, ByteStream>,
        ReadableStream<Bytes, ByteStream>,
    )
    where
        F1: FnOnce(PlatformFuture<'static, ()>) -> R1,
        F2: FnOnce(PlatformFuture<'static, ()>) -> R2,
        F3: FnOnce(PlatformFuture<'static, ()>) -> R3,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare();
        coordinator_spawn(Box::pin(coord_fut));
        branch1_spawn(Box::pin(rfut1));
        branch2_spawn(Box::pin(rfut2));
        (stream1, stream2)
    }
}

impl<T: MaybeSend + Clone + 'static, K: StreamTypeMarker> ReadableStream<T, K> {
    fn tee_inner(
        self,
        mode: BackpressureMode,
        branch1_strategy: BoxedStrategy<T>,
        branch2_strategy: BoxedStrategy<T>,
    ) -> (
        ReadableStream<T>,
        ReadableStream<T>,
        impl Future<Output = ()>, // coordinator future
        impl Future<Output = ()>, // branch1 future
        impl Future<Output = ()>, // branch2 future
    ) {
        let reader = self.get_reader();

        let shared = SharedPtr::new(TeeShared::default());
        let (source1, source2) = tee_sources(&shared);
        let high_water_marks = [
            branch1_strategy.high_water_mark(),
            branch2_strategy.high_water_mark(),
        ];

        // Build the branch streams first, then clone their controllers for the
        // coordinator to enqueue into.
        let (stream1, rfut1) = ReadableStream::new_inner(source1, branch1_strategy);
        let (stream2, rfut2) = ReadableStream::new_inner(source2, branch2_strategy);

        let coordinator = TeeCoordinator {
            reader,
            branches: [
                (**stream1.controller()).clone(),
                (**stream2.controller()).clone(),
            ],
            high_water_marks,
            backpressure_mode: mode,
            shared,
            finished: false,
        };

        let coordinator_fut = coordinator.run();

        (stream1, stream2, coordinator_fut, rfut1, rfut2)
    }

    /// Splits the stream into two branches that each receive every chunk.
    ///
    /// Cancelling or dropping one branch only detaches it, and the other goes on. Once both have
    /// left, the source is cancelled if either branch was. A reason from one branch, or the same one
    /// from both, is passed on as it is. Two different ones become one error that holds a
    /// [`TeeCancelReasons`]. The branch that leaves last reports how the cancel went. If both were
    /// dropped, the source is dropped too, without a call to its `cancel()`.
    ///
    /// If the source fails, both branches fail at once and drop the chunks they still hold.
    ///
    /// The source of a byte stream can fill the buffer of a `read_owned` waiting on a branch, which
    /// [`byob_request`](super::ReadableByteStreamController::byob_request) gives it. What it writes there
    /// goes to that read without a copy, and the other branch gets a copy, so neither gets more at a time
    /// than the buffer holds. A chunk that the source enqueues instead reaches both branches whole. If
    /// the source closes the stream while it holds the buffer, neither branch ends until it gives the
    /// buffer back.
    ///
    /// By default each branch has a high-water mark of 1 chunk, or of 0 for a byte stream, which is
    /// then read only while a branch is.
    pub fn tee(self) -> TeeBuilder<T, K> {
        TeeBuilder::new(self)
    }
}

// Byte tee path: the branches are built as byte streams (BYOB-capable), so a consumer can
// `get_byob_reader()` on a branch.
impl ReadableStream<Bytes, ByteStream> {
    fn tee_inner_bytes(
        self,
        mode: BackpressureMode,
        high_water_marks: [usize; 2],
    ) -> (
        ReadableStream<Bytes, ByteStream>,
        ReadableStream<Bytes, ByteStream>,
        impl Future<Output = ()>, // coordinator future
        impl Future<Output = ()>, // branch1 future
        impl Future<Output = ()>, // branch2 future
    ) {
        let reader = self.get_reader();

        let shared = SharedPtr::new(TeeShared::default());
        let (source1, source2) = tee_sources::<Bytes>(&shared);

        let (stream1, rfut1) = ReadableStream::new_bytes_inner(source1, high_water_marks[0]);
        let (stream2, rfut2) = ReadableStream::new_bytes_inner(source2, high_water_marks[1]);

        let coordinator = TeeCoordinator {
            reader,
            branches: [
                stream1.handle.byte_stream().clone(),
                stream2.handle.byte_stream().clone(),
            ],
            high_water_marks,
            backpressure_mode: mode,
            shared,
            finished: false,
        };

        let coordinator_fut = coordinator.run();

        (stream1, stream2, coordinator_fut, rfut1, rfut2)
    }
}
