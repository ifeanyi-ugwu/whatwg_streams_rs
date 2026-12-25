//! Transform streams: backpressure, and what each side learns when the other one ends.

mod support;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    CountQueuingStrategy, QueuingStrategy, ReadableStream, StreamError, StreamPipeOptions,
    StreamResult, TransformStream, TransformStreamDefaultController, Transformer,
};

type Controller = TransformStreamDefaultController<u32>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

/// `StreamError::Other` compares by identity, so an error made from a string is told by its text.
fn message<T: std::fmt::Debug>(result: StreamResult<T>) -> String {
    result.expect_err("expected an error").to_string()
}

/// Passes chunks through and records what the stream asked of it.
#[derive(Clone, Default)]
struct Identity {
    transformed: Arc<AtomicUsize>,
    cancelled_with: Arc<Mutex<Vec<Option<String>>>>,
}

impl Identity {
    fn transformed(&self) -> usize {
        self.transformed.load(SeqCst)
    }

    fn cancelled_with(&self) -> Vec<Option<String>> {
        self.cancelled_with.lock().unwrap().clone()
    }
}

impl Transformer<u32, u32> for Identity {
    async fn transform(&mut self, chunk: u32, controller: &mut Controller) -> StreamResult<()> {
        self.transformed.fetch_add(1, SeqCst);
        controller.enqueue(chunk)
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.cancelled_with
            .lock()
            .unwrap()
            .push(reason.map(|reason| reason.to_string()));
        Ok(())
    }
}

mod backpressure {
    use super::*;

    /// Each chunk is as large as its value.
    struct ByValue {
        high_water_mark: usize,
    }

    impl QueuingStrategy<u32> for ByValue {
        fn size(&self, chunk: &u32) -> usize {
            *chunk as usize
        }

        fn high_water_mark(&self) -> usize {
            self.high_water_mark
        }
    }

    /// Writes `chunk` five times and returns how many of them were transformed with nobody
    /// reading.
    async fn transformed_without_a_read(chunk: u32) -> usize {
        let transformer = Identity::default();
        let (_readable, writable) = TransformStream::builder(transformer.clone())
            .readable_strategy(ByValue {
                high_water_mark: 10,
            })
            .spawn(spawn)
            .split();
        let (_locked, writer) = writable.get_writer().unwrap();
        for _ in 0..5 {
            writer.enqueue(chunk).unwrap();
        }
        settle().await;
        transformer.transformed()
    }

    #[test]
    fn transform_backpressure_uses_strategy_size() {
        run(|| async {
            assert_eq!(
                transformed_without_a_read(10).await,
                1,
                "one chunk of size 10 fills a high-water mark of 10"
            );
            assert_eq!(
                transformed_without_a_read(4).await,
                3,
                "the third chunk of size 4 is the one that reaches 10"
            );
        });
    }

    #[test]
    fn a_read_releases_a_transform_stopped_by_size() {
        run(|| async {
            let transformer = Identity::default();
            let (readable, writable) = TransformStream::builder(transformer.clone())
                .readable_strategy(ByValue {
                    high_water_mark: 10,
                })
                .spawn(spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            writer.enqueue(25).unwrap();
            writer.enqueue(11).unwrap();
            settle().await;
            assert_eq!(transformer.transformed(), 1);

            assert_eq!(timeout(reader.read()).await, Ok(Some(25)));
            settle().await;
            assert_eq!(transformer.transformed(), 2);
            assert_eq!(timeout(reader.read()).await, Ok(Some(11)));
        });
    }

    #[test]
    fn controller_desired_size_uses_strategy_size() {
        struct Sizes(Arc<Mutex<Vec<Option<isize>>>>);
        impl Transformer<u32, u32> for Sizes {
            async fn transform(
                &mut self,
                chunk: u32,
                controller: &mut Controller,
            ) -> StreamResult<()> {
                let mut sizes = self.0.lock().unwrap();
                sizes.push(controller.desired_size());
                controller.enqueue(chunk)?;
                sizes.push(controller.desired_size());
                controller.terminate()?;
                Ok(())
            }
        }
        run(|| async {
            let sizes = Arc::new(Mutex::new(Vec::new()));
            let (_readable, writable) = TransformStream::builder(Sizes(sizes.clone()))
                .readable_strategy(ByValue {
                    high_water_mark: 10,
                })
                .spawn(spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            timeout(writer.write(25)).await.unwrap();
            assert_eq!(*sizes.lock().unwrap(), [Some(10), Some(-15)]);
        });
    }

    /// The transformer's `enqueue` and the readable side's `pull` race. A missed wake-up between
    /// them stops the stream. Each part gets a thread, because a tokio worker keeps the task it
    /// wakes for itself, and the two would then take turns.
    #[cfg(feature = "send")]
    #[test]
    fn no_chunk_is_stuck_when_both_sides_run_in_parallel() {
        use futures::executor::block_on;

        struct Thrice;
        impl Transformer<u32, u32> for Thrice {
            async fn transform(
                &mut self,
                chunk: u32,
                controller: &mut Controller,
            ) -> StreamResult<()> {
                for _ in 0..3 {
                    controller.enqueue(chunk)?;
                }
                Ok(())
            }
        }
        const CHUNKS: u32 = 200;

        fn on_its_own_thread(task: impl Future<Output = ()> + Send + 'static) {
            std::thread::spawn(|| block_on(task));
        }

        run(|| async {
            // A loaded machine hands over between threads so slowly that all the rounds would not
            // fit in the limit `run` sets. A stuck chunk fails its own `timeout` either way.
            let start = std::time::Instant::now();
            for round in 0..100 {
                if start.elapsed() > std::time::Duration::from_secs(10) {
                    break;
                }
                let (readable, writable) = TransformStream::builder(Thrice)
                    .readable_strategy(whatwg_streams::CountQueuingStrategy::new(round % 5))
                    .spawn_parts(on_its_own_thread, on_its_own_thread, on_its_own_thread)
                    .split();
                on_its_own_thread(async move {
                    let (_locked, writer) = writable.get_writer().unwrap();
                    for chunk in 0..CHUNKS {
                        writer.write(chunk).await.unwrap();
                    }
                    writer.close().await.unwrap();
                });
                let (_locked, reader) = readable.get_reader().unwrap();
                for chunk in 0..CHUNKS {
                    for _ in 0..3 {
                        assert_eq!(timeout(reader.read()).await, Ok(Some(chunk)));
                    }
                }
                assert_eq!(timeout(reader.read()).await, Ok(None));
            }
        });
    }
}

mod flush {
    use super::*;

    #[test]
    fn flush_controller_error_rejects_close() {
        struct BadTrailer;
        impl Transformer<u32, u32> for BadTrailer {
            async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
                Ok(())
            }

            async fn flush(&mut self, controller: &mut Controller) -> StreamResult<()> {
                controller.error("bad trailer".into())
            }
        }
        run(|| async {
            let (readable, writable) = TransformStream::builder(BadTrailer).spawn(spawn).split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            let expected = "bad trailer";
            assert_eq!(message(timeout(writer.close()).await), expected);
            assert_eq!(message(timeout(writer.closed()).await), expected);
            assert_eq!(message(timeout(reader.closed()).await), expected);
        });
    }

    /// Enqueues what it is given, terminates, then errors, and returns `Ok`.
    struct TerminatesThenErrors(Option<u32>);
    impl Transformer<u32, u32> for TerminatesThenErrors {
        async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
            Ok(())
        }

        async fn flush(&mut self, controller: &mut Controller) -> StreamResult<()> {
            if let Some(chunk) = self.0 {
                controller.enqueue(chunk)?;
            }
            controller.terminate()?;
            controller.error("too late".into())
        }
    }

    #[test]
    fn error_after_terminate_closed_the_readable_does_nothing() {
        run(|| async {
            let (readable, writable) = TransformStream::builder(TerminatesThenErrors(None))
                .spawn(spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            assert_eq!(timeout(writer.close()).await, Ok(()));
            assert_eq!(timeout(writer.closed()).await, Ok(()));
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    /// `terminate()` leaves a readable that still has chunks open until they are read.
    #[test]
    fn error_after_terminate_applies_while_chunks_are_queued() {
        run(|| async {
            let (readable, writable) = TransformStream::builder(TerminatesThenErrors(Some(1)))
                .spawn(spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            assert_eq!(message(timeout(writer.close()).await), "too late");
            assert_eq!(message(timeout(reader.read()).await), "too late");
        });
    }

    #[test]
    fn error_after_terminate_does_nothing_once_a_read_took_the_last_chunk() {
        run(|| async {
            let slot = Slot::default();
            let (readable, writable) = TransformStream::builder(LastChunk(slot.clone()))
                .spawn(spawn)
                .split();
            let (_locked, reader) = readable.get_reader().unwrap();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (read, closed) = timeout(async {
                futures::join!(reader.read(), async {
                    settle().await;
                    writer.close().await
                })
            })
            .await;
            assert_eq!(read, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(None));
            assert_eq!(closed, Ok(()));
            let controller = slot.lock().unwrap().take().unwrap();
            assert_eq!(controller.desired_size(), Some(0));
        });
    }

    type Slot = Arc<Mutex<Option<Controller>>>;

    /// Enqueues a chunk, terminates, then errors, all in `flush()`.
    struct LastChunk(Slot);
    impl Transformer<u32, u32> for LastChunk {
        async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
            Ok(())
        }

        async fn flush(&mut self, controller: &mut Controller) -> StreamResult<()> {
            *self.0.lock().unwrap() = Some(controller.clone());
            controller.enqueue(1)?;
            controller.terminate()?;
            controller.error("too late".into())
        }
    }
}

mod parked_write {
    use super::*;

    type Captured = Arc<Mutex<Option<Controller>>>;

    #[test]
    fn abort_rejects_write_parked_on_backpressure() {
        run(|| async {
            let transformer = Identity::default();
            let (readable, writable) = TransformStream::builder(transformer.clone())
                .spawn(spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            let parked = writer.write(1);
            settle().await;

            let reason = StreamError::from("stop");
            assert_eq!(timeout(writer.abort(Some(reason.clone()))).await, Ok(()));
            assert_eq!(timeout(parked).await, Err(reason.clone()));
            assert_eq!(transformer.transformed(), 0, "transform() ran after abort");
            assert_eq!(transformer.cancelled_with(), [Some("stop".to_string())]);
            assert_eq!(timeout(reader.read()).await, Err(reason));
        });
    }

    #[test]
    fn cancel_rejects_write_parked_on_backpressure() {
        run(|| async {
            let transformer = Identity::default();
            let (readable, writable) = TransformStream::builder(transformer.clone())
                .spawn(spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            let parked = writer.write(1);
            settle().await;

            let reason = Some("enough".to_string());
            assert_eq!(
                timeout(reader.cancel(reason.clone().map(Into::into))).await,
                Ok(())
            );
            let expected = "enough";
            assert_eq!(message(timeout(parked).await), expected);
            assert_eq!(message(timeout(writer.closed()).await), expected);
            assert_eq!(transformer.transformed(), 0, "transform() ran after cancel");
            assert_eq!(transformer.cancelled_with(), [reason]);
        });
    }

    #[test]
    fn controller_error_rejects_write_parked_on_backpressure() {
        struct Leaky {
            controller: Captured,
            transformed: Arc<AtomicUsize>,
        }
        impl Transformer<u32, u32> for Leaky {
            async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
                *self.controller.lock().unwrap() = Some(controller.clone());
                Ok(())
            }

            async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
                self.transformed.fetch_add(1, SeqCst);
                Ok(())
            }
        }
        run(|| async {
            let controller = Captured::default();
            let transformed = Arc::new(AtomicUsize::new(0));
            let (_readable, writable) = TransformStream::builder(Leaky {
                controller: controller.clone(),
                transformed: transformed.clone(),
            })
            .spawn(spawn)
            .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let parked = writer.write(1);
            settle().await;

            let controller = controller.lock().unwrap().clone().expect("start() has run");
            controller.error("upstream failed".into()).unwrap();
            let expected = "upstream failed";
            assert_eq!(message(timeout(parked).await), expected);
            assert_eq!(transformed.load(SeqCst), 0, "transform() ran after error");
        });
    }
}

mod dropped_side {
    use super::*;

    fn assert_dropped_writable(result: StreamResult<Option<u32>>) {
        assert_eq!(
            result,
            Err(StreamError::WritableDropped),
            "a dropped writable is not a clean end"
        );
    }

    #[test]
    fn dropped_writable_errors_readable() {
        run(|| async {
            for high_water_mark in [0, 4] {
                let (readable, writable) = TransformStream::builder(Identity::default())
                    .readable_strategy(CountQueuingStrategy::new(high_water_mark))
                    .spawn(spawn)
                    .split();
                let (_locked, reader) = readable.get_reader().unwrap();
                drop(writable);
                assert_dropped_writable(timeout(reader.closed()).await.map(|()| None));
                assert_dropped_writable(timeout(reader.read()).await);
            }
        });
    }

    #[test]
    fn dropped_writable_keeps_queued_chunks() {
        run(|| async {
            let (readable, writable) = TransformStream::builder(Identity::default())
                .readable_strategy(CountQueuingStrategy::new(4))
                .spawn(spawn)
                .split();
            let (_locked, reader) = readable.get_reader().unwrap();
            {
                let (_locked, writer) = writable.get_writer().unwrap();
                timeout(writer.write(1)).await.unwrap();
                timeout(writer.write(2)).await.unwrap();
            }
            drop(writable);
            settle().await;
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
            assert_dropped_writable(timeout(reader.read()).await);
        });
    }

    #[test]
    fn dropped_writable_after_terminate_is_a_clean_end() {
        struct First;
        impl Transformer<u32, u32> for First {
            async fn transform(
                &mut self,
                chunk: u32,
                controller: &mut Controller,
            ) -> StreamResult<()> {
                controller.enqueue(chunk)?;
                controller.terminate()
            }
        }
        run(|| async {
            let (readable, writable) = TransformStream::builder(First)
                .readable_strategy(CountQueuingStrategy::new(1))
                .spawn(spawn)
                .split();
            let (_locked, reader) = readable.get_reader().unwrap();
            {
                let (_locked, writer) = writable.get_writer().unwrap();
                timeout(writer.write(1)).await.unwrap();
            }
            drop(writable);
            settle().await;
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    #[test]
    fn pipe_through_prevent_close_does_not_hang() {
        run(|| async {
            for high_water_mark in [0, 4] {
                let transform = TransformStream::builder(Identity::default())
                    .readable_strategy(CountQueuingStrategy::new(high_water_mark))
                    .spawn(spawn);
                let options = StreamPipeOptions {
                    prevent_close: true,
                    ..Default::default()
                };
                let output = ReadableStream::from_vec(vec![1, 2])
                    .spawn(spawn)
                    .pipe_through(transform, Some(options))
                    .spawn(spawn);
                let (_locked, reader) = output.get_reader().unwrap();
                assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
                assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
                assert_dropped_writable(timeout(reader.read()).await);
            }
        });
    }

    #[test]
    fn dropped_readable_errors_writable() {
        run(|| async {
            let transformer = Identity::default();
            let (readable, writable) = TransformStream::builder(transformer.clone())
                .spawn(spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let parked = writer.write(1);
            settle().await;
            drop(readable);
            assert_eq!(timeout(writer.closed()).await, Err(StreamError::Canceled));
            assert_eq!(timeout(parked).await, Err(StreamError::Canceled));
            assert_eq!(timeout(writer.write(2)).await, Err(StreamError::Canceled));
            assert_eq!(transformer.transformed(), 0, "nobody is left to read");
        });
    }

    /// Dropping the readable must not end the transform task while the writable side still has
    /// something to ask of it.
    #[test]
    fn dropped_readable_lets_an_abort_reach_the_transformer() {
        struct Gated {
            inner: Identity,
            gate: Arc<Notify>,
        }
        impl Transformer<u32, u32> for Gated {
            async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
                self.gate.notified().await;
                Ok(())
            }

            async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
                self.inner.cancel(reason).await
            }
        }
        run(|| async {
            let inner = Identity::default();
            let gate = Arc::new(Notify::new());
            let (readable, writable) = TransformStream::builder(Gated {
                inner: inner.clone(),
                gate: gate.clone(),
            })
            .readable_strategy(CountQueuingStrategy::new(1))
            .spawn(spawn)
            .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let write = writer.write(1);
            settle().await;

            let reason = Some("stop".to_string());
            let (aborted, ()) = timeout(async {
                futures::join!(writer.abort(reason.clone().map(Into::into)), async {
                    settle().await;
                    drop(readable);
                    settle().await;
                    gate.notify_one();
                })
            })
            .await;
            assert_eq!(aborted, Ok(()));
            assert_eq!(timeout(write).await, Ok(()));
            assert_eq!(inner.cancelled_with(), [reason]);
        });
    }

    #[test]
    fn dropped_writable_errors_readable_at_the_largest_mark() {
        run(|| async {
            let (readable, writable) = TransformStream::builder(Identity::default())
                .readable_strategy(CountQueuingStrategy::new(usize::MAX))
                .spawn(spawn)
                .split();
            let (_locked, reader) = readable.get_reader().unwrap();
            drop(writable);
            assert_dropped_writable(timeout(reader.read()).await);
        });
    }

    #[test]
    fn dropped_writable_keeps_queued_chunks_of_size_zero() {
        struct Weightless;
        impl QueuingStrategy<u32> for Weightless {
            fn size(&self, _: &u32) -> usize {
                0
            }

            fn high_water_mark(&self) -> usize {
                1
            }
        }
        run(|| async {
            let (readable, writable) = TransformStream::builder(Identity::default())
                .readable_strategy(Weightless)
                .spawn(spawn)
                .split();
            let (_locked, reader) = readable.get_reader().unwrap();
            {
                let (_locked, writer) = writable.get_writer().unwrap();
                timeout(writer.write(1)).await.unwrap();
                timeout(writer.write(2)).await.unwrap();
            }
            drop(writable);
            settle().await;
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
            assert_dropped_writable(timeout(reader.read()).await);
        });
    }

    #[test]
    fn dropped_writable_keeps_the_chunk_of_an_abandoned_read() {
        run(|| async {
            let (readable, writable) = TransformStream::builder(Identity::default())
                .readable_strategy(CountQueuingStrategy::new(1))
                .spawn(spawn)
                .split();
            let (_locked, reader) = readable.get_reader().unwrap();
            {
                let (_locked, writer) = writable.get_writer().unwrap();
                timeout(writer.write(7)).await.unwrap();
            }
            drop(writable);
            settle().await;
            {
                let mut read = Box::pin(reader.read());
                assert!(futures::poll!(&mut read).is_pending());
                settle().await;
            }
            settle().await;
            assert_eq!(timeout(reader.ready()).await, Ok(()));
            assert_eq!(timeout(reader.read()).await, Ok(Some(7)));
            assert_dropped_writable(timeout(reader.read()).await);
        });
    }

    #[test]
    fn dropped_writable_settles_closed_once_drained() {
        struct Twice;
        impl Transformer<u32, u32> for Twice {
            async fn transform(
                &mut self,
                chunk: u32,
                controller: &mut Controller,
            ) -> StreamResult<()> {
                controller.enqueue(chunk)?;
                controller.enqueue(chunk)
            }
        }
        run(|| async {
            let (readable, writable) = TransformStream::builder(Twice).spawn(spawn).split();
            let (_locked, reader) = readable.get_reader().unwrap();
            {
                let (_locked, writer) = writable.get_writer().unwrap();
                writer.enqueue(7).unwrap();
            }
            drop(writable);
            assert_eq!(timeout(reader.read()).await, Ok(Some(7)));
            settle().await;
            assert_eq!(timeout(reader.read()).await, Ok(Some(7)));
            assert_dropped_writable(timeout(reader.closed()).await.map(|()| None));
        });
    }
}

/// `reader.cancel()` arriving while the transformer is busy with another call.
mod cancel_during_a_call {
    use super::*;

    /// Holds `transform()` and `flush()` at a gate, then enqueues and fails if that does.
    struct Gated {
        inner: Identity,
        gate: Arc<Notify>,
    }

    impl Transformer<u32, u32> for Gated {
        async fn transform(&mut self, chunk: u32, controller: &mut Controller) -> StreamResult<()> {
            self.gate.notified().await;
            controller.enqueue(chunk)
        }

        async fn flush(&mut self, _: &mut Controller) -> StreamResult<()> {
            self.gate.notified().await;
            Err("bad trailer".into())
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            self.inner.cancel(reason).await
        }
    }

    #[test]
    fn cancel_during_transform_reaches_the_transformer() {
        run(|| async {
            let inner = Identity::default();
            let gate = Arc::new(Notify::new());
            let (readable, writable) = TransformStream::builder(Gated {
                inner: inner.clone(),
                gate: gate.clone(),
            })
            .readable_strategy(CountQueuingStrategy::new(1))
            .spawn(spawn)
            .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            let write = writer.write(1);
            settle().await;

            let reason = Some("enough".to_string());
            let (cancelled, ()) = timeout(async {
                futures::join!(reader.cancel(reason.clone().map(Into::into)), async {
                    settle().await;
                    gate.notify_one();
                })
            })
            .await;
            assert_eq!(cancelled, Ok(()));
            assert_eq!(inner.cancelled_with(), [reason]);
            assert!(timeout(write).await.is_err(), "the chunk was not enqueued");
            assert_eq!(message(timeout(writer.closed()).await), "enough");
        });
    }

    #[test]
    fn cancel_during_a_failing_flush_reports_its_error() {
        run(|| async {
            let inner = Identity::default();
            let gate = Arc::new(Notify::new());
            let (readable, writable) = TransformStream::builder(Gated {
                inner: inner.clone(),
                gate: gate.clone(),
            })
            .spawn(spawn)
            .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            let (closed, cancelled, ()) = timeout(async {
                futures::join!(
                    writer.close(),
                    async {
                        settle().await;
                        reader.cancel(None).await
                    },
                    async {
                        settle().await;
                        settle().await;
                        gate.notify_one();
                    }
                )
            })
            .await;
            assert_eq!(message(closed), "bad trailer");
            assert_eq!(message(cancelled), "bad trailer");
            assert_eq!(inner.cancelled_with(), [], "flush() ran instead");
        });
    }

    #[cfg(feature = "send")]
    #[test]
    fn terminate_on_another_thread_does_not_hang_the_write() {
        /// Hands out its controller, then enqueues until that fails.
        struct Flood(std::sync::mpsc::Sender<Controller>);
        impl Transformer<u32, u32> for Flood {
            async fn transform(
                &mut self,
                chunk: u32,
                controller: &mut Controller,
            ) -> StreamResult<()> {
                self.0.send(controller.clone()).unwrap();
                loop {
                    controller.enqueue(chunk)?;
                }
            }
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for _ in 0..500 {
                let (controllers, received) = std::sync::mpsc::channel();
                let (_readable, writable) = TransformStream::builder(Flood(controllers))
                    .readable_strategy(CountQueuingStrategy::new(1))
                    .spawn_parts(spawn, spawn, spawn)
                    .split();
                let (_locked, writer) = writable.get_writer().unwrap();
                let write = writer.write(1);
                let terminated =
                    std::thread::spawn(move || received.recv().unwrap().terminate().unwrap());
                timeout(write).await.expect_err("the enqueue failed");
                terminated.join().unwrap();
            }
        });
    }

    /// Waits in `start()`, then fails there or enqueues.
    struct SlowStart {
        inner: Identity,
        gate: Arc<Notify>,
        fails: bool,
    }

    impl Transformer<u32, u32> for SlowStart {
        async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
            self.gate.notified().await;
            if self.fails {
                return Err("start failed".into());
            }
            controller.enqueue(0)
        }

        async fn transform(&mut self, chunk: u32, controller: &mut Controller) -> StreamResult<()> {
            self.inner.transform(chunk, controller).await
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            self.inner.cancel(reason).await
        }
    }

    #[test]
    fn cancel_during_a_failing_start_reaches_the_transformer() {
        run(|| async {
            for fails in [true, false] {
                let inner = Identity::default();
                let gate = Arc::new(Notify::new());
                let (readable, writable) = TransformStream::builder(SlowStart {
                    inner: inner.clone(),
                    gate: gate.clone(),
                    fails,
                })
                .spawn(spawn)
                .split();
                let (_locked, reader) = readable.get_reader().unwrap();
                let (_locked, writer) = writable.get_writer().unwrap();
                let reason = Some("stop".to_string());
                let (cancelled, ()) = timeout(async {
                    futures::join!(reader.cancel(reason.clone().map(Into::into)), async {
                        settle().await;
                        gate.notify_one();
                    })
                })
                .await;
                assert_eq!(inner.cancelled_with(), [reason], "start fails: {fails}");
                assert_eq!(cancelled, Ok(()));
                assert_eq!(message(timeout(writer.closed()).await), "stop");
            }
        });
    }

    #[test]
    fn abort_during_a_failing_start_reaches_the_transformer() {
        run(|| async {
            for with_a_write in [false, true] {
                let inner = Identity::default();
                let gate = Arc::new(Notify::new());
                let (readable, writable) = TransformStream::builder(SlowStart {
                    inner: inner.clone(),
                    gate: gate.clone(),
                    fails: true,
                })
                .spawn(spawn)
                .split();
                let (_locked, reader) = readable.get_reader().unwrap();
                let (_locked, writer) = writable.get_writer().unwrap();
                let write = with_a_write.then(|| writer.write(1));
                settle().await;
                let reason = Some("stop".to_string());
                let (aborted, ()) = timeout(async {
                    futures::join!(writer.abort(reason.clone().map(Into::into)), async {
                        settle().await;
                        gate.notify_one();
                    })
                })
                .await;
                assert_eq!(inner.cancelled_with(), [reason], "write: {with_a_write}");
                assert_eq!(message(aborted), "start failed");
                assert_eq!(message(timeout(reader.read()).await), "start failed");
                if let Some(write) = write {
                    timeout(write).await.expect_err("nothing transformed it");
                }
                assert_eq!(inner.transformed(), 0);
            }
        });
    }
}

mod task_end {
    use super::*;

    /// Awaits its gate, then panics.
    struct Panics(Arc<Notify>);
    impl Transformer<u32, u32> for Panics {
        async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
            self.0.notified().await;
            panic!("transformer panicked");
        }
    }

    #[test]
    fn waiters_get_task_dropped_when_the_transform_task_dies() {
        run(|| async {
            let gate = Arc::new(Notify::new());
            let (readable, writable) = TransformStream::builder(Panics(gate.clone()))
                .spawn_parts(spawn, spawn, spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            let (read, write, ()) = timeout(async {
                futures::join!(reader.read(), writer.write(1), async {
                    settle().await;
                    gate.notify_one();
                })
            })
            .await;
            assert_eq!(read, Err(StreamError::TaskDropped));
            assert_eq!(write, Err(StreamError::TaskDropped));
        });
    }

    #[test]
    fn cancel_gets_task_dropped_when_the_transformer_panics_in_it() {
        struct PanicsInCancel;
        impl Transformer<u32, u32> for PanicsInCancel {
            async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
                Ok(())
            }

            async fn cancel(&mut self, _: Option<StreamError>) -> StreamResult<()> {
                panic!("transformer panicked in cancel()");
            }
        }
        run(|| async {
            let (readable, writable) = TransformStream::builder(PanicsInCancel)
                .spawn_parts(spawn, spawn, spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            let dropped = Err(StreamError::TaskDropped);
            assert_eq!(timeout(reader.cancel(None)).await, dropped);
            assert_eq!(timeout(writer.closed()).await, dropped);
        });
    }

    #[test]
    fn waiters_get_task_dropped_when_the_transform_task_never_runs() {
        run(|| async {
            let (stream, readable_task, writable_task, transform_task) =
                TransformStream::builder(Identity::default()).prepare();
            spawn(readable_task);
            spawn(writable_task);
            drop(transform_task);
            let (readable, writable) = stream.split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let (_locked, reader) = readable.get_reader().unwrap();
            assert_eq!(
                timeout(writer.closed()).await,
                Err(StreamError::TaskDropped)
            );
            assert_eq!(
                timeout(reader.closed()).await,
                Err(StreamError::TaskDropped)
            );
        });
    }

    #[test]
    fn abort_after_a_failed_transform_reports_its_error() {
        struct Fails(Arc<Notify>);
        impl Transformer<u32, u32> for Fails {
            async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
                self.0.notified().await;
                Err("bad chunk".into())
            }
        }
        run(|| async {
            let gate = Arc::new(Notify::new());
            let (_readable, writable) = TransformStream::builder(Fails(gate.clone()))
                .readable_strategy(CountQueuingStrategy::new(1))
                .spawn(spawn)
                .split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let write = writer.write(1);
            settle().await;
            let (aborted, ()) = timeout(async {
                futures::join!(writer.abort(None), async {
                    settle().await;
                    gate.notify_one();
                })
            })
            .await;
            let expected = "bad chunk";
            assert_eq!(message(timeout(write).await), expected);
            assert_eq!(message(aborted), expected);
        });
    }

    #[test]
    fn writer_gets_task_dropped_when_the_readable_task_dies() {
        run(|| async {
            for polled in [false, true] {
                let (stream, readable_task, writable_task, transform_task) =
                    TransformStream::builder(Identity::default()).prepare();
                spawn(writable_task);
                spawn(transform_task);
                let (_readable, writable) = stream.split();
                let (_locked, writer) = writable.get_writer().unwrap();
                let write = writer.write(1);
                let mut readable_task = Box::pin(readable_task);
                if polled {
                    assert!(futures::poll!(&mut readable_task).is_pending());
                }
                settle().await;
                drop(readable_task);
                let dropped = Err(StreamError::TaskDropped);
                assert_eq!(timeout(writer.closed()).await, dropped, "polled: {polled}");
                assert_eq!(timeout(write).await, dropped);
            }
        });
    }

    #[test]
    fn writer_gets_canceled_when_the_readable_is_dropped_before_its_task_runs() {
        run(|| async {
            let (stream, readable_task, writable_task, transform_task) =
                TransformStream::builder(Identity::default()).prepare();
            let (readable, writable) = stream.split();
            drop(readable);
            spawn(readable_task);
            spawn(writable_task);
            spawn(transform_task);
            let (_locked, writer) = writable.get_writer().unwrap();
            assert_eq!(timeout(writer.closed()).await, Err(StreamError::Canceled));
        });
    }
}
