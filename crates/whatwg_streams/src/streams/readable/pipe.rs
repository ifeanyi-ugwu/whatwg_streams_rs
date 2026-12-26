use super::super::platform::{MaybeSend, PlatformFuture};
use super::super::shared::{AbortSignal, StreamResult, debug_by_name};
use super::super::writable::{WritableHandle, WritableObserver};
use super::{
    DefaultStream, ReadableStream, StreamError, StreamTypeMarker, TransformStream, WritableStream,
    handle::ReadableHandle,
};
use futures::{
    FutureExt, StreamExt,
    future::{Either, join, join3, maybe_done, pending, poll_fn, select},
    stream::FuturesUnordered,
};
use std::{borrow::Borrow, convert::Infallible, future::Future, pin::pin, task::Poll};

/// Why a pipe stopped moving chunks.
enum End {
    SourceClosed,
    SourceErrored(StreamError),
    DestinationClosed,
    DestinationErrored(StreamError),
    Signalled(Option<StreamError>),
}

impl End {
    fn of_destination(closing: StreamResult<()>) -> Self {
        closing.map_or_else(Self::DestinationErrored, |()| Self::DestinationClosed)
    }
}

/// A chunk that has been read and waits to be written. Goes back to the source if it is dropped
/// before that.
struct HeldChunk<'a, T: MaybeSend + 'static, K: StreamTypeMarker> {
    source: &'a ReadableHandle<T, K>,
    chunk: Option<T>,
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> Drop for HeldChunk<'_, T, K> {
    fn drop(&mut self) {
        if let Some(chunk) = self.chunk.take() {
            self.source.unread(chunk);
        }
    }
}

/// Waits for something that the destination has still to finish. The write in its sink may end only
/// when the sink is told to abort. If the destination has failed, nothing but the signal is left to
/// say so.
async fn pass_on_abort_during<T, F: Future>(
    signal: Option<&AbortSignal>,
    destination: &WritableObserver<T>,
    waiting: F,
) -> F::Output {
    let pass_on_abort = async {
        if let Some(signal) = signal {
            join(signal.aborted_future(), destination.failed()).await;
            destination.pass_on_abort(signal.reason());
        }
        pending::<Infallible>().await
    };
    match select(pin!(waiting), pin!(pass_on_abort)).await {
        Either::Left((output, _)) => output,
        Either::Right((never, _)) => match never {},
    }
}

/// Moves the chunks and then shuts both ends down.
///
/// The destination is a handle or a reference to one. A pipe that owns it drops it as soon as it has
/// asked for everything it is going to ask for, or cannot write any more. A transform that is stuck
/// on a chunk drops that call once its other side is gone too. Without that, the pipe would wait for
/// the call, and the call for the pipe.
async fn pipe<T, K, D>(
    source: &ReadableHandle<T, K>,
    destination: D,
    options: StreamPipeOptions,
) -> StreamResult<()>
where
    T: MaybeSend + 'static,
    K: StreamTypeMarker,
    D: Borrow<WritableHandle<T>>,
{
    let writer: &WritableHandle<T> = destination.borrow();
    let mut writes = FuturesUnordered::new();
    let transfer = async {
        // Keeps its result, because the loop comes back to it after a chunk is written.
        let mut source_closed = pin!(maybe_done(source.closed()));
        let mut destination_closing = pin!(writer.closing().fuse());
        let mut left_over = HeldChunk {
            source,
            chunk: None,
        };
        loop {
            // A write fails only if the destination has failed or is closing, and that is
            // checked next.
            while let Some(Some(_)) = writes.next().now_or_never() {}

            // A destination may never have room, so both ends are watched while waiting for
            // it. The order of the checks decides which end is reported when both are over.
            let holds_chunk = left_over.chunk.is_some();
            let mut ready = pin!(writer.ready());
            let end = poll_fn(|cx| {
                let _ = source_closed.as_mut().poll(cx);
                let closed = source_closed.as_mut().output_mut();
                if let Some(Err(err)) = closed {
                    return Poll::Ready(Some(End::SourceErrored(err.clone())));
                }
                if let Poll::Ready(closing) = destination_closing.as_mut().poll(cx) {
                    return Poll::Ready(Some(End::of_destination(closing)));
                }
                if closed.is_some() && !holds_chunk {
                    return Poll::Ready(Some(End::SourceClosed));
                }
                ready
                    .as_mut()
                    .poll(cx)
                    .map(|ready| ready.err().map(End::DestinationErrored))
            })
            .await;
            match end {
                None => {}
                // A closed source can still hold a chunk that an abandoned read gave back.
                // Such a chunk waits here for room like any other.
                Some(End::SourceClosed) => match source.read().await {
                    Ok(Some(chunk)) => {
                        left_over.chunk = Some(chunk);
                        continue;
                    }
                    Ok(None) => return End::SourceClosed,
                    Err(err) => return End::SourceErrored(err),
                },
                Some(end) => return end,
            }

            let chunk = match left_over.chunk.take() {
                Some(chunk) => chunk,
                None => {
                    let mut read = pin!(source.read());
                    let read = poll_fn(|cx| {
                        let _ = source_closed.as_mut().poll(cx);
                        let source_failed =
                            matches!(source_closed.as_mut().output_mut(), Some(Err(_)));
                        // Once the source has failed, the read settles by itself: with that
                        // error, or with a chunk it was given earlier, which is still written.
                        let closing = destination_closing.as_mut().poll(cx);
                        if let (false, Poll::Ready(closing)) = (source_failed, closing) {
                            return Poll::Ready(Err(End::of_destination(closing)));
                        }
                        read.as_mut().poll(cx).map(Ok)
                    })
                    .await;
                    match read {
                        Err(end) => return end,
                        Ok(Ok(Some(chunk))) => chunk,
                        Ok(Ok(None)) => return End::SourceClosed,
                        Ok(Err(err)) => return End::SourceErrored(err),
                    }
                }
            };
            // Not awaited yet: the spec fills the destination's queue ahead of the sink.
            match writer.write(chunk) {
                Ok(write) => writes.push(write),
                // The destination has failed or is closing, and that is checked next.
                Err(refused) => source.unread(refused.chunk),
            }
        }
    };

    let end = match &options.signal {
        // The signal is polled first, so one that has already fired stops the pipe before it
        // does any work. A shutdown that has started runs to its end, whatever the signal does.
        Some(signal) => match select(pin!(signal.aborted_future()), pin!(transfer)).await {
            Either::Left(_) => End::Signalled(signal.reason()),
            // It fired after it was polled here, and whatever ended the transfer in the same
            // poll may have been a reaction to it.
            Either::Right(_) if signal.aborted() => End::Signalled(signal.reason()),
            Either::Right((end, _)) => end,
        },
        None => transfer.await,
    };

    let observer = writer.observe();
    let failed_first = observer.failure().is_some();
    let passed_on_signal = options.signal.as_ref().filter(|_| {
        let aborts_by_itself = matches!(end, End::Signalled(_)) && !failed_first;
        !options.prevent_abort && !aborts_by_itself
    });
    let writes_settled = pass_on_abort_during(passed_on_signal, &observer, async {
        let mut outcome = Ok(());
        while let Some(result) = writes.next().await {
            outcome = outcome.and(result);
        }
        outcome
    });
    let cancel_source = |reason| async {
        if options.prevent_cancel {
            return Ok(());
        }
        source.cancel(reason).await
    };

    // Each arm is the spec's "shutdown with an action": if the action fails, that failure is
    // what the pipe reports.
    match end {
        End::SourceClosed => {
            let failed = pin!(observer.failed());
            match select(pin!(writes_settled), failed).await {
                Either::Left((written, _)) if options.prevent_close => written,
                Either::Left(_) => {
                    let closed = writer.start_close();
                    drop(destination);
                    // The sink may still be writing a chunk that was queued before this pipe began.
                    pass_on_abort_during(passed_on_signal, &observer, closed?).await
                }
                Either::Right((error, writes_settled)) => {
                    drop(destination);
                    let written = writes_settled.await;
                    if options.prevent_close {
                        return written;
                    }
                    Err(error)
                }
            }
        }
        End::SourceErrored(err) => {
            let failed = pin!(observer.failed());
            match select(pin!(writes_settled), failed).await {
                Either::Left(_) if options.prevent_abort => {}
                Either::Left(_) => {
                    let aborted = writer.start_abort(Some(err.clone()));
                    drop(destination);
                    aborted?.await?;
                }
                // By the time these writes settle the destination has finished failing, and an abort
                // would do nothing.
                Either::Right((_, writes_settled)) => {
                    drop(destination);
                    let _ = writes_settled.await;
                }
            }
            Err(err)
        }
        End::DestinationClosed => {
            drop(destination);
            let cancel = cancel_source(Some(StreamError::DestinationClosed));
            join(cancel, writes_settled).await.0?;
            Err(StreamError::DestinationClosed)
        }
        End::DestinationErrored(err) => {
            drop(destination);
            let cancel = cancel_source(Some(err.clone()));
            join(cancel, writes_settled).await.0?;
            Err(err)
        }
        End::Signalled(reason) => {
            // The signal acts only on an end that is still open. One that failed first, even
            // while the request was on its way to it, has nothing to add to the result.
            let aborted_with = reason.clone().unwrap_or(StreamError::Aborted);
            let abort = (!options.prevent_abort && !failed_first)
                .then(|| writer.start_abort(reason.clone()));
            drop(destination);
            let abort = async {
                let Some(aborted) = abort else {
                    return Ok(());
                };
                let result = match aborted {
                    Ok(aborted) => aborted.await,
                    Err(err) => Err(err),
                };
                match observer.failure() {
                    Some(err) if err != aborted_with => Ok(()),
                    _ => result,
                }
            };
            let cancel = async {
                let result = cancel_source(reason.clone()).await;
                // A cancel that got there first has closed the source, whatever it returned.
                match source.closed().now_or_never() {
                    Some(Err(_)) => Ok(()),
                    _ => result,
                }
            };
            let (aborted, cancelled, _) = join3(abort, cancel, writes_settled).await;
            aborted.and(cancelled)?;
            Err(aborted_with)
        }
    }
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> ReadableStream<T, K> {
    /// Moves every chunk into `destination`, then closes it.
    ///
    /// If the source fails, the destination is aborted with the source's error. If the destination
    /// fails, or has been told to close before the pipe started, the source is cancelled with that
    /// error, which is [`StreamError::DestinationClosed`] for a destination that is closing or closed. Either way
    /// the pipe returns the error. [`StreamPipeOptions`] can turn off each of these effects on the
    /// other end.
    ///
    /// The pipe returns only when the destination has settled every chunk it was given. With
    /// `prevent_close`, a chunk that could not be written is still reported as an error.
    ///
    /// It therefore waits for a sink that never finishes a chunk, or for a transform that never does.
    /// Dropping the other side of that transform does not help, because `destination` is still there.
    /// Drop the pipe and the destination, or use [`pipe_through`](Self::pipe_through), which
    /// [lets go](TransformStream#dropping-one-side) of the transform by itself.
    ///
    /// A destination whose high-water mark is 0 never has room, as in the standard, and the pipe never gives
    /// it a chunk. It stays pending until either end closes or fails. The default mark is 1.
    ///
    /// # Using the ends afterwards
    ///
    /// Both ends are the caller's again once the pipe has returned or been dropped. Dropping it
    /// closes, aborts and cancels nothing, unless it had already begun to shut down: what it has asked
    /// of an end by then still happens. However the pipe ends, a chunk that the destination has not
    /// accepted is still in the source, unless the source was cancelled or has failed.
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use futures::StreamExt;
    /// # use whatwg_streams::{ReadableStream, StreamPipeOptions, StreamResult, WritableStream};
    /// async fn append_and_close(
    ///     source: &mut ReadableStream<u32>,
    ///     log: &mut WritableStream<u32>,
    /// ) -> StreamResult<()> {
    ///     let options = StreamPipeOptions::new().prevent_close(true);
    ///     let pipe = source.pipe_to(log, Some(options));
    ///     pipe.await?;
    ///     log.close().await
    /// }
    /// ```
    ///
    /// Neither end can be used while the pipe runs. To stop it from elsewhere, give it a
    /// [`signal`](StreamPipeOptions::signal). Closing the destination does not compile:
    ///
    /// ```compile_fail,E0502
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use futures::StreamExt;
    /// # use whatwg_streams::{ReadableStream, StreamPipeOptions, StreamResult, WritableStream};
    /// async fn append_and_close(
    ///     source: &mut ReadableStream<u32>,
    ///     log: &mut WritableStream<u32>,
    /// ) -> StreamResult<()> {
    ///     let options = StreamPipeOptions::new().prevent_close(true);
    ///     let pipe = source.pipe_to(log, Some(options));
    ///     log.close().await?;
    ///     pipe.await?;
    ///     log.close().await
    /// }
    /// ```
    ///
    /// Nor does reading from the source:
    ///
    /// ```compile_fail,E0499
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use futures::StreamExt;
    /// # use whatwg_streams::{ReadableStream, StreamPipeOptions, StreamResult, WritableStream};
    /// async fn append_and_close(
    ///     source: &mut ReadableStream<u32>,
    ///     log: &mut WritableStream<u32>,
    /// ) -> StreamResult<()> {
    ///     let options = StreamPipeOptions::new().prevent_close(true);
    ///     let pipe = source.pipe_to(log, Some(options));
    ///     source.next().await;
    ///     pipe.await?;
    ///     log.close().await
    /// }
    /// ```
    pub async fn pipe_to(
        &mut self,
        destination: &mut WritableStream<T>,
        options: Option<StreamPipeOptions>,
    ) -> StreamResult<()> {
        // The read that a dropped `next()` left behind would take a chunk from the pipe.
        self.poll_read.in_flight = None;
        pipe(
            &self.handle,
            &destination.handle,
            options.unwrap_or_default(),
        )
        .await
    }
}

/// A [`pipe_through`](ReadableStream::pipe_through) that has not started yet. `spawn` and `prepare`
/// return its output.
#[must_use = "nothing flows until `spawn` or `prepare` starts the pipe"]
pub struct PipeBuilder<T, O, K = DefaultStream>
where
    T: MaybeSend + 'static,
    O: MaybeSend + 'static,
    K: StreamTypeMarker,
{
    source_stream: ReadableStream<T, K>,
    transform: TransformStream<T, O>,
    options: Option<StreamPipeOptions>,
}

debug_by_name!([T: MaybeSend + 'static, O: MaybeSend + 'static, K: StreamTypeMarker] PipeBuilder<T, O, K>);

impl<T, O, K> PipeBuilder<T, O, K>
where
    T: MaybeSend + 'static,
    O: MaybeSend + 'static,
    K: StreamTypeMarker,
{
    fn new(
        source_stream: ReadableStream<T, K>,
        transform: TransformStream<T, O>,
        options: Option<StreamPipeOptions>,
    ) -> Self {
        Self {
            source_stream,
            transform,
            options,
        }
    }

    /// Prepare without spawning: returns the readable and the unspawned pipe future
    pub fn prepare(self) -> (ReadableStream<O>, impl Future<Output = StreamResult<()>>) {
        let (readable, writable) = self.transform.split();
        let (source, destination) = (self.source_stream.into_handle(), writable.handle);
        let options = self.options.unwrap_or_default();
        let pipe_future = async move { pipe(&source, destination, options).await };

        (readable, pipe_future)
    }

    /// Hands the pipe's task to `spawn_fn` and returns the readable side of the transform. The result
    /// of the pipe is dropped. [`prepare`](Self::prepare) gives access to it.
    ///
    /// The task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn<SpawnFn, R>(self, spawn_fn: SpawnFn) -> ReadableStream<O>
    where
        SpawnFn: FnOnce(PlatformFuture<'static, ()>) -> R,
    {
        let (readable, pipe_future) = self.prepare();
        let fut = Box::pin(async move {
            let _ = pipe_future.await;
        });
        spawn_fn(fut);
        readable
    }
}

impl<T: MaybeSend + 'static, K: StreamTypeMarker> ReadableStream<T, K> {
    /// Pipes the stream into the writable side of `transform`. The builder that this returns starts the
    /// pipe, and gives back the readable side.
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// use whatwg_streams::{IdentityTransformer, ReadableStream, TransformStream};
    /// # #[cfg(feature = "send")]
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let transform = TransformStream::builder(IdentityTransformer::new()).spawn(tokio::spawn);
    /// let output = ReadableStream::from_vec(vec![1, 2])
    ///     .spawn(tokio::spawn)
    ///     .pipe_through(transform, None)
    ///     .spawn(tokio::spawn);
    ///
    /// assert_eq!(output.get_reader().read().await, Ok(Some(1)));
    /// # });
    /// ```
    pub fn pipe_through<O>(
        self,
        transform: TransformStream<T, O>,
        options: Option<StreamPipeOptions>,
    ) -> PipeBuilder<T, O, K>
    where
        O: MaybeSend + 'static,
    {
        PipeBuilder::new(self, transform, options)
    }
}

/// What a pipe does to one end when the other one finishes or fails, and what can stop it.
///
/// By default, the pipe closes the destination when the source closes, aborts it when the source fails,
/// and cancels the source when the destination fails.
///
/// ```
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
/// use whatwg_streams::StreamPipeOptions;
///
/// let options = StreamPipeOptions::new().prevent_close(true);
/// ```
///
/// More options may be added, so a struct literal does not compile outside this crate:
///
/// ```compile_fail,E0639
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
/// use whatwg_streams::StreamPipeOptions;
///
/// let options = StreamPipeOptions { prevent_close: true, ..Default::default() };
/// ```
#[derive(Debug, Clone, Default)]
#[must_use = "the options do nothing until a pipe is given them"]
#[non_exhaustive]
pub struct StreamPipeOptions {
    /// Leaves the destination open when the source closes.
    pub prevent_close: bool,
    /// Does not abort the destination when the source fails or the signal fires.
    pub prevent_abort: bool,
    /// Does not cancel the source when the destination fails or closes, or the signal fires.
    pub prevent_cancel: bool,
    /// Stops the pipe: the source is cancelled and the destination aborted, both with the signal's
    /// reason, and chunks still queued in the destination are rejected. The pipe then returns that
    /// reason, or [`StreamError::Aborted`] if there is none, even if an end has failed by the time it
    /// sees the signal. If the `cancel()` or `abort()` fails, it returns that error instead.
    ///
    /// Once the pipe has begun to shut down because one of its ends closed or failed, the signal does
    /// not change what it returns. If the destination has failed and the pipe waits for its sink to
    /// finish a chunk, whoever wrote that chunk, the sink is told of the abort, because it may finish
    /// only then. It is not told if `prevent_abort` is set, or if the destination has not failed.
    pub signal: Option<AbortSignal>,
}

impl StreamPipeOptions {
    /// The same as [`default`](Self::default): nothing is prevented, and there is no signal.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the [`prevent_close`](Self#structfield.prevent_close) field.
    pub fn prevent_close(mut self, prevent: bool) -> Self {
        self.prevent_close = prevent;
        self
    }

    /// Sets the [`prevent_abort`](Self#structfield.prevent_abort) field.
    pub fn prevent_abort(mut self, prevent: bool) -> Self {
        self.prevent_abort = prevent;
        self
    }

    /// Sets the [`prevent_cancel`](Self#structfield.prevent_cancel) field.
    pub fn prevent_cancel(mut self, prevent: bool) -> Self {
        self.prevent_cancel = prevent;
        self
    }

    /// Sets the [`signal`](Self#structfield.signal) field.
    pub fn signal(mut self, signal: AbortSignal) -> Self {
        self.signal = Some(signal);
        self
    }
}
