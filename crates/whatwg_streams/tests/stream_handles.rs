//! The one handle to each stream: its type, and what a pipe or a writer leaves in it.

mod support;

use std::sync::{Arc, Mutex};
use support::{run, spawn, timeout};
use tokio::sync::Semaphore;
use whatwg_streams::{
    CountQueuingStrategy, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamPipeOptions, StreamResult, TransformStream,
    TransformStreamDefaultController, Transformer, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

struct Once(u32);

impl ReadableSource<u32> for Once {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.enqueue(self.0)?;
        controller.close()
    }
}

struct Identity;

impl Transformer<u32, u32> for Identity {
    async fn transform(
        &mut self,
        chunk: u32,
        controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.enqueue(chunk)
    }
}

/// Keeps what it is given, and fails on one chunk.
#[derive(Clone, Default)]
struct Collect {
    chunks: Arc<Mutex<Vec<u32>>>,
    fail_on: Option<u32>,
}

impl Collect {
    fn seen(&self) -> Vec<u32> {
        self.chunks.lock().unwrap().clone()
    }
}

impl WritableSink<u32> for Collect {
    async fn write(
        &mut self,
        chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        if self.fail_on == Some(chunk) {
            return Err("disk full".into());
        }
        self.chunks.lock().unwrap().push(chunk);
        Ok(())
    }
}

struct Discard;

impl WritableSink<u32> for Discard {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Ok(())
    }
}

async fn read_all(stream: ReadableStream<u32>) -> Vec<u32> {
    let reader = stream.get_reader();
    let mut chunks = Vec::new();
    while let Some(chunk) = timeout(reader.read()).await.unwrap() {
        chunks.push(chunk);
    }
    chunks
}

#[test]
fn streams_from_different_sources_share_a_type() {
    run(|| async {
        let transform = TransformStream::builder(Identity).spawn(spawn);
        let (left, right) = ReadableStream::from_vec(vec![5])
            .spawn(spawn)
            .tee()
            .spawn(spawn);
        let sources = [
            ReadableStream::builder(Once(1)).spawn(spawn),
            ReadableStream::from_vec(vec![2]).spawn(spawn),
            ReadableStream::from_iterator(3..4).spawn(spawn),
            ReadableStream::from_iterator(4..5)
                .spawn(spawn)
                .pipe_through(transform, None)
                .spawn(spawn),
            left,
        ];
        let mut chunks = read_all(right).await;
        for source in sources {
            chunks.extend(read_all(source).await);
        }
        assert_eq!(chunks, [5, 1, 2, 3, 4, 5]);

        for destination in [
            WritableStream::builder(Collect::default()).spawn(spawn),
            WritableStream::builder(Discard).spawn(spawn),
        ] {
            timeout(destination.get_writer().write(1)).await.unwrap();
        }
    });
}

#[test]
fn prevent_cancel_returns_a_usable_source() {
    run(|| async {
        let mut source = ReadableStream::from_vec(vec![1, 2, 3]).spawn(spawn);
        let mut full = WritableStream::builder(Collect {
            fail_on: Some(1),
            ..Default::default()
        })
        .spawn(spawn);
        let options = StreamPipeOptions {
            prevent_cancel: true,
            ..Default::default()
        };
        let error = timeout(source.pipe_to(&mut full, Some(options)))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "disk full");

        let spare = Collect::default();
        let mut destination = WritableStream::builder(spare.clone()).spawn(spawn);
        timeout(source.pipe_to(&mut destination, None))
            .await
            .unwrap();
        assert_eq!(spare.seen(), [2, 3]);

        let writer = destination.get_writer();
        assert_eq!(timeout(writer.write(4)).await, Err(StreamError::Closed));
    });
}

/// Takes a chunk for each permit.
struct Gated(Arc<Semaphore>);

impl WritableSink<u32> for Gated {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.0.acquire().await.unwrap().forget();
        Ok(())
    }
}

#[test]
fn writer_desired_size_goes_negative() {
    run(|| async {
        let gate = Arc::new(Semaphore::new(0));
        let writer = WritableStream::builder(Gated(gate.clone()))
            .strategy(CountQueuingStrategy::new(1))
            .spawn(spawn)
            .get_writer();
        writer.enqueue(1).unwrap();
        writer.enqueue(2).unwrap();
        let last = writer.write(3);
        assert_eq!(writer.desired_size(), Some(-2));

        gate.add_permits(3);
        timeout(last).await.unwrap();
        assert_eq!(writer.desired_size(), Some(1));
    });
}

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

mod held_chunk {
    use super::*;
    use futures::poll;
    #[cfg(feature = "send")]
    use whatwg_streams::QueuingStrategy;
    use whatwg_streams::{ReadableByteSource, ReadableByteStreamController};

    impl ReadableByteSource for Once {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            controller.enqueue(vec![self.0 as u8])?;
            controller.close()
        }
    }

    /// Hands out its controller, and never gets a chunk because its queue has no room for one.
    #[derive(Clone, Default)]
    struct Full(Arc<Mutex<Option<WritableStreamDefaultController>>>);

    impl Full {
        fn stream<T: Send + 'static>(&self) -> WritableStream<T> {
            WritableStream::builder(self.clone())
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn)
        }

        fn fail(&self) {
            let controller = self.0.lock().unwrap().clone().unwrap();
            controller.error("disk full".into());
        }
    }

    impl<T: Send + 'static> WritableSink<T> for Full {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.0.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn write(
            &mut self,
            _chunk: T,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            unreachable!("the queue has no room")
        }
    }

    // A closed source holds a chunk only if an abandoned read gave it back. The pipe takes such a
    // chunk before the destination has room for it. The two kinds of stream have no type in common
    // that could name them here.
    macro_rules! check {
        ($source:expr, $chunk:expr) => {
            for fail in [false, true] {
                let reader = $source.get_reader();
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
                drop(read);
                timeout(reader.closed()).await.unwrap();

                let mut source = reader.release_lock();
                let sink = Full::default();
                let mut destination = sink.stream();
                let options = StreamPipeOptions {
                    prevent_cancel: true,
                    ..Default::default()
                };
                let mut pipe = Box::pin(source.pipe_to(&mut destination, Some(options)));
                for _ in 0..8 {
                    assert!(poll!(&mut pipe).is_pending());
                    settle().await;
                }
                if fail {
                    sink.fail();
                    let error = timeout(&mut pipe).await.unwrap_err();
                    assert_eq!(error.to_string(), "disk full");
                }
                drop(pipe);

                let reader = source.get_reader();
                let read = timeout(reader.read()).await;
                assert_eq!(read, Ok(Some($chunk)), "destination failed: {fail}");
                assert_eq!(timeout(reader.read()).await, Ok(None));
            }
        };
    }

    #[test]
    fn dropped_pipe_returns_its_held_chunk() {
        run(|| async {
            check!(ReadableStream::builder(Once(1)).spawn(spawn), 1);
        });
    }

    #[test]
    fn dropped_pipe_returns_its_held_bytes() {
        run(|| async {
            check!(
                ReadableStream::builder_bytes(Once(1)).spawn(spawn),
                "\x01".into()
            );
        });
    }

    /// Fails the stream while the first chunk is being measured, and returns once it has failed.
    #[cfg(feature = "send")]
    struct FailsMeanwhile {
        sink: Full,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(feature = "send")]
    impl QueuingStrategy<u32> for FailsMeanwhile {
        fn size(&self, _chunk: &u32) -> usize {
            use std::sync::atomic::Ordering::SeqCst;

            self.sink.fail();
            let start = std::time::Instant::now();
            while !self.dropped.load(SeqCst) && start.elapsed().as_secs() < 5 {
                std::thread::yield_now();
            }
            1
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    #[cfg(feature = "send")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refused_write_returns_the_chunk_to_the_source() {
        struct TellsOfDrop(Full, Arc<std::sync::atomic::AtomicBool>);

        impl Drop for TellsOfDrop {
            fn drop(&mut self) {
                self.1.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        impl WritableSink<u32> for TellsOfDrop {
            async fn start(
                &mut self,
                controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                WritableSink::<u32>::start(&mut self.0, controller).await
            }

            async fn write(
                &mut self,
                _chunk: u32,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                unreachable!("the write is refused")
            }
        }

        let sink = Full::default();
        let dropped = Arc::default();
        let mut destination =
            WritableStream::builder(TellsOfDrop(sink.clone(), Arc::clone(&dropped)))
                .strategy(FailsMeanwhile {
                    sink: sink.clone(),
                    dropped,
                })
                .spawn(spawn);
        timeout(async {
            while sink.0.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await;

        let mut source = ReadableStream::from_vec(vec![1, 2]).spawn(spawn);
        let options = StreamPipeOptions {
            prevent_cancel: true,
            ..Default::default()
        };
        let error = timeout(source.pipe_to(&mut destination, Some(options)))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "disk full");
        assert_eq!(read_all(source).await, [1, 2]);
    }
}

/// Gives one chunk, and then does what the function does.
struct OneThen<F>(bool, F);

impl<F> ReadableSource<u32> for OneThen<F>
where
    F: Fn(&ReadableStreamDefaultController<u32>) -> StreamResult<()> + Send + 'static,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        if !std::mem::replace(&mut self.0, true) {
            return controller.enqueue(1);
        }
        (self.1)(controller)
    }
}

/// Fails with the error if there is one, and closes if not, without a chunk.
struct Ends(Option<StreamError>);

impl ReadableSource<u32> for Ends {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        match self.0.take() {
            Some(error) => controller.error(error),
            None => controller.close(),
        }
    }
}

mod stuck_transform {
    use super::*;
    use futures::poll;
    use whatwg_streams::AbortController;

    /// Never finishes a chunk. The pointer tells whether it is still there.
    struct Stuck(#[allow(dead_code)] Arc<()>);

    impl Transformer<u32, u32> for Stuck {
        async fn transform(
            &mut self,
            _chunk: u32,
            _controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            std::future::pending().await
        }
    }

    fn stuck() -> (Arc<()>, TransformStream<u32, u32>) {
        let alive = Arc::new(());
        let transform = TransformStream::builder(Stuck(alive.clone()))
            .readable_strategy(CountQueuingStrategy::new(1))
            .spawn(spawn);
        (alive, transform)
    }

    /// Drops the output of a `pipe_through` while its transform is stuck, and returns what the pipe
    /// returned. The source does what `then` does after its first chunk.
    async fn drop_output(
        then: impl Fn(&ReadableStreamDefaultController<u32>) -> StreamResult<()> + Send + 'static,
        signal_first: bool,
    ) -> StreamResult<()> {
        let (alive, transform) = stuck();
        let controller = AbortController::new();
        let options = StreamPipeOptions {
            signal: Some(controller.signal()),
            ..Default::default()
        };
        let (output, pipe) = ReadableStream::builder(OneThen(false, then))
            .spawn(spawn)
            .pipe_through(transform, Some(options))
            .prepare();
        let pipe = spawn(pipe);
        settle().await;
        if signal_first {
            controller.abort(Some("enough".into()));
            settle().await;
        }
        assert!(!pipe.is_finished());

        drop(output);
        let result = timeout(pipe).await.unwrap();
        settle().await;
        assert_eq!(Arc::strong_count(&alive), 1, "the transformer is dropped");
        result
    }

    #[test]
    fn dropped_output_ends_a_pipe_with_a_stuck_transform() {
        run(|| async {
            let message = |result: StreamResult<()>| result.unwrap_err().to_string();

            let open = drop_output(|_| Ok(()), false).await;
            assert_eq!(open, Err(StreamError::Canceled));

            let closed = drop_output(|controller| controller.close(), false).await;
            assert_eq!(closed, Err(StreamError::Canceled));

            let failed = drop_output(|controller| controller.error("no disk".into()), false);
            assert_eq!(message(failed.await), "no disk");

            let signalled = drop_output(|_| Ok(()), true).await;
            assert_eq!(message(signalled), "enough");
        });
    }

    /// Nothing has been written here, so the pipe is past its writes and waits for its close or abort.
    #[test]
    fn dropped_output_ends_a_pipe_whose_transform_is_stuck_in_start() {
        struct StuckStart(#[allow(dead_code)] Arc<()>);

        impl Transformer<u32, u32> for StuckStart {
            async fn start(
                &mut self,
                _controller: &mut TransformStreamDefaultController<u32>,
            ) -> StreamResult<()> {
                std::future::pending().await
            }

            async fn transform(
                &mut self,
                _chunk: u32,
                _controller: &mut TransformStreamDefaultController<u32>,
            ) -> StreamResult<()> {
                unreachable!("start() never returns")
            }
        }

        run(|| async {
            for error in [None, Some("no disk".into())] {
                let alive = Arc::new(());
                let transform = TransformStream::builder(StuckStart(alive.clone())).spawn(spawn);
                let (output, pipe) = ReadableStream::builder(Ends(error.clone()))
                    .spawn(spawn)
                    .pipe_through(transform, None)
                    .prepare();
                let pipe = spawn(pipe);
                settle().await;
                assert!(!pipe.is_finished());

                drop(output);
                assert!(timeout(pipe).await.unwrap().is_err(), "source: {error:?}");
                settle().await;
                assert_eq!(Arc::strong_count(&alive), 1, "source: {error:?}");
            }
        });
    }

    /// The output is dropped at any moment of the pipe's life, a shutdown included.
    #[cfg(feature = "send")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropped_output_ends_a_pipe_with_a_stuck_transform_across_threads() {
        for round in 0..500 {
            let (alive, transform) = stuck();
            let controller = AbortController::new();
            let options = StreamPipeOptions {
                signal: Some(controller.signal()),
                ..Default::default()
            };
            let source = ReadableStream::builder(OneThen(
                false,
                move |controller: &ReadableStreamDefaultController<u32>| match round % 4 {
                    0 => controller.close(),
                    1 => controller.error("no disk".into()),
                    _ => Ok(()),
                },
            ))
            .spawn(spawn);
            let (output, pipe) = source.pipe_through(transform, Some(options)).prepare();
            let pipe = spawn(pipe);
            for _ in 0..round % 7 {
                tokio::task::yield_now().await;
            }
            let fire = spawn(async move {
                if round % 4 == 3 {
                    controller.abort(None);
                }
            });
            drop(output);

            let result = timeout(pipe).await.unwrap();
            assert!(result.is_err(), "round {round}");
            fire.await.unwrap();
            timeout(async {
                while Arc::strong_count(&alive) > 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
        }
    }

    /// The caller of `pipe_to` holds the destination, so the transform is still in use.
    #[test]
    fn a_plain_pipe_waits_for_a_stuck_transform() {
        run(|| async {
            let (alive, transform) = stuck();
            let (output, mut destination) = transform.split();
            let mut source = ReadableStream::from_vec(vec![1]).spawn(spawn);
            let mut pipe = Box::pin(source.pipe_to(&mut destination, None));
            for _ in 0..4 {
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
            }
            drop(output);
            for _ in 0..4 {
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
            }
            assert_eq!(Arc::strong_count(&alive), 2);

            drop(pipe);
            drop(destination);
            settle().await;
            assert_eq!(Arc::strong_count(&alive), 1);
        });
    }
}

mod late_signal {
    use super::*;
    use futures::poll;
    use whatwg_streams::AbortController;

    /// Ends a write only when it is told to abort.
    #[derive(Clone, Default)]
    struct UntilAborted(Arc<Mutex<Option<WritableStreamDefaultController>>>);

    impl UntilAborted {
        fn controller(&self) -> WritableStreamDefaultController {
            self.0.lock().unwrap().clone().expect("a write has started")
        }
    }

    impl WritableSink<u32> for UntilAborted {
        async fn write(
            &mut self,
            _chunk: u32,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.0.lock().unwrap() = Some(controller.clone());
            controller.abort_future().await;
            Ok(())
        }
    }

    /// Fails the destination while it is stuck on a write and fires the signal after that. Returns
    /// what the pipe returned and the reason the sink was given. The source does what `then` does
    /// after its first chunk.
    async fn fire_late(
        then: impl Fn(&ReadableStreamDefaultController<u32>) -> StreamResult<()> + Send + 'static,
    ) -> (String, String) {
        let mut source = ReadableStream::builder(OneThen(false, then)).spawn(spawn);
        let sink = UntilAborted::default();
        let mut destination = WritableStream::builder(sink.clone()).spawn(spawn);
        let controller = AbortController::new();
        let options = StreamPipeOptions {
            signal: Some(controller.signal()),
            ..Default::default()
        };
        let mut pipe = Box::pin(source.pipe_to(&mut destination, Some(options)));
        for _ in 0..4 {
            assert!(poll!(&mut pipe).is_pending());
            settle().await;
        }
        sink.controller().error("disk full".into());
        for _ in 0..4 {
            settle().await;
            assert!(poll!(&mut pipe).is_pending());
        }

        controller.abort(Some("enough".into()));
        let error = timeout(pipe).await.unwrap_err();
        let reason = sink.controller().abort_reason();
        (error.to_string(), reason.unwrap().to_string())
    }

    #[test]
    fn late_signal_ends_a_stuck_write() {
        run(|| async {
            let expected = |error: &str| (error.to_string(), "enough".to_string());

            assert_eq!(fire_late(|_| Ok(())).await, expected("disk full"));

            let closed = fire_late(|controller| controller.close()).await;
            assert_eq!(closed, expected("disk full"));

            let failed = fire_late(|controller| controller.error("no disk".into())).await;
            assert_eq!(failed, expected("no disk"));
        });
    }

    /// The pipe has written nothing of its own here, so all it waits for is its close.
    #[test]
    fn late_signal_ends_a_write_that_the_pipe_did_not_make() {
        run(|| async {
            for by_a_pipe in [false, true] {
                let sink = UntilAborted::default();
                let mut destination = WritableStream::builder(sink.clone()).spawn(spawn);
                if by_a_pipe {
                    let mut first = ReadableStream::builder(OneThen(
                        false,
                        |_: &ReadableStreamDefaultController<u32>| Ok(()),
                    ))
                    .spawn(spawn);
                    let mut pipe = Box::pin(first.pipe_to(&mut destination, None));
                    for _ in 0..4 {
                        assert!(poll!(&mut pipe).is_pending());
                        settle().await;
                    }
                } else {
                    let writer = destination.get_writer();
                    writer.enqueue(1).unwrap();
                    destination = writer.release_lock();
                    settle().await;
                }

                let mut source = ReadableStream::builder(Ends(None)).spawn(spawn);
                let controller = AbortController::new();
                let options = StreamPipeOptions {
                    signal: Some(controller.signal()),
                    ..Default::default()
                };
                let mut pipe = Box::pin(source.pipe_to(&mut destination, Some(options)));
                for _ in 0..4 {
                    assert!(poll!(&mut pipe).is_pending());
                    settle().await;
                }
                sink.controller().error("disk full".into());
                settle().await;
                assert!(poll!(&mut pipe).is_pending());

                controller.abort(Some("enough".into()));
                let error = timeout(pipe).await.unwrap_err();
                assert_eq!(error.to_string(), "disk full");
                let reason = sink.controller().abort_reason().unwrap();
                assert_eq!(reason.to_string(), "enough");
            }
        });
    }

    #[test]
    fn late_signal_with_prevent_abort_leaves_the_sink_alone() {
        run(|| async {
            let mut source = ReadableStream::from_vec(vec![1]).spawn(spawn);
            let sink = UntilAborted::default();
            let mut destination = WritableStream::builder(sink.clone()).spawn(spawn);
            let controller = AbortController::new();
            let options = StreamPipeOptions {
                prevent_abort: true,
                signal: Some(controller.signal()),
                ..Default::default()
            };
            let mut pipe = Box::pin(source.pipe_to(&mut destination, Some(options)));
            for _ in 0..4 {
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
            }
            sink.controller().error("disk full".into());
            settle().await;
            assert!(poll!(&mut pipe).is_pending());
            controller.abort(None);
            for _ in 0..4 {
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
            }
            assert!(!sink.controller().is_aborted());
        });
    }

    /// The failure, the signal and the pipe's own steps meet in a different order each time.
    #[cfg(feature = "send")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn late_signal_ends_a_stuck_write_across_threads() {
        for round in 0..500 {
            let sink = UntilAborted::default();
            let mut destination = WritableStream::builder(sink.clone()).spawn(spawn);
            let mut source = ReadableStream::builder(OneThen(
                false,
                move |controller: &ReadableStreamDefaultController<u32>| match round % 3 {
                    0 => Ok(()),
                    1 => controller.close(),
                    _ => controller.error("no disk".into()),
                },
            ))
            .spawn(spawn);
            let controller = AbortController::new();
            let options = StreamPipeOptions {
                signal: Some(controller.signal()),
                ..Default::default()
            };
            let pipe = spawn(async move { source.pipe_to(&mut destination, Some(options)).await });
            timeout(async {
                while sink.0.lock().unwrap().is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await;

            let failing = sink.controller();
            let fail = spawn(async move { failing.error("disk full".into()) });
            let fire = spawn(async move {
                for _ in 0..round % 5 {
                    tokio::task::yield_now().await;
                }
                controller.abort(Some("enough".into()));
            });
            let error = timeout(pipe).await.unwrap().unwrap_err().to_string();
            assert!(
                ["disk full", "no disk", "enough"].contains(&error.as_str()),
                "round {round}: {error}"
            );
            fail.await.unwrap();
            fire.await.unwrap();
        }
    }
}
