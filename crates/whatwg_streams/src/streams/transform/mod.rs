use super::platform::{BoxedStrategy, MaybeSend, MaybeSync, PlatformFuture, SharedPtr};
use super::{
    error::StreamError,
    readable::{ReadableSource, ReadableStream, ReadableStreamDefaultController},
    writable::{WritableSink, WritableStream, WritableStreamDefaultController},
};
use crate::common::{CountQueuingStrategy, QueuingStrategy};
use futures::{
    FutureExt,
    channel::{
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
        oneshot,
    },
    future::{self, Future, poll_fn},
    stream::StreamExt,
};
use std::marker::PhantomData;
use std::mem;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::task::{Context, Poll};

use super::shared::{StreamResult, debug_by_name, remaining_capacity};

/// Commands sent from the writable side to the transform task
#[derive(Debug)]
enum TransformCommand<I> {
    Write {
        chunk: I,
        /// The readable side had asked for a chunk when the write started. Such a write goes to the
        /// transformer even if the stream fails before the transform task takes it up.
        requested: bool,
        completion: oneshot::Sender<StreamResult<()>>,
    },
    Close {
        completion: oneshot::Sender<StreamResult<()>>,
    },
    Abort {
        reason: Option<StreamError>,
        completion: oneshot::Sender<StreamResult<()>>,
    },
}

/// TransformStream connecting readable and writable sides
///
/// # Dropping one side
///
/// This describes a stream that a [`Transformer`] drives. For one made with
/// [`from_parts`](Self::from_parts), see there.
///
/// A side is dropped along with whatever holds it: its stream, its reader or writer, or a pipe.
///
/// Dropping the writable side without closing it is not a clean end. The
/// transformer still gets the chunks already accepted, but neither
/// [`flush`](Transformer::flush) nor [`cancel`](Transformer::cancel) runs. Reads return what is
/// left on the readable side and then [`StreamError::WritableDropped`]. This is also how a
/// `pipe_through` with `prevent_close` ends, because the pipe owns the writable side.
///
/// Where panics unwind, a writable strategy whose `size()` panics ends the reads too, with that
/// error in place of `WritableDropped`, even while the writer is held. Chunks that the transformer
/// has not begun are then lost.
///
/// Dropping the readable side errors the writable side with
/// [`StreamError::Canceled`]. A write that is waiting for room fails with it too, and
/// [`cancel`](Transformer::cancel) does not run, unless an `abort()` of the writable side had been
/// requested before. A call to the transformer that is in progress continues for as long as the
/// writable side is there. An `abort()` requested during that time waits for the call too, but
/// does not reach the transformer.
///
/// Dropping both sides also drops a [`start`](Transformer::start) or
/// [`transform`](Transformer::transform) in progress, and then the transformer. A
/// [`flush`](Transformer::flush) or [`cancel`](Transformer::cancel) in progress runs to its end
/// first, and so does the `cancel` of an `abort()` requested before the readable side was dropped.
///
/// A `pipe_through` lets go of the writable side once it has no more use for it. Dropping its output
/// is therefore enough to end it, even if the transformer never finishes a chunk. A `pipe_to` into the
/// writable side has only borrowed it, and has to be dropped along with it.
pub struct TransformStream<I: MaybeSend + 'static, O: MaybeSend + 'static> {
    readable: ReadableStream<O>,
    writable: WritableStream<I>,
}

debug_by_name!([I: MaybeSend + 'static, O: MaybeSend + 'static] TransformStream<I, O>);

impl<I: MaybeSend + 'static, O: MaybeSend + 'static> TransformStream<I, O> {
    /// Internal builder that wires everything up but does not spawn anything.
    fn new_inner<T>(
        transformer: T,
        writable_strategy: BoxedStrategy<I>,
        readable_strategy: BoxedStrategy<O>,
    ) -> (
        Self,
        impl Future<Output = ()>, // readable task
        impl Future<Output = ()>, // writable task
        impl Future<Output = ()>, // transform task
    )
    where
        T: Transformer<I, O> + 'static,
    {
        let (transform_tx, transform_rx) = unbounded::<TransformCommand<I>>();
        let (started_tx, started_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx): (CancelTx, CancelRx) = unbounded();
        let high_water_mark = readable_strategy.high_water_mark();

        // Writable is created first so its controller can be handed to the readable
        // source — the readable source's cancel() needs it to error the writable side
        // per spec §6.3.4 (cancelling the readable errors the writable).
        let shared_with_sink = SharedPtr::new(OnceLock::new());
        let writable_sink =
            TransformWritableSink::new(transform_tx, started_rx, shared_with_sink.clone());
        let (writable, writable_fut) = WritableStream::new_inner(writable_sink, writable_strategy);

        let shared = SharedPtr::new(Shared {
            backpressure: Backpressure::new(high_water_mark),
            writable_controller: writable.controller().clone(),
            writable_error: std::sync::Mutex::new(None),
            finished: std::sync::Mutex::new(None),
            writable_task_ended: AtomicBool::new(false),
            enqueue_refused: AtomicBool::new(false),
            writable_gone_waker: futures::task::AtomicWaker::new(),
        });
        let _ = shared_with_sink.set(shared.clone());
        let writable_end = WritableTaskEnd(shared.clone());
        let writable_fut = async move {
            let _end = writable_end;
            writable_fut.await
        };

        let own_controller = SharedPtr::new(OnceLock::new());
        let readable_source =
            TransformReadableSource::new(cancel_tx, shared.clone(), own_controller.clone());
        let (readable, readable_fut) =
            ReadableStream::new_inner(readable_source, readable_strategy);
        let _ = own_controller.set(readable.controller().clone());

        let controller =
            TransformStreamDefaultController::new(readable.controller().clone(), shared);

        let end = TaskEnd(controller.clone());
        let transform_fut = transform_task(
            transformer,
            transform_rx,
            cancel_rx,
            controller,
            started_tx,
            end,
        );

        (
            TransformStream { readable, writable },
            readable_fut,
            writable_fut,
            transform_fut,
        )
    }

    /// Makes a transform stream of two sides. [`split`](Self::split) gives them back.
    ///
    /// Several transforms connected to each other become one, which `pipe_through` takes:
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// use whatwg_streams::TransformStream;
    ///
    /// # #[cfg(feature = "send")]
    /// fn chain(
    ///     first: TransformStream<String, u32>,
    ///     second: TransformStream<u32, f64>,
    /// ) -> TransformStream<String, f64> {
    ///     let (between, writable) = first.split();
    ///     let readable = between.pipe_through(second, None).spawn(tokio::spawn);
    ///     TransformStream::from_parts(readable, writable)
    /// }
    /// ```
    ///
    /// The sides affect each other only through what connects them. An error, a cancel or a dropped side
    /// goes from part to part through the pipes, which pass it on unless their
    /// [options](super::readable::StreamPipeOptions) prevent it, and the parts can still be working when
    /// both sides are gone. Between two sides that nothing connects,
    /// [dropping one](Self#dropping-one-side) leaves the other as it is.
    pub fn from_parts(readable: ReadableStream<O>, writable: WritableStream<I>) -> Self {
        Self { readable, writable }
    }

    /// Splits into both sides. Keep both, because [dropping one](Self#dropping-one-side) ends the other
    /// with an error.
    pub fn split(self) -> (ReadableStream<O>, WritableStream<I>) {
        (self.readable, self.writable)
    }
}

/// How a [`Transformer`] puts chunks into the readable side, and ends or errors both sides.
///
/// A clone can be kept outside the transformer.
pub struct TransformStreamDefaultController<O: MaybeSend + 'static> {
    readable_controller: SharedPtr<ReadableStreamDefaultController<O>>,
    shared: SharedPtr<Shared>,
    // The first error passed to `error()`, captured synchronously for `outcome()`. The
    // readable/writable stored errors are set through async channel messages, so their values are
    // not readable synchronously.
    errored_with: SharedPtr<std::sync::Mutex<Option<StreamError>>>,
}

debug_by_name!([O: MaybeSend + 'static] TransformStreamDefaultController<O>);

// Hand-written rather than derived so it does not require `O: Clone` — every field is a
// `SharedPtr`, so cloning shares the same controllers. A transformer can capture a clone in
// `start()` and reach it from `cancel()`/`flush()`, which receive no controller.
impl<O: MaybeSend + 'static> Clone for TransformStreamDefaultController<O> {
    fn clone(&self) -> Self {
        Self {
            readable_controller: self.readable_controller.clone(),
            shared: self.shared.clone(),
            errored_with: self.errored_with.clone(),
        }
    }
}

/// A readable `size()` that panics has failed the readable side. This fails the writable one with
/// the same error, as the spec does when `size()` throws.
struct FailBothOnUnwind<'a, O: MaybeSend + 'static>(&'a TransformStreamDefaultController<O>);

impl<O: MaybeSend + 'static> Drop for FailBothOnUnwind<'_, O> {
    fn drop(&mut self) {
        if let Some(error) = self.0.readable_controller.failure() {
            self.0.error(error);
        }
    }
}

impl<O: MaybeSend + 'static> TransformStreamDefaultController<O> {
    fn new(
        readable_controller: SharedPtr<ReadableStreamDefaultController<O>>,
        shared: SharedPtr<Shared>,
    ) -> Self {
        Self {
            readable_controller,
            shared,
            errored_with: SharedPtr::new(std::sync::Mutex::new(None)),
        }
    }

    /// Enqueue to readable side
    pub fn enqueue(&self, chunk: O) -> StreamResult<()> {
        let round = self.shared.backpressure.round();
        let guard = FailBothOnUnwind(self);
        let enqueued = self.readable_controller.enqueue(chunk);
        mem::forget(guard);
        if let Err(error) = enqueued {
            if self.readable_controller.is_cancel_requested() {
                self.shared.enqueue_refused.store(true, Ordering::Release);
            }
            return Err(error);
        }
        if self.desired_size().is_none_or(|size| size <= 0) {
            self.shared.backpressure.apply(round);
        }
        Ok(())
    }

    /// Errors both the readable and writable side of the transform stream.
    ///
    /// Does nothing once [`terminate`](Self::terminate) has closed the readable side, which takes
    /// effect when the chunks queued before it have been read.
    pub fn error(&self, error: StreamError) {
        self.errored_with
            .lock()
            .unwrap()
            .get_or_insert_with(|| error.clone());
        self.readable_controller.error(error.clone());
        self.error_writable(error);
    }

    /// How a `flush()` or `cancel()` that returned `result` ended. The spec looks at the stream's
    /// stored error once either fulfils, so calling `error()` fails it as returning `Err` does.
    async fn outcome(&self, result: StreamResult<()>) -> StreamResult<()> {
        result?;
        let error = self.errored_with.lock().unwrap().clone();
        let Some(error) = error else {
            return Ok(());
        };
        // After terminate() has closed the readable side, error() does nothing. A cancel leaves it
        // closed too, but there the error is the outcome.
        if self.readable_controller.ended_closed().await {
            Ok(())
        } else {
            Err(error)
        }
    }

    /// Error only the writable side (spec `TransformStreamErrorWritableAndUnblockWrite`), leaving
    /// the readable to be closed by its own cancel path.
    fn error_writable(&self, error: StreamError) {
        self.shared.error_writable(error);
    }

    /// Ends the readable side for a writable side that went away without closing, after what it has
    /// queued. A `size()` that panicked takes the writable side away like that, and is the error
    /// then. The standard leaves such a readable side open.
    fn writable_dropped(&self) {
        let size_panic = self.shared.writable_controller.size_panic();
        self.readable_controller
            .error_once_drained(size_panic.unwrap_or(StreamError::WritableDropped));
    }

    /// Closes the readable side, and errors the writable side with [`StreamError::Terminated`].
    ///
    /// Chunks already enqueued can still be read. A side that is already closing, closed or errored
    /// stays as it is, so calling this again does nothing.
    pub fn terminate(&self) {
        // Fails only for a side that has ended or is about to, which the spec passes over.
        let _ = self.readable_controller.close();
        self.error_writable(StreamError::Terminated);
    }

    /// How much more the readable side can take before it reaches its high-water mark, by the
    /// readable strategy's sizes. Negative when it is over, `Some(0)` once closed, and `None`
    /// once errored.
    ///
    /// Only queued chunks count, and one that goes to a `read()` that is already waiting is not
    /// queued.
    pub fn desired_size(&self) -> Option<isize> {
        self.readable_controller.desired_size()
    }

    /// Whether the readable side is closing, closed or errored, so that [`enqueue`](Self::enqueue)
    /// fails.
    ///
    /// This includes a readable side that has been cancelled. One that is dropped, or whose reader is, closes
    /// when its task next runs.
    pub fn is_closed_or_errored(&self) -> bool {
        self.readable_controller.is_closed_or_errored()
    }

    /// Waits until the transformer may be given a chunk, and fails with the writable side's error
    /// once it never will be. A chunk that was `requested` when its write started does not wait, and
    /// a failure since then does not stop it. A readable side that is being cancelled does neither:
    /// the transform task hears of that through its cancel channel.
    async fn wait_for_readable_space(&self, requested: bool) -> StreamResult<()> {
        // A chunk enqueued since the request can have filled the queue of an open readable side.
        let has_room = || {
            let readable = &self.readable_controller;
            readable.is_closed_or_errored()
                || self.shared.backpressure.has_room(readable.desired_size())
        };
        if requested && has_room() {
            return Ok(());
        }
        futures::select! {
            _ = poll_fn(|cx| self.shared.poll_released(cx, &self.readable_controller)).fuse() => {}
            _ = self.shared.writable_controller.signal().aborted_future().fuse() => {}
        }
        self.shared.writable_error().map_or(Ok(()), Err)
    }
}

/// What a [`TransformStream`] does with each chunk.
///
/// Each method can be written as an `async fn`. The `MaybeSend` in the signatures means `Send` for the
/// streams at the root of the crate, whose futures must not hold an `Rc` across an `.await`. It asks for
/// nothing under `local`.
///
/// # Interrupted calls
///
/// Cancelling the readable side does not wait for a [`start`](Self::start) or
/// [`transform`](Self::transform) in progress. The call's future is dropped at the `.await` it has
/// reached, and [`cancel`](Self::cancel) runs next. The write in progress then fails with the cancel
/// reason. The same calls are dropped, without a call to `cancel`, once both sides
/// [are gone](TransformStream#dropping-one-side). State that has to stay consistent across an
/// `.await` belongs in `self`, where `cancel` and [`Drop`] can deal with it.
///
/// A call can fail after the `cancel()` and before it is dropped. A [`cancel`](Self::cancel) that
/// finishes on its first poll still has its own outcome. One that takes longer fails with the error of
/// the call, which fails the stream, or with the error that the writable side had failed with already.
/// If the cancel has refused an [`enqueue`](TransformStreamDefaultController::enqueue), through this
/// controller or a clone of it, the failure does not count, whatever error the call returns.
///
/// [`flush`](Self::flush) and [`cancel`](Self::cancel) are not interrupted, and an `abort()` of the
/// writable side waits for the call in progress.
pub trait Transformer<I: MaybeSend + 'static, O: MaybeSend + 'static>: MaybeSend + 'static {
    /// Called once when the transform stream is created
    fn start(
        &mut self,
        #[allow(unused)] controller: &mut TransformStreamDefaultController<O>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        future::ready(Ok(()))
    }

    /// Called for each chunk written to the writable side
    fn transform(
        &mut self,
        chunk: I,
        controller: &mut TransformStreamDefaultController<O>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend;

    /// Called when the writable side is closed (before the readable is closed).
    ///
    /// Returning `Err`, or calling
    /// [`error`](TransformStreamDefaultController::error) on the controller, rejects the
    /// `close()` and errors both sides. A `cancel()` of the readable side that arrives during this
    /// call returns the same error, and [`cancel`](Self::cancel) does not run for it.
    fn flush(
        &mut self,
        #[allow(unused)] controller: &mut TransformStreamDefaultController<O>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        future::ready(Ok(()))
    }

    /// Called when the readable side is cancelled **or** the writable side is aborted.
    ///
    /// This mirrors the spec's `[[cancelAlgorithm]]` (§6.3.2), which is invoked for
    /// both `readable.cancel(reason)` and `writable.abort(reason)`. Use it to release
    /// any resources the transformer holds (upstream handles, file descriptors, etc.).
    ///
    /// The other side then fails with `reason`. Without one, it fails with
    /// [`StreamError::Aborted`] after an abort and [`StreamError::Canceled`] after a cancel. A pipe
    /// that broke passes on the error that broke it, which [`StreamError::downcast_ref`] returns with
    /// its own type.
    ///
    /// It runs even if [`start`](Self::start) fails, when the `cancel()` or `abort()` came first,
    /// and after a `start` or [`transform`](Self::transform) that a `cancel()`
    /// [interrupted](Self#interrupted-calls).
    ///
    /// If this method returns `Err`, or errors a controller cloned in `start`, the `cancel()`
    /// or `abort()` call returns that error. A
    /// [`terminate`](TransformStreamDefaultController::terminate) on that controller fails a
    /// `cancel()` too, because it errors the writable side.
    ///
    /// While this runs for a `cancel()` of the readable side, with no `close()` or `abort()` of the
    /// writable side in progress, erroring the controller fails a write and the writer's `closed()`
    /// without waiting for this method to return.
    ///
    /// A `close()` of the writable side that arrives during a `cancel()` ends as that call does, and
    /// [`flush`](Self::flush) does not run for it.
    fn cancel(
        &mut self,
        #[allow(unused)] reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        future::ready(Ok(()))
    }
}

// Type-erased channel for routing readable.cancel() into the transform task so
// it can invoke Transformer::cancel(reason).  Using a separate channel (rather
// than adding a Cancel variant to TransformCommand<I>) avoids making
// TransformReadableSource generic over I, which would bleed into the public
// ReadableStream type parameter.
type CancelTx = UnboundedSender<CancelRequest>;
type CancelRx = UnboundedReceiver<CancelRequest>;
type CancelRequest = (Option<StreamError>, oneshot::Sender<StreamResult<()>>);

/// What the transform's controllers and the readable side's source both act on.
struct Shared {
    backpressure: Backpressure,
    /// The only pointer to it besides those of the writable side's handles, which hold one each.
    writable_controller: SharedPtr<WritableStreamDefaultController>,
    /// The first error sent to the writable side from here. The writable side stores it only when
    /// its own task runs, and a write waiting in the transform has to fail with it before that.
    writable_error: std::sync::Mutex<Option<StreamError>>,
    /// The spec's `[[finishPromise]]` once a close or an abort has settled it. A `cancel()` that
    /// overlapped with either has the same outcome.
    finished: std::sync::Mutex<Option<StreamResult<()>>>,
    /// The writable side's task lets go of its sink when the stream fails, but runs until the last
    /// handle drops. Its end tells of that drop when there is no sink call left to notice it.
    writable_task_ended: AtomicBool,
    /// An `enqueue()` through the controller or a clone was refused because the readable side had been
    /// cancelled.
    enqueue_refused: AtomicBool,
    /// Where a call to the transformer waits for [`writable_gone`](Self::writable_gone).
    writable_gone_waker: futures::task::AtomicWaker,
}

impl Shared {
    fn error_writable(&self, error: StreamError) {
        self.writable_error
            .lock()
            .unwrap()
            .get_or_insert_with(|| error.clone());
        self.writable_controller.error(error);
        self.backpressure.wake_all();
    }

    /// What the writable side has failed with, or is about to.
    fn failure(&self) -> Option<StreamError> {
        self.writable_controller.failure()
    }

    /// The writable side's error, if it was raised from the transform's side.
    fn raised_error(&self) -> Option<StreamError> {
        self.writable_error.lock().unwrap().clone()
    }

    fn writable_error(&self) -> Option<StreamError> {
        self.raised_error().or_else(|| {
            let signal = self.writable_controller.signal();
            signal
                .aborted()
                .then(|| signal.reason().unwrap_or(StreamError::Aborted))
        })
    }

    fn finish(&self, outcome: &StreamResult<()>) {
        *self.finished.lock().unwrap() = Some(outcome.clone());
    }

    /// The outcome of a `cancel()` that the transformer no longer hears of.
    fn late_cancel(&self) -> StreamResult<()> {
        self.finished.lock().unwrap().clone().unwrap_or(Ok(()))
    }

    /// Whether nobody is left to use the writable side.
    fn writable_gone(&self) -> bool {
        self.writable_task_ended.load(Ordering::Acquire)
            || SharedPtr::strong_count(&self.writable_controller) == 1
    }

    /// Called whenever the writable side's task runs a sink call, and when that task ends. It does
    /// one or the other when the last handle drops.
    fn check_writable_gone(&self) {
        // Waking on every run would make the two tasks wake each other for ever when they are
        // spawned as one.
        if self.writable_gone() {
            self.writable_gone_waker.wake();
        }
    }

    /// Resolves once the `round` that a `pull()` released is over, or no chunk will end it.
    fn poll_applied<O: MaybeSend + 'static>(
        &self,
        cx: &mut Context<'_>,
        round: usize,
        readable: &ReadableStreamDefaultController<O>,
    ) -> Poll<()> {
        poll_registered(&self.backpressure.pull_waker, cx, || {
            self.backpressure.round() != round || readable.is_closed_or_errored()
        })
    }

    /// Resolves once the transformer may be given a chunk, or the writable side has an error.
    fn poll_released<O: MaybeSend + 'static>(
        &self,
        cx: &mut Context<'_>,
        readable: &ReadableStreamDefaultController<O>,
    ) -> Poll<()> {
        let backpressure = &self.backpressure;
        poll_registered(&backpressure.task_waker, cx, || {
            if self.writable_error().is_some() {
                return true;
            }
            let round = backpressure.round();
            if readable.is_closed_or_errored() || !Backpressure::is_released(round) {
                return false;
            }
            // A chunk enqueued while a `pull()` was releasing can have filled the queue since.
            let has_room = backpressure.has_room(readable.desired_size());
            if !has_room {
                backpressure.apply(round);
            }
            has_room
        })
    }
}

/// The spec's `[[backpressure]]` flag and `[[backpressureChangePromise]]`.
///
/// It starts applied. The readable side's `pull()` releases it and stays pending until a chunk
/// applies it again, so one release is one `pull()`. Rounds are numbered because the transform
/// and the readable side can run on different threads: an `enqueue()` that measured the queue
/// before the latest `pull()` must not undo that `pull()`, or nobody would release it again.
struct Backpressure {
    /// Odd while released.
    round: AtomicUsize,
    high_water_mark: isize,
    /// The transform task and a `pull()` wait for opposite changes, and an `AtomicWaker` holds
    /// one waker.
    task_waker: futures::task::AtomicWaker,
    pull_waker: futures::task::AtomicWaker,
}

impl Backpressure {
    fn new(high_water_mark: usize) -> Self {
        Self {
            round: AtomicUsize::new(0),
            // What `desired_size()` reports for an empty queue.
            high_water_mark: remaining_capacity(high_water_mark, 0),
            task_waker: futures::task::AtomicWaker::new(),
            pull_waker: futures::task::AtomicWaker::new(),
        }
    }

    fn round(&self) -> usize {
        self.round.load(Ordering::Acquire)
    }

    fn is_released(round: usize) -> bool {
        round % 2 == 1
    }

    /// Applies backpressure, unless `round` is over or was not a released one.
    fn apply(&self, round: usize) {
        if Self::is_released(round) && self.advance(round) {
            self.pull_waker.wake();
        }
    }

    fn advance(&self, round: usize) -> bool {
        self.round
            .compare_exchange(
                round,
                round.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Whether a queue this far from its mark can take a chunk, given that the readable side
    /// asked for one. An empty queue can even at a mark of 0, where only a waiting read asks.
    fn has_room(&self, desired_size: Option<isize>) -> bool {
        desired_size.is_some_and(|size| size > 0 || size == self.high_water_mark)
    }

    /// Releases backpressure for a `pull()`. Returns `None` if a chunk that fills the queue is
    /// already on its way there. Its arrival makes the readable side pull again.
    fn release(&self, desired_size: Option<isize>) -> Option<usize> {
        if !self.has_room(desired_size) {
            return None;
        }
        let round = self.round();
        if !Self::is_released(round) {
            self.advance(round);
        }
        self.task_waker.wake();
        Some(round | 1)
    }

    /// Makes both waiters look again at how the stream stands.
    fn wake_all(&self) {
        self.task_waker.wake();
        self.pull_waker.wake();
    }
}

/// Checks again after registering, because the change may come between the first check and the
/// registration.
fn poll_registered(
    waker: &futures::task::AtomicWaker,
    cx: &mut Context<'_>,
    check: impl Fn() -> bool,
) -> Poll<()> {
    if check() {
        return Poll::Ready(());
    }
    waker.register(cx.waker());
    if check() {
        Poll::Ready(())
    } else {
        Poll::Pending
    }
}

/// Readable source for the transform stream.
///
/// Holds the cancel channel and the state it shares with the transform's controllers so that:
/// - `pull()` releases backpressure (readable has room → transform can proceed)
/// - `cancel()` invokes `Transformer::cancel()` via the cancel channel, after which the
///   transform task errors the writable side
struct TransformReadableSource<O: MaybeSend + 'static> {
    cancel_tx: CancelTx,
    shared: SharedPtr<Shared>,
    cancelled: bool,
    /// The controller of the stream this is the source of. It exists only after the source, and
    /// `start()` cannot supply it because the task can end before it calls that.
    own_controller: OwnController<O>,
}

type OwnController<O> = SharedPtr<OnceLock<SharedPtr<ReadableStreamDefaultController<O>>>>;

impl<O: MaybeSend + 'static> TransformReadableSource<O> {
    fn new(
        cancel_tx: CancelTx,
        shared: SharedPtr<Shared>,
        own_controller: OwnController<O>,
    ) -> Self {
        Self {
            cancel_tx,
            shared,
            cancelled: false,
            own_controller,
        }
    }
}

impl<O: MaybeSend + 'static> Drop for TransformReadableSource<O> {
    fn drop(&mut self) {
        // cancel() leaves the writable's error to the transform task, which knows the reason.
        if !self.cancelled {
            // The task drops this when nobody is left to read, or when the task dies. It has
            // recorded which by now.
            let failure = self.own_controller.get().and_then(|own| own.failure());
            self.shared
                .error_writable(failure.unwrap_or(StreamError::Canceled));
        }
    }
}

impl<O: MaybeSend + 'static> ReadableSource<O> for TransformReadableSource<O> {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<O>,
    ) -> StreamResult<()> {
        if let Some(round) = self.shared.backpressure.release(controller.desired_size()) {
            // The readable side pulls again as soon as this returns and there is room, so
            // returning before a chunk came would spin while the upstream is still working.
            poll_fn(|cx| self.shared.poll_applied(cx, round, controller)).await;
        }
        Ok(())
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.cancelled = true;
        // The writable is errored by the task *after* Transformer::cancel() runs, not
        // pre-emptively: the spec errors it with the cancel reason only when the algorithm
        // fulfils without erroring the readable — a cancel() that errors the controller must leave
        // its error as the writable's stored error. Route the reason into the transform task; if
        // the task is already gone, error the writable with the reason directly.
        let (result_tx, result_rx) = oneshot::channel();
        match self.cancel_tx.unbounded_send((reason.clone(), result_tx)) {
            Ok(()) => result_rx.await.unwrap_or(Err(StreamError::TaskDropped)),
            Err(_) => {
                self.shared
                    .error_writable(reason.unwrap_or(StreamError::Canceled));
                self.shared.late_cancel()
            }
        }
    }
}

/// Writable sink
struct TransformWritableSink<I: MaybeSend + 'static> {
    transform_tx: UnboundedSender<TransformCommand<I>>,
    /// Closes once the transformer's `start()` is over, however it ended.
    started: oneshot::Receiver<()>,
    /// Set right after the writable side is created, which takes the sink.
    shared: SharedPtr<OnceLock<SharedPtr<Shared>>>,
}

impl<I: MaybeSend + 'static> TransformWritableSink<I> {
    fn new(
        transform_tx: UnboundedSender<TransformCommand<I>>,
        started: oneshot::Receiver<()>,
        shared: SharedPtr<OnceLock<SharedPtr<Shared>>>,
    ) -> Self {
        Self {
            transform_tx,
            started,
            shared,
        }
    }

    fn check_writable_gone(&self) {
        if let Some(shared) = self.shared.get() {
            shared.check_writable_gone();
        }
    }

    /// Hands a command to the transform task and waits for its answer. If that task has died, `died`
    /// gives the error that had failed the stream.
    async fn request(
        &self,
        died: impl Fn(&Shared) -> Option<StreamError>,
        command: impl FnOnce(oneshot::Sender<StreamResult<()>>) -> TransformCommand<I>,
    ) -> StreamResult<()> {
        let no_answer = || {
            let error = self.shared.get().and_then(|shared| died(shared));
            error.unwrap_or(StreamError::TaskDropped)
        };
        let (completion, mut answer) = oneshot::channel();
        self.transform_tx
            .unbounded_send(command(completion))
            .map_err(|_| no_answer())?;
        poll_fn(|cx| {
            self.check_writable_gone();
            answer.poll_unpin(cx)
        })
        .await
        .unwrap_or_else(|_| Err(no_answer()))
    }
}

/// Records the end of the writable side's task, also if it panics or its runtime drops it.
struct WritableTaskEnd(SharedPtr<Shared>);

impl Drop for WritableTaskEnd {
    fn drop(&mut self) {
        self.0.writable_task_ended.store(true, Ordering::Release);
        self.0.check_writable_gone();
    }
}

impl<I: MaybeSend + 'static> WritableSink<I> for TransformWritableSink<I> {
    /// The writable side starts with the transformer, as in the spec. Until then a `close()` stays
    /// queued, where a later `abort()` still beats it.
    async fn start(
        &mut self,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        // A start() that failed has errored the writable side by itself.
        poll_fn(|cx| {
            self.check_writable_gone();
            self.started.poll_unpin(cx).map(|_| Ok(()))
        })
        .await
    }

    async fn write(
        &mut self,
        chunk: I,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        let shared = self.shared.get();
        let requested =
            shared.is_some_and(|shared| Backpressure::is_released(shared.backpressure.round()));
        self.request(Shared::failure, |completion| TransformCommand::Write {
            chunk,
            requested,
            completion,
        })
        .await
    }

    async fn close(self) -> StreamResult<()> {
        self.request(Shared::failure, |completion| TransformCommand::Close {
            completion,
        })
        .await
    }

    async fn abort(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.request(
            |_| None,
            |completion| TransformCommand::Abort { reason, completion },
        )
        .await
    }
}

/// Errors both sides if the transform task ends with the stream still open.
///
/// It runs on every way out of the task: its normal end, a panic in the transformer, and a
/// runtime that drops the task, even one that never polled it.
struct TaskEnd<O: MaybeSend + 'static>(TransformStreamDefaultController<O>);

impl<O: MaybeSend + 'static> Drop for TaskEnd<O> {
    fn drop(&mut self) {
        let TransformStreamDefaultController {
            readable_controller,
            shared,
            ..
        } = &self.0;
        // An error would discard what a readable side that is about to end still has queued.
        if !readable_controller.is_closed_or_errored() {
            readable_controller.error(StreamError::TaskDropped);
        }
        shared.error_writable(StreamError::TaskDropped);
    }
}

/// Transform task: drives the transformer, then answers what is still asked of it until the
/// writable side lets go of its sink.
async fn transform_task<I: MaybeSend + 'static, O: MaybeSend + 'static, T>(
    mut transformer: T,
    mut transform_rx: UnboundedReceiver<TransformCommand<I>>,
    mut cancel_rx: CancelRx,
    mut controller: TransformStreamDefaultController<O>,
    started: oneshot::Sender<()>,
    // Declared last, so it drops first and waiting calls hear of the task's end before the
    // transformer's own `Drop` runs.
    _end: TaskEnd<O>,
) where
    T: Transformer<I, O>,
{
    let mut start_failed = false;
    let mut started = Some(started);
    let shared = controller.shared.clone();
    let start = transformer.start(&mut controller);
    let mut finished = match unless_interrupted(start, &mut cancel_rx, &shared).await {
        Err(Interrupt::Cancelled(request)) => {
            let release = || drop(started.take());
            cancel(
                &mut transformer,
                &controller,
                &mut transform_rx,
                request,
                None,
                release,
            )
            .await
        }
        Err(Interrupt::Abandoned) => {
            start_failed = true;
            Err(StreamError::Canceled)
        }
        Ok(Ok(())) => {
            started.take();
            serve(
                &mut transformer,
                &mut transform_rx,
                &mut cancel_rx,
                &mut controller,
            )
            .await
        }
        Ok(Err(error)) => match fail(&controller, &mut cancel_rx, &error).await {
            Some((request, failure)) => {
                cancel(
                    &mut transformer,
                    &controller,
                    &mut transform_rx,
                    request,
                    failure,
                    || drop(started.take()),
                )
                .await
            }
            None => {
                start_failed = true;
                Err(error)
            }
        },
    };
    // Whatever ended start() has errored the writable side by now, so nothing queued there begins.
    drop(started);
    // A cancel() left without an answer takes it that this task has died.
    cancel_rx.close();
    while let Some((_, completion)) = cancel_rx.next().await {
        let _ = completion.send(controller.shared.late_cancel());
    }

    // The writable side can start one more sink call before it takes in how the stream ended.
    while let Some(command) = transform_rx.next().await {
        let (completion, result) = match command {
            TransformCommand::Write { completion, .. } => {
                let error = controller.shared.writable_error();
                (completion, Err(error.unwrap_or(StreamError::TaskDropped)))
            }
            // A cancel() was in progress when the sink began to close, and its outcome is the close's.
            TransformCommand::Close { completion } => (completion, finished.clone()),
            TransformCommand::Abort { reason, completion } => {
                // A start() that failed or was abandoned ends both sides without a word to the
                // transformer, which still has to release what it holds.
                if std::mem::take(&mut start_failed) {
                    finished = abort(&mut transformer, &controller, reason).await;
                }
                (completion, finished.clone())
            }
        };
        let _ = completion.send(result);
    }
}

/// Handles commands from both sides until the stream ends, and returns how it ended, which is the
/// spec's `[[finishPromise]]`.
async fn serve<I: MaybeSend + 'static, O: MaybeSend + 'static, T>(
    transformer: &mut T,
    transform_rx: &mut UnboundedReceiver<TransformCommand<I>>,
    cancel_rx: &mut CancelRx,
    controller: &mut TransformStreamDefaultController<O>,
) -> StreamResult<()>
where
    T: Transformer<I, O>,
{
    let shared = controller.shared.clone();
    loop {
        // A cancel comes first, because the spec forbids calling flush() while the cancel
        // algorithm is in flight (cancel.any.js test 5).
        //
        // `select_next_some` passes over the end of the channel. That is the readable side being
        // dropped, which errors the writable side by itself. An abort() requested before that may
        // still be on its way.
        let command = futures::select_biased! {
            request = cancel_rx.select_next_some() => {
                return cancel(transformer, controller, transform_rx, request, None, || {}).await;
            }
            command = transform_rx.next() => command,
        };
        match command {
            Some(TransformCommand::Write {
                chunk,
                requested,
                completion,
            }) => {
                let space = futures::select_biased! {
                    request = cancel_rx.select_next_some() => {
                        return cancel_write(transformer, controller, transform_rx, request, completion).await;
                    }
                    space = controller.wait_for_readable_space(requested).fuse() => space,
                };
                if let Err(error) = space {
                    // An abort() that caused this still has to reach the transformer.
                    let _ = completion.send(Err(error));
                    continue;
                }

                let call = transformer.transform(chunk, controller);
                let result = match unless_interrupted(call, cancel_rx, &shared).await {
                    Ok(result) => result,
                    Err(Interrupt::Cancelled(request)) => {
                        return cancel_write(
                            transformer,
                            controller,
                            transform_rx,
                            request,
                            completion,
                        )
                        .await;
                    }
                    Err(Interrupt::Abandoned) => {
                        // An abort() requested before the handles went still has to reach the
                        // transformer.
                        let error = shared.writable_error();
                        let _ = completion.send(Err(error.unwrap_or(StreamError::Canceled)));
                        continue;
                    }
                };
                if let Err(error) = &result {
                    // The call often fails because a cancel closed the readable side under it.
                    // That cancel still runs, as it would have in the spec, during the call.
                    if let Some((request, failure)) = fail(controller, cancel_rx, error).await {
                        let release = || {
                            let _ = completion.send(result);
                        };
                        return cancel(
                            transformer,
                            controller,
                            transform_rx,
                            request,
                            failure,
                            release,
                        )
                        .await;
                    }
                }
                let _ = completion.send(result.clone());
                result?;
            }

            Some(TransformCommand::Close { completion }) => {
                let flushed = transformer.flush(controller).await;
                let outcome = controller.outcome(flushed).await;
                match &outcome {
                    Ok(()) => controller.terminate(),
                    Err(error) => controller.error(error.clone()),
                }
                controller.shared.finish(&outcome);
                let _ = completion.send(outcome.clone());
                return outcome;
            }

            Some(TransformCommand::Abort { reason, completion }) => {
                let outcome = abort(transformer, controller, reason).await;
                controller.shared.finish(&outcome);
                let _ = completion.send(outcome.clone());
                return outcome;
            }

            None => {
                controller.writable_dropped();
                return Ok(());
            }
        }
    }
}

/// Why a call to the transformer was dropped before it returned.
enum Interrupt {
    Cancelled(CancelRequest),
    /// Every handle to both sides is gone.
    Abandoned,
}

/// Drives `start()` or `transform()` until it returns or is interrupted.
///
/// Returning on an interrupt drops the call, which gives up its borrow of the transformer. That is
/// what lets `Transformer::cancel()` run, or the transformer drop, without waiting for a stuck call.
/// Interrupts are checked first, so a call that fails at the same moment cannot win.
async fn unless_interrupted(
    call: impl Future<Output = StreamResult<()>>,
    cancel_rx: &mut CancelRx,
    shared: &Shared,
) -> Result<StreamResult<()>, Interrupt> {
    let mut call = std::pin::pin!(call);
    poll_fn(|cx| {
        match cancel_rx.poll_next_unpin(cx) {
            Poll::Ready(Some(request)) => return Poll::Ready(Err(Interrupt::Cancelled(request))),
            // The readable side has dropped its source.
            Poll::Ready(None) => {
                let gone = || shared.writable_gone();
                if poll_registered(&shared.writable_gone_waker, cx, gone).is_ready() {
                    return Poll::Ready(Err(Interrupt::Abandoned));
                }
            }
            Poll::Pending => {}
        }
        call.as_mut().poll(cx).map(Ok)
    })
    .await
}

/// Errors both sides for a failed call to the transformer, unless a cancel of the readable side came
/// first. Returns that cancel, which still has to run, with the error that it has to hear of.
async fn fail<O: MaybeSend + 'static>(
    controller: &TransformStreamDefaultController<O>,
    cancel_rx: &mut CancelRx,
    error: &StreamError,
) -> Option<(CancelRequest, Option<StreamError>)> {
    controller.readable_controller.error(error.clone());
    let request = if controller.readable_controller.ended_by_cancel().await {
        cancel_rx.next().await
    } else {
        None
    };
    let Some(request) = request else {
        controller.error(error.clone());
        return None;
    };
    // A call that the cancel refused a chunk has not failed by itself, whatever it made of the refusal.
    let refused = controller.shared.enqueue_refused.load(Ordering::Acquire);
    Some((request, (!refused).then(|| error.clone())))
}

/// The spec's TransformStreamDefaultSinkAbortAlgorithm, which `writable.abort()` waits for. It
/// calls the same `[[cancelAlgorithm]]` as a `readable.cancel()`.
async fn abort<I: MaybeSend + 'static, O: MaybeSend + 'static, T>(
    transformer: &mut T,
    controller: &TransformStreamDefaultController<O>,
    reason: Option<StreamError>,
) -> StreamResult<()>
where
    T: Transformer<I, O>,
{
    let cancelled = transformer.cancel(reason.clone()).await;
    let outcome = controller.outcome(cancelled).await;
    // If the cancel failed or errored the controller, that error already stands on both sides and
    // the readable's stored error must not become the reason.
    let error = match &outcome {
        Ok(()) => reason.unwrap_or(StreamError::Aborted),
        Err(error) => error.clone(),
    };
    controller.error(error);
    outcome
}

/// The spec's TransformStreamDefaultSourceCancelAlgorithm, which `readable.cancel()` waits for.
///
/// The readable is already closed by its own cancel path. The writable errors with the
/// transformer's failure if there was one, else with the cancel reason.
///
/// `failure` is that of a call to the transformer which the cancel overtook. It counts only if the
/// cancel is still running after its first poll, as the spec looks at the writable side only once the
/// cancel has settled.
///
/// `release` lets go of what waits on the writable side. It runs as soon as the transform's side
/// errors that side, as TransformStreamErrorWritableAndUnblockWrite does, and otherwise once the
/// cancel is over.
async fn cancel<I: MaybeSend + 'static, O: MaybeSend + 'static, T>(
    transformer: &mut T,
    controller: &TransformStreamDefaultController<O>,
    transform_rx: &mut UnboundedReceiver<TransformCommand<I>>,
    (reason, completion): CancelRequest,
    mut failure: Option<StreamError>,
    release: impl FnOnce(),
) -> StreamResult<()>
where
    T: Transformer<I, O>,
{
    let shared = &controller.shared;
    let failed_before = shared.raised_error().is_some();
    let mut release = Some(release);
    let mut ending = None;
    // What the writable side failed with, if `failure` came to count.
    let mut failed_with = None;
    let mut call = std::pin::pin!(transformer.cancel(reason.clone()));
    let cancelled = poll_fn(|cx| {
        let result = call.as_mut().poll(cx);
        if result.is_pending()
            && let Some(error) = failure.take()
        {
            controller.error(error.clone());
            failed_with = Some(shared.writable_controller.failure().unwrap_or(error));
        }
        // The writable side has to have the error too, or what is released could start a call.
        let errored =
            || shared.raised_error().is_some() && shared.writable_controller.failure().is_some();
        if release.is_some()
            && poll_registered(&shared.backpressure.task_waker, cx, errored).is_ready()
        {
            release.take().into_iter().for_each(|release| release());
        }
        if release.is_none() && ending.is_none() {
            while let Poll::Ready(Some(command)) = transform_rx.poll_next_unpin(cx) {
                match command {
                    TransformCommand::Write { completion, .. } => {
                        let error = shared
                            .writable_controller
                            .failure()
                            .or_else(|| shared.writable_error());
                        let _ = completion.send(Err(error.unwrap_or(StreamError::Canceled)));
                    }
                    TransformCommand::Close { completion }
                    | TransformCommand::Abort { completion, .. } => {
                        ending = Some(completion);
                        break;
                    }
                }
            }
        }
        result
    })
    .await;
    // terminate() errors the writable side alone, which fails the cancel as error() does. The first
    // of the two calls is the one that the writable side keeps.
    let raised = controller.shared.raised_error().filter(|_| !failed_before);
    let outcome = match (cancelled, failed_with.or(raised)) {
        (Ok(()), Some(error)) => Err(error),
        (cancelled, _) => controller.outcome(cancelled).await,
    };
    let error = match &outcome {
        Ok(()) => reason.unwrap_or(StreamError::Canceled),
        Err(error) => error.clone(),
    };
    controller.error_writable(error);
    let _ = completion.send(outcome.clone());
    if let Some(release) = release {
        release();
    }
    if let Some(ending) = ending {
        let _ = ending.send(outcome.clone());
    }
    outcome
}

/// Runs a [`cancel`] that arrived during a write, which then fails with the writable side's error.
async fn cancel_write<I: MaybeSend + 'static, O: MaybeSend + 'static, T>(
    transformer: &mut T,
    controller: &TransformStreamDefaultController<O>,
    transform_rx: &mut UnboundedReceiver<TransformCommand<I>>,
    request: CancelRequest,
    write: oneshot::Sender<StreamResult<()>>,
) -> StreamResult<()>
where
    T: Transformer<I, O>,
{
    let shared = &controller.shared;
    let release = || {
        // What the writable side failed with first, which is an earlier abort() if there was one.
        let error = shared
            .writable_controller
            .failure()
            .or_else(|| shared.writable_error());
        let _ = write.send(Err(error.unwrap_or(StreamError::Canceled)));
    };
    cancel(
        transformer,
        controller,
        transform_rx,
        request,
        None,
        release,
    )
    .await
}

/// A [`Transformer`] that passes chunks on unchanged, as a transform stream without a transformer does
/// in the spec.
///
/// It turns a writable side into a readable one, as a channel does, and its strategies make a buffer
/// between two parts of a pipeline.
pub struct IdentityTransformer<T> {
    _phantom: PhantomData<fn(T) -> T>,
}

debug_by_name!([T] IdentityTransformer<T>);

impl<T> IdentityTransformer<T> {
    pub fn new() -> Self {
        Self {
            _phantom: PhantomData,
        }
    }
}

impl<T> Default for IdentityTransformer<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: MaybeSend + 'static> Transformer<T, T> for IdentityTransformer<T> {
    fn transform(
        &mut self,
        chunk: T,
        controller: &mut TransformStreamDefaultController<T>,
    ) -> impl Future<Output = StreamResult<()>> {
        let result = controller.enqueue(chunk);
        future::ready(result)
    }
}

/// Sets up a [`TransformStream`], which `spawn`, `spawn_parts` or `prepare` makes.
/// [`TransformStream::builder`] returns it.
#[must_use = "the stream does not exist until `spawn` or `prepare` makes it"]
pub struct TransformStreamBuilder<I, O, T> {
    transformer: T,
    writable_strategy: BoxedStrategy<I>,
    readable_strategy: BoxedStrategy<O>,
}

debug_by_name!([I, O, T] TransformStreamBuilder<I, O, T>);

impl<I: MaybeSend + 'static, O: MaybeSend + 'static, T: Transformer<I, O> + 'static>
    TransformStreamBuilder<I, O, T>
{
    fn new(transformer: T) -> Self {
        Self {
            transformer,
            // Spec defaults: writable HWM 1, readable HWM 0.
            writable_strategy: Box::new(CountQueuingStrategy::new(1)),
            readable_strategy: Box::new(CountQueuingStrategy::new(0)),
        }
    }

    /// Sets how many chunks a writer can write ahead of the transformer. The default is one chunk.
    pub fn writable_strategy<S: QueuingStrategy<I> + MaybeSend + MaybeSync + 'static>(
        mut self,
        s: S,
    ) -> Self {
        self.writable_strategy = Box::new(s);
        self
    }

    /// Sets how many chunks the transformer can make ahead of a reader. The default is none, so the
    /// transformer is called only once the readable side is read.
    pub fn readable_strategy<S: QueuingStrategy<O> + MaybeSend + MaybeSync + 'static>(
        mut self,
        s: S,
    ) -> Self {
        self.readable_strategy = Box::new(s);
        self
    }

    /// Return stream + futures without spawning
    pub fn prepare(
        self,
    ) -> (
        TransformStream<I, O>,
        impl Future<Output = ()>,
        impl Future<Output = ()>,
        impl Future<Output = ()>,
    ) {
        TransformStream::new_inner(
            self.transformer,
            self.writable_strategy,
            self.readable_strategy,
        )
    }

    /// Hands the tasks of both sides and of the transformer to `spawn_fn` as one, and returns the stream.
    ///
    /// The task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn<F, R>(self, spawn_fn: F) -> TransformStream<I, O>
    where
        F: FnOnce(PlatformFuture<'static, ()>) -> R,
    {
        let (stream, rfut, wfut, tfut) = self.prepare();
        let fut = async move {
            futures::join!(rfut, wfut, tfut);
        };
        spawn_fn(Box::pin(fut));
        stream
    }

    /// Hands the task of the readable side to `rf`, that of the writable side to `wf` and the
    /// transformer's to `tf`, and returns the stream.
    ///
    /// Each task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn_parts<F1, F2, F3, R1, R2, R3>(
        self,
        rf: F1,
        wf: F2,
        tf: F3,
    ) -> TransformStream<I, O>
    where
        F1: FnOnce(PlatformFuture<'static, ()>) -> R1,
        F2: FnOnce(PlatformFuture<'static, ()>) -> R2,
        F3: FnOnce(PlatformFuture<'static, ()>) -> R3,
    {
        let (stream, rfut, wfut, tfut) = self.prepare();
        rf(Box::pin(rfut));
        wf(Box::pin(wfut));
        tf(Box::pin(tfut));
        stream
    }
}

impl<I: MaybeSend + 'static, O: MaybeSend + 'static> TransformStream<I, O> {
    /// Returns a builder for this transform stream
    pub fn builder<T: Transformer<I, O> + 'static>(
        transformer: T,
    ) -> TransformStreamBuilder<I, O, T> {
        TransformStreamBuilder::new(transformer)
    }
}

#[cfg(test)]
mod builder_tests;
#[cfg(test)]
mod tests;
