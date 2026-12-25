use super::{
    DefaultStream, ReadableStream, StreamError, StreamTypeMarker, TransformReadableSource,
    TransformStream, WritableSink, WritableStream,
};
use crate::platform::MaybeSend;
use crate::streams::Unlocked;
use crate::streams::shared::{AbortSignal, StreamResult};
use futures::{
    FutureExt, StreamExt,
    future::{Either, join, join3, maybe_done, poll_fn, select},
    stream::FuturesUnordered,
};
use std::{future::Future, pin::pin, task::Poll};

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

impl<T: MaybeSend + 'static, Source, S> ReadableStream<T, Source, S, Unlocked>
where
    S: StreamTypeMarker,
{
    async fn pipe_to_inner<Sink>(
        self,
        destination: &WritableStream<T, Sink>,
        options: Option<StreamPipeOptions>,
    ) -> StreamResult<()>
    where
        Sink: WritableSink<T> + 'static,
    {
        let options = options.unwrap_or_default();
        let (_, writer) = destination.get_writer()?;
        let (_stream, reader) = self.get_reader()?;

        let mut writes = FuturesUnordered::new();
        let transfer = async {
            // Keeps its result, because the loop comes back to it after a chunk is written.
            let mut source_closed = pin!(maybe_done(reader.closed()));
            let mut destination_closing = pin!(writer.closing().fuse());
            let mut left_over = None;
            loop {
                // A write fails only if the destination has failed or is closing, and that is
                // checked next.
                while let Some(Some(_)) = writes.next().now_or_never() {}

                // A destination may never have room, so both ends are watched while waiting for
                // it. The order of the checks decides which end is reported when both are over.
                let holds_chunk = left_over.is_some();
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
                    Some(End::SourceClosed) => match reader.read().await {
                        Ok(Some(chunk)) => {
                            left_over = Some(chunk);
                            continue;
                        }
                        Ok(None) => return End::SourceClosed,
                        Err(err) => return End::SourceErrored(err),
                    },
                    Some(end) => return end,
                }

                let chunk = match left_over.take() {
                    Some(chunk) => chunk,
                    None => {
                        let mut read = pin!(reader.read());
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
                writes.push(writer.write(chunk));
            }
        };

        let end = match &options.signal {
            // The signal is polled first, so one that has already fired stops the pipe before it
            // does any work. From here on it is not watched: a shutdown that has started runs to
            // its end.
            Some(signal) => match select(pin!(signal.aborted_future()), pin!(transfer)).await {
                Either::Left(_) => End::Signalled(signal.reason()),
                // It fired after it was polled here, and whatever ended the transfer in the same
                // poll may have been a reaction to it.
                Either::Right(_) if signal.aborted() => End::Signalled(signal.reason()),
                Either::Right((end, _)) => end,
            },
            None => transfer.await,
        };

        let has_writes = !writes.is_empty();
        let writes_settled = async {
            let mut outcome = Ok(());
            while let Some(result) = writes.next().await {
                outcome = outcome.and(result);
            }
            outcome
        };
        let cancel_source = |reason| async {
            if options.prevent_cancel {
                return Ok(());
            }
            reader.cancel(reason).await
        };
        let abort_destination = |reason| async {
            if options.prevent_abort {
                return Ok(());
            }
            writer.abort(reason).await
        };

        // Each arm is the spec's "shutdown with an action": if the action fails, that failure is
        // what the pipe reports.
        match end {
            End::SourceClosed => {
                let written = writes_settled.await;
                if options.prevent_close {
                    return written;
                }
                writer.close().await
            }
            End::SourceErrored(err) => {
                let _ = writes_settled.await;
                abort_destination(Some(err.clone())).await?;
                Err(err)
            }
            End::DestinationClosed => {
                let cancel = cancel_source(Some(StreamError::Closed));
                join(cancel, writes_settled).await.0?;
                Err(StreamError::Closed)
            }
            End::DestinationErrored(err) => {
                let cancel = cancel_source(Some(err.clone()));
                join(cancel, writes_settled).await.0?;
                Err(err)
            }
            End::Signalled(reason) => {
                // The signal acts only on an end that is still open. One that failed first, even
                // while the request was on its way to it, has nothing to add to the result.
                let aborted_with = reason.clone().unwrap_or(StreamError::Aborted);
                let abort = async {
                    if let Some(Err(_)) = writer.closing().now_or_never() {
                        // The pipe still waits for its writes, and one of them may end only on the
                        // sink's abort signal. The first poll sends the abort.
                        if has_writes {
                            let _ = abort_destination(reason.clone()).now_or_never();
                        }
                        return Ok(());
                    }
                    let result = abort_destination(reason.clone()).await;
                    match writer.closing().now_or_never() {
                        Some(Err(err)) if err != aborted_with => Ok(()),
                        _ => result,
                    }
                };
                let cancel = async {
                    let result = cancel_source(reason.clone()).await;
                    // A cancel that got there first has closed the source, whatever it returned.
                    match reader.closed().now_or_never() {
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

    /// Moves every chunk into `destination`, then closes it.
    ///
    /// If the source fails, the destination is aborted with the source's error. If the destination
    /// fails, or someone else starts to close it, the source is cancelled with that error, which is
    /// [`StreamError::Closed`] for a destination that is closing or closed. Either way the pipe
    /// returns the error. [`StreamPipeOptions`] can turn off each of these effects on the other end.
    ///
    /// The pipe returns only when the destination has settled every chunk it was given. With
    /// `prevent_close`, a chunk that could not be written is still reported as an error.
    pub async fn pipe_to<Sink>(
        self,
        destination: &WritableStream<T, Sink>,
        options: Option<StreamPipeOptions>,
    ) -> StreamResult<()>
    where
        Sink: WritableSink<T> + 'static,
    {
        self.pipe_to_inner(destination, options).await
    }
}

pub struct PipeBuilder<T, O, Source, S>
where
    T: MaybeSend + 'static,
    O: MaybeSend + 'static,
    S: StreamTypeMarker,
{
    source_stream: ReadableStream<T, Source, S, Unlocked>,
    transform: TransformStream<T, O>,
    options: Option<StreamPipeOptions>,
}

impl<T: MaybeSend + 'static, O: MaybeSend + 'static, Source, S> PipeBuilder<T, O, Source, S>
where
    Source: MaybeSend + 'static,
    S: StreamTypeMarker,
{
    pub fn new(
        source_stream: ReadableStream<T, Source, S, Unlocked>,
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
    pub fn prepare(
        self,
    ) -> (
        ReadableStream<O, TransformReadableSource<O>, DefaultStream, Unlocked>,
        impl Future<Output = StreamResult<()>>,
    ) {
        let (readable, writable) = self.transform.split();

        let pipe_future = async move { self.source_stream.pipe_to(&writable, self.options).await };

        (readable, pipe_future)
    }

    /// Spawn the pipeline with an owned spawner closure
    pub fn spawn<SpawnFn, R>(
        self,
        spawn_fn: SpawnFn,
    ) -> ReadableStream<O, TransformReadableSource<O>, DefaultStream, Unlocked>
    where
        SpawnFn: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (readable, pipe_future) = self.prepare();
        let fut = Box::pin(async move {
            let _ = pipe_future.await;
        });
        spawn_fn(fut);
        readable
    }

    /// Spawn the pipeline with a static function reference
    pub fn spawn_ref<SpawnFn, R>(
        self,
        spawn_fn: &'static SpawnFn,
    ) -> ReadableStream<O, TransformReadableSource<O>, DefaultStream, Unlocked>
    where
        SpawnFn: Fn(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (readable, pipe_future) = self.prepare();
        let fut = Box::pin(async move {
            let _ = pipe_future.await;
        });
        spawn_fn(fut);
        readable
    }
}

impl<T: MaybeSend + 'static, Source, S> ReadableStream<T, Source, S, Unlocked>
where
    Source: MaybeSend + 'static,
    S: StreamTypeMarker,
{
    pub fn pipe_through<O>(
        self,
        transform: TransformStream<T, O>,
        options: Option<StreamPipeOptions>,
    ) -> PipeBuilder<T, O, Source, S>
    where
        O: MaybeSend + 'static,
    {
        PipeBuilder::new(self, transform, options)
    }
}

#[derive(Default)]
pub struct StreamPipeOptions {
    pub prevent_close: bool,
    pub prevent_abort: bool,
    pub prevent_cancel: bool,
    /// Stops the pipe: the source is cancelled and the destination aborted, both with the signal's
    /// reason, and chunks still queued in the destination are rejected. The pipe then returns that
    /// reason, or [`StreamError::Aborted`] if there is none, even if an end has failed by the time it
    /// sees the signal. If the `cancel()` or `abort()` fails, it returns that error instead. Ignored
    /// once the pipe has begun to shut down because one of its ends closed or failed.
    pub signal: Option<AbortSignal>,
}
