use super::{
    DefaultStream, ReadableStream, StreamError, StreamTypeMarker, TransformReadableSource,
    TransformStream, WritableSink, WritableStream,
};
use crate::platform::MaybeSend;
use crate::streams::Unlocked;
use crate::streams::shared::{AbortSignal, StreamResult};
use futures::future::{Either, select};
use std::future::Future;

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

        let pipe_loop = async {
            use futures::FutureExt;
            loop {
                // Check writer state before pulling (detects backpressure and errors
                // from the *previous* iteration's fire-and-forget write, if they have
                // already propagated by the time we loop back).
                if let Err(write_err) = writer.ready().await {
                    // Spec shutdown-with-action: cancel the source; a rejected cancel
                    // takes precedence over the write error as the pipe's rejection
                    // (finalize(r)), otherwise reject with the original write error.
                    if !options.prevent_cancel {
                        if let Err(cancel_err) = reader.cancel(Some(write_err.to_string())).await {
                            return Err(cancel_err);
                        }
                    }
                    return Err(write_err);
                }

                // Race: wait for the next chunk vs. the writer reaching a final state.
                //
                // A fire-and-forget write that errors the sink propagates asynchronously.
                // If the source then blocks in pull(), writer.ready() at the top of the
                // next iteration will never be reached — the pipe deadlocks. Selecting
                // writer.closed() alongside reader.read() breaks that deadlock: when the
                // writer enters an errored state the closed arm fires immediately, we
                // cancel the source, and the pipe terminates cleanly.
                let read_result = {
                    let read_fut = reader.read().fuse();
                    let mut closed_fut = writer.closed().fuse();
                    futures::pin_mut!(read_fut);

                    futures::select! {
                        r = read_fut => r,
                        c = closed_fut => {
                            match c {
                                Err(write_err) => {
                                    // A prior write errored the stream while source blocked.
                                    // Shutdown-with-action: a rejected source.cancel() takes
                                    // precedence over the write error (spec finalize(r)).
                                    if !options.prevent_cancel {
                                        if let Err(cancel_err) =
                                            reader.cancel(Some(write_err.to_string())).await
                                        {
                                            return Err(cancel_err);
                                        }
                                    }
                                    return Err(write_err);
                                }
                                Ok(()) => {
                                    // The destination closed while the pipe was still
                                    // live (it started closed, or was closed by someone
                                    // else). Closing propagates backward: cancel the
                                    // source so it can release resources, and reject —
                                    // a chunk cannot be piped into a closed stream. If
                                    // the cancel itself fails, that failure is what
                                    // pipeTo rejects with.
                                    let reason =
                                        "cannot pipe to a closed writable stream".to_string();
                                    let mut result_err = StreamError::from(reason.clone());
                                    if !options.prevent_cancel {
                                        if let Err(cancel_err) =
                                            reader.cancel(Some(reason)).await
                                        {
                                            result_err = cancel_err;
                                        }
                                    }
                                    return Err(result_err);
                                }
                            }
                        }
                    }
                };

                match read_result {
                    Ok(Some(chunk)) => {
                        // Fire-and-forget: spec-faithful pipelined write.
                        let _ = writer.write(chunk);
                    }
                    Ok(None) => {
                        if !options.prevent_close {
                            writer.close().await?;
                        }
                        return Ok(());
                    }
                    Err(read_err) => {
                        if !options.prevent_abort {
                            if let Err(abort_err) = writer.abort(Some(read_err.to_string())).await {
                                return Err(abort_err);
                            }
                        }
                        return Err(read_err);
                    }
                }
            }
        };

        // Run with abort support if provided
        if let Some(signal) = options.signal {
            let abort_fut = signal.aborted_future();
            futures::pin_mut!(pipe_loop, abort_fut);
            // `select` polls the abort future first, so an already-fired signal
            // wins before the pipe does any work.
            match select(abort_fut, pipe_loop).await {
                Either::Right((result, _)) => result,
                Either::Left(((), _pipe_loop)) => {
                    // Spec shutdown-with-action: cancel the source and abort the
                    // destination with the signal's reason, then reject with the
                    // action's failure if one occurred — a sink.abort() rejection
                    // preferred over a source.cancel() one — otherwise with the
                    // abort reason itself.
                    let reason = signal.reason();
                    let mut action_error = None;
                    if !options.prevent_cancel {
                        if let Err(e) = reader.cancel(reason.clone()).await {
                            action_error = Some(e);
                        }
                    }
                    if !options.prevent_abort {
                        if let Err(e) = writer.abort(reason.clone()).await {
                            action_error = Some(e);
                        }
                    }
                    Err(action_error.unwrap_or(StreamError::Aborted(reason)))
                }
            }
        } else {
            pipe_loop.await
        }
    }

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
    pub signal: Option<AbortSignal>,
}
