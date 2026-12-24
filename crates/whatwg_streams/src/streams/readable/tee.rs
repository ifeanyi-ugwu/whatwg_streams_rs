use super::{
    ByteStream, DefaultStream, ReadableByteSource, ReadableByteStreamController, ReadableSource,
    ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader, StreamError,
    StreamTypeMarker,
};
use crate::platform::{MaybeSend, SharedPtr};
use crate::streams::shared::StreamResult;
use crate::streams::{CountQueuingStrategy, QueuingStrategy, Unlocked};
use bytes::Bytes;
use futures::future::poll_fn;
use parking_lot::Mutex;
use std::{
    future::Future,
    marker::PhantomData,
    sync::atomic::{AtomicBool, Ordering},
    task::{Poll, Waker},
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
    SlowestConsumer,

    /// Pulls based on the *combined demand* of both branches.
    /// - A pull is allowed if the sum of buffered items across both branches
    ///   is less than the sum of their individual high-water marks.
    /// - This adapts to per-branch configuration instead of using a fixed
    ///   multiple of a single buffer size.
    /// - Balances throughput and safety by allowing temporary imbalance,
    ///   while preventing total buffer growth from exceeding the combined limit.
    Aggregate,
}

#[derive(Clone)]
struct AsyncSignal {
    waker: SharedPtr<Mutex<Option<Waker>>>,
    signaled: SharedPtr<AtomicBool>,
}

impl AsyncSignal {
    pub fn new() -> Self {
        Self {
            waker: SharedPtr::new(Mutex::new(None)),
            signaled: SharedPtr::new(AtomicBool::new(false)),
        }
    }

    pub async fn wait(&self) {
        poll_fn(|cx| {
            if self.signaled.swap(false, Ordering::AcqRel) {
                return Poll::Ready(());
            }
            *self.waker.lock() = Some(cx.waker().clone());
            // Recheck after registering to avoid race
            if self.signaled.swap(false, Ordering::AcqRel) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }

    pub fn signal(&self) {
        self.signaled.store(true, Ordering::Release);
        if let Some(w) = self.waker.lock().take() {
            w.wake();
        }
    }
}

/// Shared cancel coordination for a tee pair.
///
/// When both tee branches cancel, the coordinator calls source.cancel() and
/// broadcasts the result here.  The "second" branch cancel() waits on this
/// so the caller receives the source cancel error rather than Ok(()).
/// `complete()` is idempotent — the first call wins; subsequent calls are no-ops.
struct TeeCancelResult {
    result: Mutex<Option<StreamResult<()>>>,
    waker: futures::task::AtomicWaker,
}

impl TeeCancelResult {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            waker: futures::task::AtomicWaker::new(),
        }
    }

    fn complete(&self, result: StreamResult<()>) {
        let mut lock = self.result.lock();
        if lock.is_some() {
            return; // already completed — first call wins
        }
        *lock = Some(result);
        drop(lock);
        self.waker.wake();
    }

    fn is_done(&self) -> bool {
        self.result.lock().is_some()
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
    fn close(&self) -> StreamResult<()> {
        ReadableStreamDefaultController::close(self)
    }
    fn error(&self, error: StreamError) -> StreamResult<()> {
        ReadableStreamDefaultController::error(self, error)
    }
}

impl TeeBranch<Bytes> for ReadableByteStreamController {
    fn enqueue(&self, chunk: Bytes) -> StreamResult<()> {
        ReadableByteStreamController::enqueue(self, chunk)
    }
    fn desired_size(&self) -> Option<isize> {
        ReadableByteStreamController::desired_size(self)
    }
    fn close(&self) -> StreamResult<()> {
        ReadableByteStreamController::close(self)
    }
    fn error(&self, error: StreamError) -> StreamResult<()> {
        ReadableByteStreamController::error(self, error)
    }
}

/// The source of one tee branch. It holds no buffer: its `pull()` only signals the
/// coordinator that this branch wants a chunk, and the coordinator enqueues into the
/// branch's controller externally. The branch's own queue is the single buffer.
pub struct TeeSource<T: MaybeSend + 'static> {
    branch_canceled: SharedPtr<AtomicBool>,

    // Branch → coordinator: "this branch wants data". Shared by both branches; the
    // coordinator coalesces (an AtomicBool collapses concurrent signals into one wake).
    pull_signal: AsyncSignal,

    // Cancel coordination — both TeeSource instances share these.
    first_cancel_done: SharedPtr<AtomicBool>,
    cancel_result: SharedPtr<TeeCancelResult>,

    _phantom: PhantomData<fn() -> T>,
}

impl<T: MaybeSend + 'static> TeeSource<T> {
    /// Cancel coordination shared by the default and byte sources. The first branch
    /// to cancel resolves immediately; the second waits for the coordinator to run
    /// the source's cancel and propagates its result.
    async fn cancel_coordinated(&mut self) -> StreamResult<()> {
        // first_cancel_done.swap(true) returns the OLD value.
        // If false → we are the FIRST branch to cancel; return Ok(()) immediately.
        // If true  → we are the SECOND branch; wait for the coordinator to call
        //            source.cancel() and propagate its result.
        // Set before branch_canceled, so a coordinator that finds both branches gone also sees
        // that one of them was cancelled, not dropped.
        let is_second = self.first_cancel_done.swap(true, Ordering::AcqRel);

        self.branch_canceled.store(true, Ordering::Release);
        // Wake the coordinator so it notices this branch is gone (and, if both are,
        // cancels the source).
        self.pull_signal.signal();

        if !is_second {
            return Ok(());
        }

        let cancel_result = SharedPtr::clone(&self.cancel_result);
        poll_fn(move |cx| {
            if cancel_result.is_done() {
                return std::task::Poll::Ready(());
            }
            cancel_result.waker.register(cx.waker());
            if cancel_result.is_done() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;

        self.cancel_result.result.lock().clone().unwrap_or(Ok(()))
    }
}

impl<T: MaybeSend + 'static> Drop for TeeSource<T> {
    fn drop(&mut self) {
        // The branch can take no more chunks, and the coordinator may be waiting for it to ask.
        self.branch_canceled.store(true, Ordering::Release);
        self.pull_signal.signal();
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
        self.pull_signal.signal();
        Ok(())
    }

    async fn cancel(&mut self, _reason: Option<String>) -> StreamResult<()> {
        self.cancel_coordinated().await
    }
}

// A byte stream's tee yields byte (BYOB-capable) branches: the coordinator enqueues each
// chunk into the branch's byte controller. The branches refcount-share one Bytes rather
// than copying (the spec clones via CloneAsUint8Array because JS ArrayBuffers are
// mutable; Bytes is immutable, so sharing is observably identical and safe — BYOB reads
// copy into the caller's own buffer, never mutating the shared chunk).
impl ReadableByteSource for TeeSource<Bytes> {
    async fn pull(&mut self, _controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        // Identical to the default branch: signal the coordinator and return. This pull
        // enqueues nothing, so the byte task's pull gate (edge-triggered on buffer growth
        // — see mark_pull_completed) does not re-arm, so no busy loop. The coordinator's
        // out-of-band enqueue then reaches a parked read via the byte task's serve gate.
        self.pull_signal.signal();
        Ok(())
    }

    async fn cancel(&mut self, _reason: Option<String>) -> StreamResult<()> {
        self.cancel_coordinated().await
    }
}

struct TeeCoordinator<T, Source, StreamType, LockState, B>
where
    T: MaybeSend + Clone + 'static,
    StreamType: StreamTypeMarker,
    B: TeeBranch<T>,
{
    reader: ReadableStreamDefaultReader<T, Source, StreamType, LockState>,

    branch1: B,
    branch2: B,

    branch1_canceled: SharedPtr<AtomicBool>,
    branch2_canceled: SharedPtr<AtomicBool>,

    // Whether either branch was cancelled, where branchN_canceled also covers a dropped one.
    any_cancel: SharedPtr<AtomicBool>,
    cancel_result: SharedPtr<TeeCancelResult>,

    backpressure_mode: BackpressureMode,

    // A branch's pull() signals this; the coordinator waits on it for the next demand.
    pull_signal: AsyncSignal,
}

impl<T: MaybeSend + 'static, Source, StreamType, LockState, B>
    TeeCoordinator<T, Source, StreamType, LockState, B>
where
    T: Clone,
    StreamType: StreamTypeMarker,
    B: TeeBranch<T>,
{
    fn branch1_active(&self) -> bool {
        !self.branch1_canceled.load(Ordering::Acquire)
    }

    fn branch2_active(&self) -> bool {
        !self.branch2_canceled.load(Ordering::Acquire)
    }

    fn both_branches_dead(&self) -> bool {
        !self.branch1_active() && !self.branch2_active()
    }

    /// Whether to read another chunk, given the two branches' real `desiredSize`. Because
    /// the branch queue is the only buffer, `desiredSize` is exact — the tee pulls no more
    /// than the branches can hold. `unwrap_or(0)`: an errored branch (None) has no demand.
    fn should_pull(&self) -> bool {
        let b1_active = self.branch1_active();
        let b2_active = self.branch2_active();
        if !b1_active && !b2_active {
            return false;
        }

        let ds1 = self.branch1.desired_size().unwrap_or(0);
        let ds2 = self.branch2.desired_size().unwrap_or(0);

        match self.backpressure_mode {
            BackpressureMode::Unbounded => b1_active || b2_active,
            BackpressureMode::SpecCompliant => (b1_active && ds1 > 0) || (b2_active && ds2 > 0),
            BackpressureMode::SlowestConsumer => (!b1_active || ds1 > 0) && (!b2_active || ds2 > 0),
            BackpressureMode::Aggregate => {
                let mut total = 0isize;
                if b1_active {
                    total += ds1;
                }
                if b2_active {
                    total += ds2;
                }
                total > 0
            }
        }
    }

    fn distribute_chunk(&self, chunk: T) {
        // Enqueue fails only if a branch is already closed/errored, by a cancel or by dropping its
        // stream. Its TeeSource reports which of the two it was, so nothing is recorded here.
        if self.branch1_active() {
            let _ = self.branch1.enqueue(chunk.clone());
        }
        if self.branch2_active() {
            let _ = self.branch2.enqueue(chunk);
        }
    }

    fn close_branches(&self) {
        let _ = self.branch1.close();
        let _ = self.branch2.close();
    }

    fn error_branches(&self, err: StreamError) {
        let _ = self.branch1.error(err.clone());
        let _ = self.branch2.error(err);
    }

    async fn finish_both_canceled(&self) {
        // Dropping is not cancelling: if that is all that happened, the source is dropped with
        // the reader.
        if !self.any_cancel.load(Ordering::Acquire) {
            return;
        }
        // Both branches are gone: cancel the source and broadcast its result to any
        // branch cancel() still waiting.
        let result = self
            .reader
            .cancel(Some("Both tee branches terminated".to_string()))
            .await;
        self.cancel_result.complete(result);
    }

    async fn run(self) {
        self.run_inner().await;
        // Complete cancel_result so a branch cancel() waiting on it never hangs when the
        // coordinator exited via EOF/error rather than a both-canceled finish. Idempotent
        // — a real cancel result set by finish_both_canceled() wins.
        self.cancel_result.complete(Ok(()));
    }

    async fn run_inner(&self) {
        loop {
            if self.both_branches_dead() {
                self.finish_both_canceled().await;
                return;
            }

            // Wait for a branch to ask for data (its pull() signals). Reading only after a
            // fresh signal — never looping straight back into another read — is what keeps
            // the pull count exact: a branch just handed a chunk, its queue now full, sends
            // no new signal, so the coordinator parks here instead of over-pulling.
            self.pull_signal.wait().await;

            // A cancel (which also signals) may have woken us.
            if self.both_branches_dead() {
                self.finish_both_canceled().await;
                return;
            }

            // A branch asked, but the backpressure mode may still say "not yet" (e.g.
            // SlowestConsumer with the other branch full). Wait for the next signal.
            if !self.should_pull() {
                continue;
            }

            match self.reader.read().await {
                Ok(Some(chunk)) => self.distribute_chunk(chunk),
                Ok(None) => {
                    self.close_branches();
                    return;
                }
                Err(err) => {
                    self.error_branches(err);
                    return;
                }
            }
        }
    }
}

/// The shared state wiring a tee pair together, built once and split between the two
/// branch sources and the coordinator. Bundled so the default and byte tee builders
/// don't each duplicate the (identical) wiring.
struct TeeSetup {
    branch1_canceled: SharedPtr<AtomicBool>,
    branch2_canceled: SharedPtr<AtomicBool>,
    pull_signal: AsyncSignal,
    first_cancel_done: SharedPtr<AtomicBool>,
    cancel_result: SharedPtr<TeeCancelResult>,
}

impl TeeSetup {
    fn new() -> Self {
        Self {
            branch1_canceled: SharedPtr::new(AtomicBool::new(false)),
            branch2_canceled: SharedPtr::new(AtomicBool::new(false)),
            pull_signal: AsyncSignal::new(),
            first_cancel_done: SharedPtr::new(AtomicBool::new(false)),
            cancel_result: SharedPtr::new(TeeCancelResult::new()),
        }
    }

    fn sources<T: MaybeSend + 'static>(&self) -> (TeeSource<T>, TeeSource<T>) {
        let source1 = TeeSource {
            branch_canceled: self.branch1_canceled.clone(),
            pull_signal: self.pull_signal.clone(),
            first_cancel_done: self.first_cancel_done.clone(),
            cancel_result: self.cancel_result.clone(),
            _phantom: PhantomData,
        };
        let source2 = TeeSource {
            branch_canceled: self.branch2_canceled.clone(),
            pull_signal: self.pull_signal.clone(),
            first_cancel_done: self.first_cancel_done.clone(),
            cancel_result: self.cancel_result.clone(),
            _phantom: PhantomData,
        };
        (source1, source2)
    }

    fn coordinator<T, Source, StreamType, LockState, B>(
        self,
        reader: ReadableStreamDefaultReader<T, Source, StreamType, LockState>,
        branch1: B,
        branch2: B,
        mode: BackpressureMode,
    ) -> TeeCoordinator<T, Source, StreamType, LockState, B>
    where
        T: MaybeSend + Clone + 'static,
        StreamType: StreamTypeMarker,
        B: TeeBranch<T>,
    {
        TeeCoordinator {
            reader,
            branch1,
            branch2,
            branch1_canceled: self.branch1_canceled,
            branch2_canceled: self.branch2_canceled,
            any_cancel: self.first_cancel_done,
            cancel_result: self.cancel_result,
            backpressure_mode: mode,
            pull_signal: self.pull_signal,
        }
    }
}

pub struct TeeBuilder<T, Source, S>
where
    T: MaybeSend + Clone + 'static,
    Source: MaybeSend + 'static,
    S: StreamTypeMarker,
{
    mode: BackpressureMode,
    stream: ReadableStream<T, Source, S, Unlocked>,
    branch1_strategy: crate::platform::BoxedStrategyStatic<T>,
    branch2_strategy: crate::platform::BoxedStrategyStatic<T>,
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
            branch1_strategy: Box::new(CountQueuingStrategy::new(1)),
            branch2_strategy: Box::new(CountQueuingStrategy::new(1)),
        }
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
        self.branch1_strategy = Box::new(strategy);
        self
    }

    /// Set queuing strategy for the second branch
    pub fn branch2_strategy<Strategy: QueuingStrategy<T> + MaybeSend + 'static>(
        mut self,
        strategy: Strategy,
    ) -> Self {
        self.branch2_strategy = Box::new(strategy);
        self
    }

    /// Set the same queuing strategy for both branches
    pub fn strategy<Strategy: QueuingStrategy<T> + MaybeSend + 'static + Clone>(
        mut self,
        strategy: Strategy,
    ) -> Self {
        self.branch1_strategy = Box::new(strategy.clone());
        self.branch2_strategy = Box::new(strategy);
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
        self.stream
            .tee_inner(self.mode, self.branch1_strategy, self.branch2_strategy)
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
        self.stream
            .tee_inner_bytes(self.mode, self.branch1_strategy, self.branch2_strategy)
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

        let setup = TeeSetup::new();
        let (source1, source2) = setup.sources();

        // Build the branch streams first, then clone their controllers for the
        // coordinator to enqueue into.
        let (stream1, rfut1) = ReadableStream::new_inner(source1, branch1_strategy);
        let (stream2, rfut2) = ReadableStream::new_inner(source2, branch2_strategy);

        let coordinator = setup.coordinator(
            reader,
            (*stream1.controller).clone(),
            (*stream2.controller).clone(),
            mode,
        );

        let coordinator_fut = coordinator.run();

        Ok((stream1, stream2, coordinator_fut, rfut1, rfut2))
    }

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

        let setup = TeeSetup::new();
        let (source1, source2) = setup.sources::<Bytes>();

        let (stream1, rfut1) = ReadableStream::new_bytes_inner(source1, branch1_strategy);
        let (stream2, rfut2) = ReadableStream::new_bytes_inner(source2, branch2_strategy);

        let coordinator = setup.coordinator(
            reader,
            (*stream1.controller).clone(),
            (*stream2.controller).clone(),
            mode,
        );

        let coordinator_fut = coordinator.run();

        Ok((stream1, stream2, coordinator_fut, rfut1, rfut2))
    }
}
