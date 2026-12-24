use super::super::{CountQueuingStrategy, QueuingStrategy, Unlocked};
use super::{
    error::StreamError,
    readable::{DefaultStream, ReadableSource, ReadableStream, ReadableStreamDefaultController},
    writable::{WritableSink, WritableStream, WritableStreamDefaultController},
};
use crate::platform::{MaybeSend, SharedPtr};
use futures::{
    FutureExt,
    channel::{
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
        oneshot,
    },
    future::{self, Future, poll_fn},
    stream::StreamExt,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use super::shared::StreamResult;

/// Commands sent from the writable side to the transform task
#[derive(Debug)]
enum TransformCommand<I> {
    Write {
        chunk: I,
        completion: oneshot::Sender<StreamResult<()>>,
    },
    Close {
        completion: oneshot::Sender<StreamResult<()>>,
    },
    Abort {
        reason: Option<String>,
        completion: oneshot::Sender<StreamResult<()>>,
    },
}

/// TransformStream connecting readable and writable sides
pub struct TransformStream<I: MaybeSend + 'static, O: MaybeSend + 'static> {
    readable: ReadableStream<O, TransformReadableSource<O>, DefaultStream, Unlocked>,
    writable: WritableStream<I, TransformWritableSink<I>, Unlocked>,
}

impl<I: MaybeSend + 'static, O: MaybeSend + 'static> TransformStream<I, O> {
    /// Internal builder that wires everything up but does not spawn anything.
    fn new_inner<T>(
        transformer: T,
        writable_strategy: crate::platform::BoxedStrategy<I>,
        readable_strategy: crate::platform::BoxedStrategy<O>,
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
        let (cancel_tx, cancel_rx): (CancelTx, CancelRx) = unbounded();
        let backpressure = SharedPtr::new(Backpressure::new(readable_strategy.high_water_mark()));

        // Writable is created first so its controller can be handed to the readable
        // source — the readable source's cancel() needs it to error the writable side
        // per spec §6.3.4 (cancelling the readable errors the writable).
        let writable_sink = TransformWritableSink::new(transform_tx);
        let (writable, writable_fut) = WritableStream::new_inner(writable_sink, writable_strategy);

        let readable_source = TransformReadableSource::new(
            writable.controller.clone(),
            cancel_tx,
            backpressure.clone(),
        );
        let (readable, readable_fut) =
            ReadableStream::new_inner(readable_source, readable_strategy);

        let controller = TransformStreamDefaultController::new(
            readable.controller.clone(),
            writable.controller.clone(),
            backpressure,
        );

        let transform_fut = transform_task(transformer, transform_rx, cancel_rx, controller);

        (
            TransformStream { readable, writable },
            readable_fut,
            writable_fut,
            transform_fut,
        )
    }

    /// Get the readable side
    pub fn readable(
        self,
    ) -> ReadableStream<O, TransformReadableSource<O>, DefaultStream, Unlocked> {
        self.readable
    }

    /// Get the writable side  
    pub fn writable(self) -> WritableStream<I, TransformWritableSink<I>, Unlocked> {
        self.writable
    }

    /// Split into both sides
    #[allow(clippy::type_complexity)]
    pub fn split(
        self,
    ) -> (
        ReadableStream<O, TransformReadableSource<O>, DefaultStream, Unlocked>,
        WritableStream<I, TransformWritableSink<I>, Unlocked>,
    ) {
        (self.readable, self.writable)
    }
}

/// Controller for transform operations
pub struct TransformStreamDefaultController<O: MaybeSend + 'static> {
    readable_controller: SharedPtr<ReadableStreamDefaultController<O>>,
    writable_controller: SharedPtr<WritableStreamDefaultController>,
    backpressure: SharedPtr<Backpressure>,
    // The first error passed to `error()`, captured synchronously. A transformer's `cancel()` may
    // signal failure by calling `error()` rather than returning `Err`; the cancel routing reads
    // this back to reject the cancel with the same error (the readable/writable stored errors are
    // set through async channel messages, so their values are not readable synchronously).
    errored_with: SharedPtr<std::sync::Mutex<Option<StreamError>>>,
}

// Hand-written rather than derived so it does not require `O: Clone` — every field is a
// `SharedPtr`, so cloning shares the same controllers. A transformer can capture a clone in
// `start()` and reach it from `cancel()`/`flush()`, which receive no controller.
impl<O: MaybeSend + 'static> Clone for TransformStreamDefaultController<O> {
    fn clone(&self) -> Self {
        Self {
            readable_controller: self.readable_controller.clone(),
            writable_controller: self.writable_controller.clone(),
            backpressure: self.backpressure.clone(),
            errored_with: self.errored_with.clone(),
        }
    }
}

impl<O: MaybeSend + 'static> TransformStreamDefaultController<O> {
    fn new(
        readable_controller: SharedPtr<ReadableStreamDefaultController<O>>,
        writable_controller: SharedPtr<WritableStreamDefaultController>,
        backpressure: SharedPtr<Backpressure>,
    ) -> Self {
        Self {
            readable_controller,
            writable_controller,
            backpressure,
            errored_with: SharedPtr::new(std::sync::Mutex::new(None)),
        }
    }

    /// Enqueue to readable side
    pub fn enqueue(&self, chunk: O) -> StreamResult<()> {
        let round = self.backpressure.round();
        self.readable_controller.enqueue(chunk)?;
        if self.desired_size().is_none_or(|size| size <= 0) {
            self.backpressure.apply(round);
        }
        Ok(())
    }

    /// Errors both the readable and writable side of the transform stream
    pub fn error(&self, error: StreamError) -> StreamResult<()> {
        self.record_error(&error);
        self.readable_controller.error(error.clone())?;
        self.writable_controller.error(error);
        self.backpressure.wake_all();
        Ok(())
    }

    fn record_error(&self, error: &StreamError) {
        let mut guard = self.errored_with.lock().unwrap();
        if guard.is_none() {
            *guard = Some(error.clone());
        }
    }

    /// The first error raised via `error()`, if any. The cancel routing uses this to detect a
    /// `Transformer::cancel()` that errored the controller instead of returning `Err`.
    pub(super) fn error_raised(&self) -> Option<StreamError> {
        self.errored_with.lock().unwrap().clone()
    }

    /// Error only the writable side (spec `TransformStreamErrorWritableAndUnblockWrite`), leaving
    /// the readable to be closed by its own cancel path.
    pub(super) fn error_writable(&self, error: StreamError) {
        self.writable_controller.error(error);
    }

    /// Closes the readable side and errors the writable side of the stream
    pub fn terminate(&self) -> StreamResult<()> {
        self.readable_controller.close()?;
        self.writable_controller.error("Terminated".into());
        self.backpressure.wake_all();
        Ok(())
    }

    /// How much more the readable side can take before it reaches its high-water mark, by the
    /// readable strategy's sizes. Negative when it is over, `Some(0)` once closed, and `None`
    /// once errored.
    ///
    /// A chunk counts from the moment [`enqueue`](Self::enqueue) returns. A chunk meant for a
    /// `read()` that is already waiting counts too, until the readable side delivers it.
    pub fn desired_size(&self) -> Option<isize> {
        self.readable_controller.desired_size()
    }

    pub(super) async fn wait_for_readable_space(&self) {
        // Race both exit conditions so a cancel or abort unblocks the transform
        // task even when the readable queue is still full.
        futures::select! {
            _ = poll_fn(|cx| self.backpressure.poll_released(cx, &self.readable_controller)).fuse() => {}
            _ = self.writable_controller.abort_future().fuse() => {}
        }
    }
}

/// Transformer trait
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

    /// Called when the writable side is closed (before the readable is closed)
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
    /// If this method returns `Err`, the cancel/abort promise rejects with that error.
    fn cancel(
        &mut self,
        #[allow(unused)] reason: Option<String>,
    ) -> impl Future<Output = StreamResult<()>> + MaybeSend {
        future::ready(Ok(()))
    }
}

// Type-erased channel for routing readable.cancel() into the transform task so
// it can invoke Transformer::cancel(reason).  Using a separate channel (rather
// than adding a Cancel variant to TransformCommand<I>) avoids making
// TransformReadableSource generic over I, which would bleed into the public
// ReadableStream type parameter.
type CancelTx = UnboundedSender<(Option<String>, oneshot::Sender<StreamResult<()>>)>;
type CancelRx = UnboundedReceiver<(Option<String>, oneshot::Sender<StreamResult<()>>)>;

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
            // Wraps as `desired_size()` does, which `has_room` compares it with.
            high_water_mark: high_water_mark as isize,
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

    /// Resolves once the `round` that a `pull()` released is over.
    fn poll_applied<O: MaybeSend + 'static>(
        &self,
        cx: &mut Context<'_>,
        round: usize,
        readable: &ReadableStreamDefaultController<O>,
    ) -> Poll<()> {
        poll_registered(&self.pull_waker, cx, || {
            self.round() != round || readable.is_closed_or_errored()
        })
    }

    /// Resolves once the transformer may be given a chunk, or once the readable side has ended.
    fn poll_released<O: MaybeSend + 'static>(
        &self,
        cx: &mut Context<'_>,
        readable: &ReadableStreamDefaultController<O>,
    ) -> Poll<()> {
        poll_registered(&self.task_waker, cx, || {
            if readable.is_closed_or_errored() {
                return true;
            }
            let round = self.round();
            if !Self::is_released(round) {
                return false;
            }
            // A chunk enqueued while a `pull()` was releasing can have filled the queue since.
            let has_room = self.has_room(readable.desired_size());
            if !has_room {
                self.apply(round);
            }
            has_room
        })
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
/// Holds references to the writable controller, the cancel channel, and the
/// backpressure state so that:
/// - `pull()` releases backpressure (readable has room → transform can proceed)
/// - `cancel()` unblocks the transform and invokes `Transformer::cancel()` via the cancel
///   channel, after which the transform task errors the writable side
pub struct TransformReadableSource<O: MaybeSend + 'static> {
    writable_controller: crate::platform::SharedPtr<WritableStreamDefaultController>,
    cancel_tx: CancelTx,
    backpressure: SharedPtr<Backpressure>,
    cancelled: bool,
    _phantom: std::marker::PhantomData<O>,
}

impl<O: MaybeSend + 'static> TransformReadableSource<O> {
    fn new(
        writable_controller: crate::platform::SharedPtr<WritableStreamDefaultController>,
        cancel_tx: CancelTx,
        backpressure: SharedPtr<Backpressure>,
    ) -> Self {
        Self {
            writable_controller,
            cancel_tx,
            backpressure,
            cancelled: false,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<O: MaybeSend + 'static> Drop for TransformReadableSource<O> {
    fn drop(&mut self) {
        // cancel() leaves the writable's error to the transform task, which knows the reason.
        if !self.cancelled {
            self.writable_controller.error(StreamError::Canceled);
            self.backpressure.wake_all();
        }
    }
}

impl<O: MaybeSend + 'static> ReadableSource<O> for TransformReadableSource<O> {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<O>,
    ) -> StreamResult<()> {
        if let Some(round) = self.backpressure.release(controller.desired_size()) {
            // The readable side pulls again as soon as this returns and there is room, so
            // returning before a chunk came would spin while the upstream is still working.
            poll_fn(|cx| self.backpressure.poll_applied(cx, round, controller)).await;
        }
        Ok(())
    }

    async fn cancel(&mut self, reason: Option<String>) -> StreamResult<()> {
        self.cancelled = true;
        // Unblock a transform parked on backpressure so the task can run the cancel algorithm.
        self.backpressure.wake_all();

        // The writable is errored by the task *after* Transformer::cancel() runs, not
        // pre-emptively: the spec errors it with the cancel reason only when the algorithm
        // fulfils without erroring the readable — a cancel() that errors the controller must leave
        // its error as the writable's stored error. Route the reason into the transform task; if
        // the task is already gone, error the writable with the reason directly.
        let (result_tx, result_rx) = oneshot::channel();
        match self.cancel_tx.unbounded_send((reason.clone(), result_tx)) {
            Ok(()) => result_rx.await.unwrap_or(Ok(())),
            Err(_) => {
                let error = match &reason {
                    Some(r) => StreamError::from(r.as_str()),
                    None => StreamError::Canceled,
                };
                self.writable_controller.error(error);
                Ok(())
            }
        }
    }
}

/// Writable sink
pub struct TransformWritableSink<I: MaybeSend + 'static> {
    transform_tx: UnboundedSender<TransformCommand<I>>,
}

impl<I: MaybeSend + 'static> TransformWritableSink<I> {
    fn new(transform_tx: UnboundedSender<TransformCommand<I>>) -> Self {
        Self { transform_tx }
    }
}

impl<I: MaybeSend + 'static> WritableSink<I> for TransformWritableSink<I> {
    async fn write(
        &mut self,
        chunk: I,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        let (tx, rx) = oneshot::channel();

        self.transform_tx
            .unbounded_send(TransformCommand::Write {
                chunk,
                completion: tx,
            })
            .map_err(|_| StreamError::TaskDropped)?;

        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    async fn close(self) -> StreamResult<()> {
        let (tx, rx) = oneshot::channel();

        self.transform_tx
            .unbounded_send(TransformCommand::Close { completion: tx })
            .map_err(|_| StreamError::TaskDropped)?;

        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    async fn abort(&mut self, reason: Option<String>) -> StreamResult<()> {
        let (tx, rx) = oneshot::channel();

        self.transform_tx
            .unbounded_send(TransformCommand::Abort {
                reason,
                completion: tx,
            })
            .map_err(|_| StreamError::TaskDropped)?;

        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }
}

/// Transform task — drives the transformer and handles commands from both sides.
///
/// Two channels are monitored concurrently with `select!`:
/// - `transform_rx`: Write / Close / Abort commands from the writable sink
/// - `cancel_rx`: cancel signal from the readable source when it is cancelled
async fn transform_task<I: MaybeSend + 'static, O: MaybeSend + 'static, T>(
    mut transformer: T,
    mut transform_rx: UnboundedReceiver<TransformCommand<I>>,
    mut cancel_rx: CancelRx,
    mut controller: TransformStreamDefaultController<O>,
) where
    T: Transformer<I, O>,
{
    // Call start
    if let Err(error) = transformer.start(&mut controller).await {
        let _ = controller.error(error);
        return;
    }

    // Process commands from both channels concurrently.
    loop {
        futures::select! {
            cmd = transform_rx.next().fuse() => {
                match cmd {
                    Some(TransformCommand::Write { chunk, completion }) => {
                        controller.wait_for_readable_space().await;

                        let result = transformer.transform(chunk, &mut controller).await;
                        match result {
                            Ok(()) => { let _ = completion.send(Ok(())); }
                            Err(error) => {
                                let _ = controller.error(error.clone());
                                let _ = completion.send(Err(error));
                                break;
                            }
                        }
                    }

                    Some(TransformCommand::Close { completion: close_completion }) => {
                        // If readable.cancel() arrived at the same time as writable.close(),
                        // cancel wins — the spec forbids calling flush() while the cancel
                        // algorithm is in flight (cancel.any.js test 5).
                        if let Some(Some((reason, cancel_completion))) =
                            cancel_rx.next().now_or_never()
                        {
                            let result = transformer.cancel(reason).await;
                            let effective = match result {
                                Ok(()) => controller.error_raised().map_or(Ok(()), Err),
                                err => err,
                            };
                            let reject_err = effective
                                .clone()
                                .err()
                                .unwrap_or(StreamError::Canceled);
                            let _ = cancel_completion.send(effective);
                            let _ = controller.error(reject_err.clone());
                            let _ = close_completion.send(Err(reject_err));
                            break;
                        }

                        let flush_result = transformer.flush(&mut controller).await;
                        if let Err(error) = flush_result {
                            let _ = controller.error(error.clone());
                            let _ = close_completion.send(Err(error));
                        } else {
                            let _ = controller.terminate();
                            let _ = close_completion.send(Ok(()));
                        }
                        break;
                    }

                    Some(TransformCommand::Abort { reason, completion }) => {
                        // Call Transformer::cancel() — spec §6.3.2 uses the same
                        // [[cancelAlgorithm]] for both readable.cancel() and writable.abort().
                        let cancel_result = transformer.cancel(reason.clone()).await;
                        let effective = match cancel_result {
                            Ok(()) => controller.error_raised().map_or(Ok(()), Err),
                            err => err,
                        };
                        // A clean cancel errors both sides with the abort reason. If the cancel
                        // failed or errored the controller, that error already stands on both
                        // sides — do not overwrite the readable's stored error with the reason.
                        match &effective {
                            Ok(()) => {
                                let _ = controller.error(StreamError::Aborted(reason));
                            }
                            Err(e) => {
                                let _ = controller.error(e.clone());
                            }
                        }
                        // Per spec: abort() resolves/rejects with the cancel algorithm result.
                        let _ = completion.send(effective);
                        break;
                    }

                    None => break,
                }
            }

            // readable.cancel() routes here so Transformer::cancel() is called.
            cancel_msg = cancel_rx.next().fuse() => {
                match cancel_msg {
                    Some((reason, completion)) => {
                        let result = transformer.cancel(reason.clone()).await;
                        // A cancel() may signal failure by erroring the controller instead of
                        // returning Err; treat that as the cancel's rejection (spec: a fulfilled
                        // cancel whose readable is now errored rejects with the stored error).
                        let effective = match result {
                            Ok(()) => controller.error_raised().map_or(Ok(()), Err),
                            err => err,
                        };
                        let cancel_err = effective.clone().err();
                        let _ = completion.send(effective);

                        // Error the writable so concurrent writes/close reject: with the failure
                        // error if the cancel failed (both sides errored), else with the cancel
                        // reason (the readable is already closed by its own cancel path — spec
                        // TransformStreamErrorWritableAndUnblockWrite).
                        match &cancel_err {
                            Some(e) => {
                                let _ = controller.error(e.clone());
                            }
                            None => {
                                let reason_err = reason
                                    .map_or(StreamError::Canceled, |r| StreamError::from(r.as_str()));
                                controller.error_writable(reason_err);
                            }
                        }

                        // Drain any writable commands that arrived concurrently so their
                        // callers don't hang waiting for a response that will never come.
                        let reject_err = cancel_err.unwrap_or(StreamError::Canceled);
                        while let Some(Some(cmd)) = transform_rx.next().now_or_never() {
                            match cmd {
                                TransformCommand::Write { completion, .. } => {
                                    let _ = completion.send(Err(reject_err.clone()));
                                }
                                TransformCommand::Close { completion } => {
                                    let _ = completion.send(Err(reject_err.clone()));
                                }
                                TransformCommand::Abort { completion, .. } => {
                                    let _ = completion.send(Err(reject_err.clone()));
                                }
                            }
                        }

                        break;
                    }
                    None => break,
                }
            }
        }
    }
}

/// An identity transformer that passes chunks through unchanged.
pub struct IdentityTransformer<T> {
    _phantom: std::marker::PhantomData<T>,
}

impl<T> IdentityTransformer<T> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            _phantom: std::marker::PhantomData,
        }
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

pub struct TransformStreamBuilder<I, O, T> {
    transformer: T,
    writable_strategy: crate::platform::BoxedStrategyStatic<I>,
    readable_strategy: crate::platform::BoxedStrategyStatic<O>,
}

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

    pub fn writable_strategy<S: QueuingStrategy<I> + MaybeSend + 'static>(mut self, s: S) -> Self {
        self.writable_strategy = Box::new(s);
        self
    }

    pub fn readable_strategy<S: QueuingStrategy<O> + MaybeSend + 'static>(mut self, s: S) -> Self {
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

    /// Spawn bundled into one task
    pub fn spawn<F, R>(self, spawn_fn: F) -> TransformStream<I, O>
    where
        F: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream, rfut, wfut, tfut) = self.prepare();
        let fut = async move {
            futures::join!(rfut, wfut, tfut);
        };
        spawn_fn(Box::pin(fut));
        stream
    }

    /// Spawn using a static function reference
    pub fn spawn_ref<F, R>(self, spawn_fn: &'static F) -> TransformStream<I, O>
    where
        F: Fn(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream, rfut, wfut, tfut) = self.prepare();
        let fut = async move {
            futures::join!(rfut, wfut, tfut);
        };
        spawn_fn(Box::pin(fut));
        stream
    }

    /// Spawn each part separately
    pub fn spawn_parts<F1, F2, F3, R1, R2, R3>(
        self,
        rf: F1,
        wf: F2,
        tf: F3,
    ) -> TransformStream<I, O>
    where
        F1: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R1,
        F2: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R2,
        F3: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R3,
    {
        let (stream, rfut, wfut, tfut) = self.prepare();
        rf(Box::pin(rfut));
        wf(Box::pin(wfut));
        tf(Box::pin(tfut));
        stream
    }

    /// Spawn each part separately using static function references
    pub fn spawn_parts_ref<R1, R2, R3>(
        self,
        rf: &'static dyn Fn(crate::platform::PlatformFuture<'static, ()>) -> R1,
        wf: &'static dyn Fn(crate::platform::PlatformFuture<'static, ()>) -> R2,
        tf: &'static dyn Fn(crate::platform::PlatformFuture<'static, ()>) -> R3,
    ) -> TransformStream<I, O> {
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
