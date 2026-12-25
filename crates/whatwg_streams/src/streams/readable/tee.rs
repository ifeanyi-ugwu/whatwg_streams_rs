use super::{
    ByteStream, DefaultStream, ReadableByteSource, ReadableByteStreamController, ReadableSource,
    ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader, StreamError,
    StreamTypeMarker,
};
use crate::platform::{MaybeSend, SharedPtr};
use crate::streams::byte_state::ByteStreamState;
use crate::streams::shared::StreamResult;
use crate::streams::{CountQueuingStrategy, QueuingStrategy, Unlocked};
use bytes::Bytes;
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

// ===== Tee implementation =====
//
// The tee follows the spec model (whatwg ReadableStreamDefaultTee): the coordinator
// reads one chunk from the source and enqueues it directly into both branch
// controllers. Each branch is a real ReadableStream whose only buffer is its own
// queue, so pulling is gated by the branches' real `desiredSize` — pull counts are
// exact and backpressure is automatic. Each branch's `TeeSource` is a pure signal that
// asks the coordinator for a chunk when the branch wants data.

#[derive(Debug, Clone)]
pub struct TeeConfig {
    pub backpressure_mode: BackpressureMode,
    pub branch1_hwm: Option<usize>,
    pub branch2_hwm: Option<usize>,
    pub max_buffer_per_branch: Option<usize>,
}

impl Default for TeeConfig {
    fn default() -> Self {
        Self {
            backpressure_mode: BackpressureMode::Unbounded,
            branch1_hwm: None,
            branch2_hwm: None,
            max_buffer_per_branch: Some(1000),
        }
    }
}

/// How the tee decides when to pull, when the two branches consume at different rates.
///
/// The spec tee backpressures to the *faster* branch, so a slower branch buffers
/// without bound (in browsers, a pending slow branch can deadlock the faster one). This
/// is a known, discussed limitation — see whatwg/streams #506 (does teeing assume
/// unlimited internal buffering?), #1235 (backpressure should follow the slowest
/// branch), and #1186 (bounded/realtime buffering). The non-spec modes below address it.
///
/// A branch with a high-water mark of 0 never has buffer space. It has demand while a read or a
/// `ready()` is waiting on it, and that counts as space for one chunk.
///
/// The end of the stream needs no space. Once the source has closed, a branch that has taken every
/// chunk ends even if the other one is full. A source that closes only when it is pulled again
/// after its last chunk has not closed yet, and that pull waits for space like any other.
#[derive(Debug, Clone)]
pub enum BackpressureMode {
    /// Matches the behavior of `ReadableStream.prototype.tee()` in the WHATWG Streams spec.
    ///
    /// - Pulls if *either branch* has demand (the faster consumer drives progress).  
    /// - Every pulled chunk is cloned and enqueued into *both* branches.  
    /// - The slower consumer buffers unboundedly (no backpressure limit applied).  
    /// - ⚠️ This can lead to unbounded memory use if one branch lags indefinitely.
    SpecCompliant,

    /// Always pulls if at least one branch is active, ignoring per-branch limits.  
    /// - Ignores backpressure entirely.  
    /// - Every chunk is cloned and sent to all active branches.  
    /// - Can quickly lead to runaway memory usage if consumers stall.  
    /// - ⚠️ Not part of the WHATWG spec — this is a "push at all costs" mode.
    Unbounded,

    /// Both branches must have buffer space before a pull is made.  
    /// - The slowest consumer throttles the entire stream.  
    /// - Prevents unbounded buffering.  
    /// - Sacrifices throughput if one branch is consistently slower.  
    /// - Useful when strict fairness between consumers is required.
    /// - With high-water marks of 0, a chunk is pulled only while both branches are being read.
    SlowestConsumer,

    /// Pulls based on the *combined demand* of both branches.
    /// - A pull is allowed if the sum of buffered items across both branches
    ///   is less than the sum of their individual high-water marks.
    /// - This adapts to per-branch configuration instead of using a fixed
    ///   multiple of a single buffer size.
    /// - Balances throughput and safety by allowing temporary imbalance,
    ///   while preventing total buffer growth from exceeding the combined limit.
    /// - With high-water marks of 0, a branch that holds an unread chunk holds the other one back
    ///   until it has taken that chunk.
    Aggregate,
}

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
                        Some(StreamError::other(BothReasons { first, second }))
                    }
                    (first, second) => first.or(second),
                };
            }
        }
        cancelled.then_some(reasons)
    }
}

/// Why the source of a tee is cancelled if each branch gave a reason. The spec passes on an array.
#[derive(Debug)]
struct BothReasons {
    first: StreamError,
    second: StreamError,
}

impl fmt::Display for BothReasons {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}; {}", self.first, self.second)
    }
}

impl Error for BothReasons {
    /// An error has one source, and the second reason is only in the message.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.first)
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
    fn error(&self, error: StreamError) -> StreamResult<()>;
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
    fn error(&self, error: StreamError) -> StreamResult<()> {
        ReadableStreamDefaultController::error(self, error)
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
    fn error(&self, error: StreamError) -> StreamResult<()> {
        ByteStreamState::error(self, error);
        Ok(())
    }
}

/// The source of one tee branch. It holds no buffer: its `pull()` only signals the
/// coordinator that this branch wants a chunk, and the coordinator enqueues into the
/// branch's controller externally. The branch's own queue is the single buffer.
pub struct TeeSource<T: MaybeSend + 'static> {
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
// chunk into the branch's byte controller. The branches refcount-share one Bytes rather
// than copying (the spec clones via CloneAsUint8Array because JS ArrayBuffers are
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

struct TeeCoordinator<T, Source, StreamType, LockState, B>
where
    T: MaybeSend + Clone + 'static,
    StreamType: StreamTypeMarker,
    B: TeeBranch<T>,
{
    reader: ReadableStreamDefaultReader<T, Source, StreamType, LockState>,
    branches: [B; 2],
    high_water_marks: [usize; 2],
    backpressure_mode: BackpressureMode,
    shared: SharedPtr<TeeShared>,
    /// Set once the branches have been told how the tee ended.
    finished: bool,
}

impl<T, Source, StreamType, LockState, B> TeeCoordinator<T, Source, StreamType, LockState, B>
where
    T: MaybeSend + Clone + 'static,
    StreamType: StreamTypeMarker,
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

    fn distribute_chunk(&self, chunk: T) {
        let active = {
            let mut state = self.shared.state.lock();
            // This chunk answers what was asked so far. Cleared before the chunk goes out, so
            // that a branch which wants another one after it is heard.
            state.branches.each_mut().map(|branch| {
                branch.wants_chunk = false;
                branch.left.is_none()
            })
        };
        // Enqueue fails only if a branch is already closed or errored. Its TeeSource reports that it
        // has left, so nothing is recorded here.
        if active[0] {
            let _ = self.branches[0].enqueue(chunk.clone());
        }
        if active[1] {
            let _ = self.branches[1].enqueue(chunk);
        }
    }

    fn close_branches(&self) {
        for branch in &self.branches {
            let _ = branch.close();
        }
    }

    fn error_branches(&self, err: StreamError) {
        for branch in &self.branches {
            let _ = branch.error(err.clone());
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
            let read = pin!(self.reader.read());
            match select(both_left, read).await {
                Either::Left(_) => break,
                Either::Right((Ok(Some(chunk)), _)) if has_room => self.distribute_chunk(chunk),
                // A closed source can still hold a chunk that an abandoned read gave back.
                Either::Right((Ok(Some(chunk)), _)) => held = Some(chunk),
                Either::Right((Ok(None), _)) => {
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

impl<T, Source, StreamType, LockState, B> Drop
    for TeeCoordinator<T, Source, StreamType, LockState, B>
where
    T: MaybeSend + Clone + 'static,
    StreamType: StreamTypeMarker,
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

pub struct TeeBuilder<T, Source, S>
where
    T: MaybeSend + Clone + 'static,
    Source: MaybeSend + 'static,
    S: StreamTypeMarker,
{
    mode: BackpressureMode,
    stream: ReadableStream<T, Source, S, Unlocked>,
    /// `None` takes the default, which depends on the type of stream.
    branch1_strategy: Option<crate::platform::BoxedStrategyStatic<T>>,
    branch2_strategy: Option<crate::platform::BoxedStrategyStatic<T>>,
}

impl<T: MaybeSend + 'static, Source, S> TeeBuilder<T, Source, S>
where
    T: Clone,
    Source: MaybeSend + 'static,
    S: StreamTypeMarker,
{
    fn new(stream: ReadableStream<T, Source, S, Unlocked>) -> Self {
        Self {
            stream,
            mode: BackpressureMode::SpecCompliant,
            branch1_strategy: None,
            branch2_strategy: None,
        }
    }

    fn strategy_or_default(
        strategy: Option<crate::platform::BoxedStrategyStatic<T>>,
        high_water_mark: usize,
    ) -> crate::platform::BoxedStrategyStatic<T> {
        strategy.unwrap_or_else(|| Box::new(CountQueuingStrategy::new(high_water_mark)))
    }

    pub fn backpressure_mode(mut self, mode: BackpressureMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set queuing strategy for the first branch
    pub fn branch1_strategy<Strategy: QueuingStrategy<T> + MaybeSend + 'static>(
        mut self,
        strategy: Strategy,
    ) -> Self {
        self.branch1_strategy = Some(Box::new(strategy));
        self
    }

    /// Set queuing strategy for the second branch
    pub fn branch2_strategy<Strategy: QueuingStrategy<T> + MaybeSend + 'static>(
        mut self,
        strategy: Strategy,
    ) -> Self {
        self.branch2_strategy = Some(Box::new(strategy));
        self
    }

    /// Set the same queuing strategy for both branches
    pub fn strategy<Strategy: QueuingStrategy<T> + MaybeSend + 'static + Clone>(
        mut self,
        strategy: Strategy,
    ) -> Self {
        self.branch1_strategy = Some(Box::new(strategy.clone()));
        self.branch2_strategy = Some(Box::new(strategy));
        self
    }
}

// Terminal methods for a default-stream tee: the branches are default streams.
#[allow(clippy::type_complexity)]
impl<T: MaybeSend + 'static, Source> TeeBuilder<T, Source, DefaultStream>
where
    T: Clone,
    Source: MaybeSend + 'static,
{
    /// Prepare without spawning: returns streams + futures for coordinator and branches
    pub fn prepare(
        self,
    ) -> Result<
        (
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
            impl Future<Output = ()>, // coordinator future
            impl Future<Output = ()>, // branch1 future
            impl Future<Output = ()>, // branch2 future
        ),
        StreamError,
    > {
        let strategy1 = Self::strategy_or_default(self.branch1_strategy, 1);
        let strategy2 = Self::strategy_or_default(self.branch2_strategy, 1);
        self.stream.tee_inner(self.mode, strategy1, strategy2)
    }

    /// Spawn the coordinator and both branches in a single task using owned closures
    pub fn spawn<F, R>(
        self,
        spawn_fn: F,
    ) -> Result<
        (
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
        ),
        StreamError,
    >
    where
        F: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare()?;
        let fut = async move {
            futures::join!(coord_fut, rfut1, rfut2);
        };
        spawn_fn(Box::pin(fut));
        Ok((stream1, stream2))
    }

    /// Spawn the coordinator and both branches in a single task using a 'static function reference.
    pub fn spawn_ref<F, R>(
        self,
        spawn_fn: &'static F,
    ) -> Result<
        (
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
        ),
        StreamError,
    >
    where
        F: Fn(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare()?;
        let fut = async move {
            futures::join!(coord_fut, rfut1, rfut2);
        };
        spawn_fn(Box::pin(fut));
        Ok((stream1, stream2))
    }

    /// Spawn each part separately using owned closures
    pub fn spawn_parts<R1, R2, R3, F1, F2, F3>(
        self,
        coordinator_spawn: F1,
        branch1_spawn: F2,
        branch2_spawn: F3,
    ) -> Result<
        (
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
        ),
        StreamError,
    >
    where
        F1: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R1,
        F2: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R2,
        F3: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R3,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare()?;
        coordinator_spawn(Box::pin(coord_fut));
        branch1_spawn(Box::pin(rfut1));
        branch2_spawn(Box::pin(rfut2));
        Ok((stream1, stream2))
    }

    /// Spawn each part separately using static function references
    pub fn spawn_parts_ref<R1, R2, R3, F1, F2, F3>(
        self,
        coordinator_spawn: &'static F1,
        branch1_spawn: &'static F2,
        branch2_spawn: &'static F3,
    ) -> Result<
        (
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
        ),
        StreamError,
    >
    where
        F1: Fn(crate::platform::PlatformFuture<'static, ()>) -> R1,
        F2: Fn(crate::platform::PlatformFuture<'static, ()>) -> R2,
        F3: Fn(crate::platform::PlatformFuture<'static, ()>) -> R3,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare()?;
        coordinator_spawn(Box::pin(coord_fut));
        branch1_spawn(Box::pin(rfut1));
        branch2_spawn(Box::pin(rfut2));
        Ok((stream1, stream2))
    }
}

// Terminal methods for a byte-stream tee: the branches are byte streams, so a consumer
// can `get_byob_reader()` on either branch. Config (backpressure_mode/strategies) is
// shared with the default tee via the universal TeeBuilder impl above.
#[allow(clippy::type_complexity)]
impl<Source> TeeBuilder<Bytes, Source, ByteStream>
where
    Source: ReadableByteSource,
{
    /// Prepare without spawning: returns byte branches + futures for coordinator and branches
    pub fn prepare(
        self,
    ) -> Result<
        (
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
            impl Future<Output = ()>, // coordinator future
            impl Future<Output = ()>, // branch1 future
            impl Future<Output = ()>, // branch2 future
        ),
        StreamError,
    > {
        let strategy1 = Self::strategy_or_default(self.branch1_strategy, 0);
        let strategy2 = Self::strategy_or_default(self.branch2_strategy, 0);
        self.stream.tee_inner_bytes(self.mode, strategy1, strategy2)
    }

    /// Spawn the coordinator and both branches in a single task using owned closures
    pub fn spawn<F, R>(
        self,
        spawn_fn: F,
    ) -> Result<
        (
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
        ),
        StreamError,
    >
    where
        F: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare()?;
        let fut = async move {
            futures::join!(coord_fut, rfut1, rfut2);
        };
        spawn_fn(Box::pin(fut));
        Ok((stream1, stream2))
    }

    /// Spawn the coordinator and both branches in a single task using a 'static function reference.
    pub fn spawn_ref<F, R>(
        self,
        spawn_fn: &'static F,
    ) -> Result<
        (
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
        ),
        StreamError,
    >
    where
        F: Fn(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare()?;
        let fut = async move {
            futures::join!(coord_fut, rfut1, rfut2);
        };
        spawn_fn(Box::pin(fut));
        Ok((stream1, stream2))
    }

    /// Spawn each part separately using owned closures
    pub fn spawn_parts<R1, R2, R3, F1, F2, F3>(
        self,
        coordinator_spawn: F1,
        branch1_spawn: F2,
        branch2_spawn: F3,
    ) -> Result<
        (
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
        ),
        StreamError,
    >
    where
        F1: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R1,
        F2: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R2,
        F3: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R3,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare()?;
        coordinator_spawn(Box::pin(coord_fut));
        branch1_spawn(Box::pin(rfut1));
        branch2_spawn(Box::pin(rfut2));
        Ok((stream1, stream2))
    }

    /// Spawn each part separately using static function references
    pub fn spawn_parts_ref<R1, R2, R3, F1, F2, F3>(
        self,
        coordinator_spawn: &'static F1,
        branch1_spawn: &'static F2,
        branch2_spawn: &'static F3,
    ) -> Result<
        (
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
        ),
        StreamError,
    >
    where
        F1: Fn(crate::platform::PlatformFuture<'static, ()>) -> R1,
        F2: Fn(crate::platform::PlatformFuture<'static, ()>) -> R2,
        F3: Fn(crate::platform::PlatformFuture<'static, ()>) -> R3,
    {
        let (stream1, stream2, coord_fut, rfut1, rfut2) = self.prepare()?;
        coordinator_spawn(Box::pin(coord_fut));
        branch1_spawn(Box::pin(rfut1));
        branch2_spawn(Box::pin(rfut2));
        Ok((stream1, stream2))
    }
}

#[allow(clippy::type_complexity)]
impl<T: MaybeSend + 'static, Source, S> ReadableStream<T, Source, S, Unlocked>
where
    T: Clone,
    Source: MaybeSend + 'static,
    S: StreamTypeMarker,
{
    fn tee_inner(
        self,
        mode: BackpressureMode,
        branch1_strategy: crate::platform::BoxedStrategyStatic<T>,
        branch2_strategy: crate::platform::BoxedStrategyStatic<T>,
    ) -> Result<
        (
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
            ReadableStream<T, TeeSource<T>, DefaultStream, Unlocked>,
            impl Future<Output = ()>, // coordinator future
            impl Future<Output = ()>, // branch1 future
            impl Future<Output = ()>, // branch2 future
        ),
        StreamError,
    > {
        let (_, reader) = self.get_reader()?;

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
            branches: [(*stream1.controller).clone(), (*stream2.controller).clone()],
            high_water_marks,
            backpressure_mode: mode,
            shared,
            finished: false,
        };

        let coordinator_fut = coordinator.run();

        Ok((stream1, stream2, coordinator_fut, rfut1, rfut2))
    }

    /// Splits the stream into two branches that each receive every chunk.
    ///
    /// Cancelling or dropping one branch only detaches it, and the other goes on. Once both have
    /// left, the source is cancelled if either branch was. A reason from one branch, or the same one
    /// from both, is passed on as it is. Two different ones become one error, which displays both,
    /// the first branch's first, joined by `"; "`, and has the first branch's as its
    /// [`source`](std::error::Error::source). The branch that leaves last reports how the cancel
    /// went. If both were dropped, the source is dropped too, without a call to its `cancel()`.
    ///
    /// If the source fails, both branches fail at once and drop the chunks they still hold.
    ///
    /// By default each branch has a high-water mark of 1 chunk, or of 0 for a byte stream, which is
    /// then read only while a branch is.
    pub fn tee(self) -> TeeBuilder<T, Source, S> {
        TeeBuilder::new(self)
    }
}

// Byte tee path: the coordinator reads Bytes chunks from the source and enqueues them
// into both branches by refcount, identical to the default tee. The branches are built
// as byte streams (BYOB-capable), so a consumer can `get_byob_reader()` on a branch.
#[allow(clippy::type_complexity)]
impl<Source> ReadableStream<Bytes, Source, ByteStream, Unlocked>
where
    Source: ReadableByteSource,
{
    fn tee_inner_bytes(
        self,
        mode: BackpressureMode,
        branch1_strategy: crate::platform::BoxedStrategyStatic<Bytes>,
        branch2_strategy: crate::platform::BoxedStrategyStatic<Bytes>,
    ) -> Result<
        (
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
            ReadableStream<Bytes, TeeSource<Bytes>, ByteStream, Unlocked>,
            impl Future<Output = ()>, // coordinator future
            impl Future<Output = ()>, // branch1 future
            impl Future<Output = ()>, // branch2 future
        ),
        StreamError,
    > {
        let (_, reader) = self.get_reader()?;

        let shared = SharedPtr::new(TeeShared::default());
        let (source1, source2) = tee_sources::<Bytes>(&shared);
        let high_water_marks = [
            branch1_strategy.high_water_mark(),
            branch2_strategy.high_water_mark(),
        ];

        let (stream1, rfut1) = ReadableStream::new_bytes_inner(source1, branch1_strategy);
        let (stream2, rfut2) = ReadableStream::new_bytes_inner(source2, branch2_strategy);

        let coordinator = TeeCoordinator {
            reader,
            branches: [stream1.byte_stream().clone(), stream2.byte_stream().clone()],
            high_water_marks,
            backpressure_mode: mode,
            shared,
            finished: false,
        };

        let coordinator_fut = coordinator.run();

        Ok((stream1, stream2, coordinator_fut, rfut1, rfut2))
    }
}
