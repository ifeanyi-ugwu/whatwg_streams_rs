//! Transform streams whose transformer is stuck in a call, repeated `terminate()`, and a `close()` that
//! overlaps a `cancel()`.

mod support;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
};
use support::{run, spawn, timeout};
use tokio::{join, sync::Notify, task::yield_now};
use whatwg_streams::{
    CountQueuingStrategy, ReadableStream, StreamError, StreamResult, TransformStream,
    TransformStreamDefaultController, Transformer, WritableSink, WritableStream,
    WritableStreamDefaultController,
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

mod stuck_call {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Call {
        Start,
        Transform,
    }

    /// What happened to the transformer, in order.
    #[derive(Clone, Default)]
    struct Events(Arc<Mutex<Vec<String>>>);
    impl Events {
        fn record(&self, event: impl Into<String>) {
            self.0.lock().unwrap().push(event.into());
        }

        /// A copy, so that a failed assertion does not hold the lock.
        fn seen(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    /// Records the end of the call it was created in.
    struct InCall(Events);
    impl Drop for InCall {
        fn drop(&mut self) {
            self.0.record("call dropped");
        }
    }

    /// Never returns from `stuck_in`.
    struct Stuck {
        stuck_in: Call,
        events: Events,
    }

    impl Drop for Stuck {
        fn drop(&mut self) {
            self.events.record("transformer dropped");
        }
    }

    impl Stuck {
        async fn enter(&self, call: Call) {
            if call == self.stuck_in {
                let _in_call = InCall(self.events.clone());
                std::future::pending::<()>().await;
            }
        }
    }

    impl Transformer<u32, u32> for Stuck {
        async fn start(&mut self, _: &mut Controller) -> StreamResult<()> {
            self.enter(Call::Start).await;
            Ok(())
        }

        async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
            self.enter(Call::Transform).await;
            Ok(())
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            let reason = reason.map_or(String::new(), |reason| reason.to_string());
            self.events.record(format!("cancel({reason})"));
            Ok(())
        }
    }

    fn stuck_in(call: Call) -> (TransformStream<u32, u32>, Events) {
        let events = Events::default();
        let stream = TransformStream::builder(Stuck {
            stuck_in: call,
            events: events.clone(),
        })
        .readable_strategy(CountQueuingStrategy::new(1))
        .spawn(spawn);
        (stream, events)
    }

    fn cancel_drops_the_call(call: Call) {
        run(move || async move {
            let (stream, events) = stuck_in(call);
            let (readable, writable) = stream.split();
            let reader = readable.get_reader();
            let writer = writable.get_writer();
            let write = writer.write(1);
            settle().await;

            let cancelled = timeout(reader.cancel(Some("enough".into()))).await;
            assert_eq!(cancelled, Ok(()));
            settle().await;
            assert_eq!(
                events.seen(),
                ["call dropped", "cancel(enough)", "transformer dropped"]
            );
            assert_eq!(message(timeout(write).await), "enough");
            assert_eq!(message(timeout(writer.closed()).await), "enough");
        });
    }

    #[test]
    fn cancel_does_not_wait_for_a_stuck_transform() {
        cancel_drops_the_call(Call::Transform);
    }

    #[test]
    fn cancel_does_not_wait_for_a_stuck_start() {
        cancel_drops_the_call(Call::Start);
    }

    /// An `abort()` waits for the call, as in the spec, so a cancel that frees the call has to
    /// settle the abort too.
    #[test]
    fn cancel_releases_an_abort_that_waits_for_a_stuck_transform() {
        run(|| async {
            let (stream, events) = stuck_in(Call::Transform);
            let (readable, writable) = stream.split();
            let reader = readable.get_reader();
            let writer = writable.get_writer();
            let write = writer.write(1);
            settle().await;

            let mut abort = Box::pin(writer.abort(Some("stop".into())));
            assert!(futures::poll!(&mut abort).is_pending());
            settle().await;
            assert!(futures::poll!(&mut abort).is_pending());
            assert!(events.seen().is_empty(), "abort() interrupted it");

            assert_eq!(timeout(reader.cancel(Some("enough".into()))).await, Ok(()));
            assert_eq!(timeout(abort).await, Ok(()));
            assert!(timeout(write).await.is_err());
            settle().await;
            assert_eq!(
                events.seen(),
                ["call dropped", "cancel(enough)", "transformer dropped"]
            );
        });
    }

    #[test]
    fn dropping_both_sides_drops_a_stuck_transformer() {
        run(|| async {
            for call in [Call::Start, Call::Transform] {
                for with_a_write in [true, false] {
                    for writable_first in [true, false] {
                        let (stream, events) = stuck_in(call);
                        let (readable, writable) = stream.split();
                        let writer = writable.get_writer();
                        if with_a_write {
                            writer.enqueue(1).unwrap();
                        }
                        let writable = writer.release_lock();
                        settle().await;
                        if writable_first {
                            drop(writable);
                            settle().await;
                            drop(readable);
                        } else {
                            drop(readable);
                            settle().await;
                            drop(writable);
                        }
                        settle().await;
                        let mut expected = vec!["call dropped", "transformer dropped"];
                        if call == Call::Transform && !with_a_write {
                            expected.remove(0);
                        }
                        assert_eq!(
                            events.seen(),
                            expected,
                            "{call:?}, write: {with_a_write}, writable first: {writable_first}"
                        );
                    }
                }
            }
        });
    }

    #[test]
    fn dropping_one_side_leaves_a_stuck_call_alone() {
        run(|| async {
            for (call, with_a_write) in [
                (Call::Start, false),
                (Call::Start, true),
                (Call::Transform, true),
            ] {
                for keep_readable in [true, false] {
                    let (stream, events) = stuck_in(call);
                    let (readable, writable) = stream.split();
                    let writer = writable.get_writer();
                    if with_a_write {
                        writer.enqueue(1).unwrap();
                    }
                    let writable = writer.release_lock();
                    settle().await;
                    let _kept = if keep_readable {
                        drop(writable);
                        (Some(readable), None)
                    } else {
                        drop(readable);
                        (None, Some(writable))
                    };
                    settle().await;
                    assert_eq!(
                        events.seen(),
                        [] as [&str; 0],
                        "{call:?}, write: {with_a_write}, readable kept: {keep_readable}"
                    );
                }
            }
        });
    }

    /// The writable side fails when the readable side is dropped, and an `abort()` of a failed
    /// stream does not reach its sink.
    #[test]
    fn an_abort_after_the_readable_was_dropped_does_not_reach_the_transformer() {
        run(|| async {
            let (stream, events) = stuck_in(Call::Transform);
            let (readable, writable) = stream.split();
            let writer = writable.get_writer();
            writer.enqueue(1).unwrap();
            settle().await;
            drop(readable);
            settle().await;
            let mut abort = Box::pin(writer.abort(Some("stop".into())));
            let _ = futures::poll!(&mut abort);
            settle().await;
            drop(abort);
            drop(writer);
            settle().await;
            assert_eq!(events.seen(), ["call dropped", "transformer dropped"]);
        });
    }

    /// The writable side has not started while the transformer has not, so the close is still
    /// queued when the abort comes.
    #[test]
    fn an_abort_beats_a_close_requested_during_start() {
        run(|| async {
            let (stream, events) = stuck_in(Call::Start);
            let (readable, writable) = stream.split();
            let writer = writable.get_writer();
            let mut close = Box::pin(writer.close());
            assert!(futures::poll!(&mut close).is_pending());
            settle().await;
            let mut abort = Box::pin(writer.abort(Some("stop".into())));
            assert!(futures::poll!(&mut abort).is_pending());
            settle().await;
            drop((close, abort));
            drop(readable);
            drop(writer);
            settle().await;
            assert_eq!(
                events.seen(),
                ["call dropped", "cancel(stop)", "transformer dropped"]
            );
        });
    }

    #[test]
    fn an_abandoned_write_reports_the_error_the_transformer_raised() {
        struct ErrorsThenHangs;
        impl Transformer<u32, u32> for ErrorsThenHangs {
            async fn transform(&mut self, _: u32, controller: &mut Controller) -> StreamResult<()> {
                controller.error("bad chunk".into());
                std::future::pending().await
            }
        }
        run(|| async {
            let (readable, writable) = TransformStream::builder(ErrorsThenHangs)
                .readable_strategy(CountQueuingStrategy::new(1))
                .spawn(spawn)
                .split();
            let writer = writable.get_writer();
            let write = writer.write(1);
            settle().await;
            drop(readable);
            drop(writer);
            assert_eq!(message(timeout(write).await), "bad chunk");
        });
    }

    /// The writable side still owes the transformer an `abort()` that was requested before the
    /// handles went.
    #[test]
    fn dropping_both_sides_still_delivers_a_requested_abort() {
        run(|| async {
            for call in [Call::Start, Call::Transform] {
                let (stream, events) = stuck_in(call);
                let (readable, writable) = stream.split();
                let writer = writable.get_writer();
                writer.enqueue(1).unwrap();
                settle().await;
                let mut abort = Box::pin(writer.abort(Some("stop".into())));
                assert!(futures::poll!(&mut abort).is_pending());
                drop(abort);
                drop(readable);
                drop(writer);
                settle().await;
                assert_eq!(
                    events.seen(),
                    ["call dropped", "cancel(stop)", "transformer dropped"],
                    "{call:?}"
                );
            }
        });
    }

    /// The transform task learns of the last writable handle from the writable side's task, which
    /// can run while that handle is still being dropped.
    #[cfg(feature = "send")]
    #[test]
    fn dropping_both_sides_in_parallel_drops_a_stuck_transformer() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let start = std::time::Instant::now();
            for round in 0..5000 {
                if start.elapsed() > std::time::Duration::from_secs(5) {
                    break;
                }
                let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
                let (readable, writable) = TransformStream::builder(Signals(entered_tx))
                    .readable_strategy(CountQueuingStrategy::new(1))
                    .spawn_parts(spawn, spawn, spawn)
                    .split();
                let writer = writable.get_writer();
                writer.enqueue(1).unwrap();
                assert_eq!(timeout(entered.recv()).await, Some(()));

                let barrier = Arc::new(std::sync::Barrier::new(2));
                let dropper = {
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        drop(writer);
                    })
                };
                // The transform task has to be waiting for the writable side already.
                drop(readable);
                tokio::task::yield_now().await;
                barrier.wait();
                assert_eq!(
                    timeout(entered.recv()).await,
                    None,
                    "transformer still alive in round {round}"
                );
                dropper.join().unwrap();
            }
        });

        /// Reports that it is stuck. The channel closes when it drops.
        struct Signals(tokio::sync::mpsc::UnboundedSender<()>);
        impl Transformer<u32, u32> for Signals {
            async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
                self.0.send(()).unwrap();
                std::future::pending().await
            }
        }
    }

    /// The failure travels up a `pipe_through` as a cancel, past the stuck call, to the source.
    #[test]
    fn a_failed_destination_ends_a_pipeline_with_a_stuck_transform() {
        type Captured = Arc<Mutex<Option<WritableStreamDefaultController>>>;

        /// Hands out its controller, through which the test errors the stream.
        struct Fails(Captured);
        impl WritableSink<u32> for Fails {
            async fn start(
                &mut self,
                controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                *self.0.lock().unwrap() = Some(controller.clone());
                Ok(())
            }

            async fn write(
                &mut self,
                _: u32,
                _: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Ok(())
            }
        }
        run(|| async {
            let (transform, events) = stuck_in(Call::Transform);
            let (mut output, upstream) = ReadableStream::from_vec(vec![1, 2, 3])
                .spawn(spawn)
                .pipe_through(transform, None)
                .prepare();
            let upstream = spawn(upstream);
            let sink = Captured::default();
            let mut destination = WritableStream::builder(Fails(sink.clone())).spawn(spawn);

            let (piped, ()) = timeout(async {
                futures::join!(output.pipe_to(&mut destination, None), async {
                    settle().await;
                    let controller = sink.lock().unwrap().clone().expect("start() has run");
                    controller.error("disk full".into());
                })
            })
            .await;
            assert_eq!(message(piped), "disk full");
            assert_eq!(message(timeout(upstream).await.unwrap()), "disk full");
            settle().await;
            assert_eq!(
                events.seen(),
                ["call dropped", "cancel(disk full)", "transformer dropped"]
            );
        });
    }
}

/// A write that finds room is in the transformer's hands, whatever happens to the stream next.
mod started_write {
    use super::*;

    #[derive(Clone, Default)]
    struct Records {
        transformed: Arc<Mutex<Vec<u32>>>,
        controller: Arc<Mutex<Option<Controller>>>,
    }

    impl Transformer<u32, u32> for Records {
        async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
            *self.controller.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn transform(&mut self, chunk: u32, _: &mut Controller) -> StreamResult<()> {
            self.transformed.lock().unwrap().push(chunk);
            Ok(())
        }
    }

    /// The room comes from a waiting read or from the queue.
    fn write_then(fail: impl Fn(&Controller) -> bool + Copy + Send + 'static) {
        run(move || async move {
            for high_water_mark in [0, 1] {
                let transformer = Records::default();
                let (readable, writable) = TransformStream::builder(transformer.clone())
                    .readable_strategy(CountQueuingStrategy::new(high_water_mark))
                    .spawn(spawn)
                    .split();
                let reader = readable.get_reader();
                let writer = writable.get_writer();
                let mut read = Box::pin(reader.read());
                assert!(futures::poll!(&mut read).is_pending());
                settle().await;

                let write = writer.write(1);
                let controller = transformer.controller.lock().unwrap().clone().unwrap();
                if !fail(&controller) {
                    assert_eq!(timeout(writer.abort(None)).await, Ok(()));
                }
                assert_eq!(timeout(write).await, Ok(()), "mark: {high_water_mark}");
                let transformed = transformer.transformed.lock().unwrap().clone();
                assert_eq!(transformed, [1], "mark: {high_water_mark}");
                assert!(timeout(read).await.is_err());
            }
        });
    }

    #[test]
    fn an_abort_does_not_overtake_it() {
        write_then(|_| false);
    }

    #[test]
    fn a_controller_error_does_not_overtake_it() {
        write_then(|controller| {
            controller.error("too late".into());
            true
        });
    }
}

mod terminate {
    use super::*;

    /// Terminates twice in `transform()`.
    struct Twice {
        enqueue_first: bool,
    }
    impl Transformer<u32, u32> for Twice {
        async fn transform(&mut self, chunk: u32, controller: &mut Controller) -> StreamResult<()> {
            if self.enqueue_first {
                controller.enqueue(chunk)?;
            }
            controller.terminate();
            controller.terminate();
            Ok(())
        }
    }

    #[test]
    fn a_second_terminate_does_nothing() {
        run(|| async {
            for enqueue_first in [false, true] {
                let (readable, writable) = TransformStream::builder(Twice { enqueue_first })
                    .readable_strategy(CountQueuingStrategy::new(1))
                    .spawn(spawn)
                    .split();
                let reader = readable.get_reader();
                let writer = writable.get_writer();
                assert_eq!(timeout(writer.write(1)).await, Ok(()));
                if enqueue_first {
                    assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
                }
                assert_eq!(timeout(reader.read()).await, Ok(None));
                assert_eq!(timeout(writer.closed()).await, Err(StreamError::Terminated));
            }
        });
    }

    #[test]
    fn terminate_after_error_keeps_the_error() {
        struct ErrorsFirst;
        impl Transformer<u32, u32> for ErrorsFirst {
            async fn transform(&mut self, _: u32, controller: &mut Controller) -> StreamResult<()> {
                controller.error("bad chunk".into());
                controller.terminate();
                Ok(())
            }
        }
        run(|| async {
            let (readable, writable) = TransformStream::builder(ErrorsFirst)
                .readable_strategy(CountQueuingStrategy::new(1))
                .spawn(spawn)
                .split();
            let reader = readable.get_reader();
            let writer = writable.get_writer();
            assert_eq!(timeout(writer.write(1)).await, Ok(()));
            assert_eq!(message(timeout(writer.closed()).await), "bad chunk");
            assert_eq!(message(timeout(reader.read()).await), "bad chunk");
        });
    }

    /// Terminates in `cancel()`, and then may error the controller too.
    #[derive(Clone, Default)]
    struct InCancel {
        then_errors: bool,
        controller: Arc<Mutex<Option<Controller>>>,
        terminated: Arc<AtomicBool>,
    }
    impl Transformer<u32, u32> for InCancel {
        async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
            *self.controller.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
            std::future::pending().await
        }

        async fn cancel(&mut self, _: Option<StreamError>) -> StreamResult<()> {
            let controller = self.controller.lock().unwrap().clone().unwrap();
            controller.terminate();
            if self.then_errors {
                controller.error("too late".into());
            }
            self.terminated.store(true, SeqCst);
            Ok(())
        }
    }

    fn cancel_and_terminate(with_a_write: bool, then_errors: bool) {
        run(move || async move {
            let transformer = InCancel {
                then_errors,
                ..Default::default()
            };
            let (readable, writable) = TransformStream::builder(transformer.clone())
                .readable_strategy(CountQueuingStrategy::new(1))
                .spawn(spawn)
                .split();
            let reader = readable.get_reader();
            let writer = writable.get_writer();
            let write = with_a_write.then(|| writer.write(1));
            settle().await;
            let cancelled = timeout(reader.cancel(Some("enough".into()))).await;
            assert!(transformer.terminated.load(SeqCst), "terminate() failed");
            assert_eq!(cancelled, Err(StreamError::Terminated));
            assert_eq!(timeout(writer.closed()).await, Err(StreamError::Terminated));
            if let Some(write) = write {
                assert_eq!(timeout(write).await, Err(StreamError::Terminated));
            }
        });
    }

    /// A cancelled readable side is closed already, and the writable side still has to fail.
    #[test]
    fn terminate_during_cancel_errors_the_writable() {
        cancel_and_terminate(false, false);
    }

    #[test]
    fn terminate_during_cancel_rejects_it_during_a_write_too() {
        cancel_and_terminate(true, false);
    }

    /// The cancel returns the first error, which is the one the writable side fails with.
    #[test]
    fn an_error_after_terminate_during_cancel_changes_nothing() {
        cancel_and_terminate(false, true);
        cancel_and_terminate(true, true);
    }
}

mod overlapping_ends {
    use super::*;

    /// Stays in `cancel()` until it is let go, and fails there if told to.
    struct SlowCancel {
        started: Arc<Notify>,
        let_go: Arc<Notify>,
        fails: bool,
    }

    impl Transformer<u32, u32> for SlowCancel {
        async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
            Ok(())
        }

        async fn cancel(&mut self, _: Option<StreamError>) -> StreamResult<()> {
            self.started.notify_one();
            self.let_go.notified().await;
            if self.fails {
                Err("cleanup failed".into())
            } else {
                Ok(())
            }
        }
    }

    /// Calls `end` with the writable side while the transformer is in `cancel()`, and lets it go once
    /// `end` has nothing else to wait for. Returns the results of the cancel and of `end`.
    async fn during_cancel<R>(
        fails: bool,
        end: impl AsyncFnOnce(WritableStream<u32>) -> R,
    ) -> (StreamResult<()>, R) {
        let (started, let_go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (readable, writable) = TransformStream::builder(SlowCancel {
            started: started.clone(),
            let_go: let_go.clone(),
            fails,
        })
        .spawn(spawn)
        .split();
        let reader = readable.get_reader();
        // Before start() is over, a close would not reach the sink, and would fail as in the spec.
        settle().await;

        let end = async {
            started.notified().await;
            let let_go = async {
                settle().await;
                let_go.notify_one();
            };
            join!(end(writable), let_go).0
        };
        timeout(async { join!(reader.cancel(Some("stop".into())), end) }).await
    }

    async fn close(writable: WritableStream<u32>) -> [StreamResult<()>; 2] {
        let writer = writable.get_writer();
        [writer.close().await, writer.closed().await]
    }

    #[test]
    fn a_close_during_a_cancel_succeeds_with_it() {
        run(|| async {
            let (cancelled, closed) = during_cancel(false, close).await;
            assert_eq!(cancelled, Ok(()));
            assert_eq!(closed, [Ok(()), Ok(())]);
        });
    }

    #[test]
    fn a_close_during_a_cancel_fails_with_it() {
        run(|| async {
            let (cancelled, closed) = during_cancel(true, close).await;
            assert_eq!(message(cancelled), "cleanup failed");
            assert_eq!(closed.map(message), ["cleanup failed"; 2]);
        });
    }

    #[test]
    fn a_pipe_that_closes_during_a_cancel_succeeds() {
        run(|| async {
            let (cancelled, piped) = during_cancel(false, async |mut writable| {
                let mut source = ReadableStream::from_vec(Vec::new()).spawn(spawn);
                source.pipe_to(&mut writable, None).await
            })
            .await;
            assert_eq!(cancelled, Ok(()));
            assert_eq!(piped, Ok(()));
        });
    }
}

/// A `size()` that panics on the readable side fails both sides, as a `size()` that throws does.
#[test]
fn a_panic_in_the_readable_size_fails_a_write_that_waits() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::OnceLock;
    use whatwg_streams::{
        QueuingStrategy, TransformStream, TransformStreamDefaultController, Transformer,
    };

    #[derive(Clone, Default)]
    struct Kept(Arc<OnceLock<TransformStreamDefaultController<u32>>>);

    impl Transformer<u32, u32> for Kept {
        async fn start(
            &mut self,
            controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            let _ = self.0.set(controller.clone());
            Ok(())
        }

        async fn transform(
            &mut self,
            _chunk: u32,
            _controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    struct PanicsOnTwo;

    impl QueuingStrategy<u32> for PanicsOnTwo {
        fn size(&self, chunk: &u32) -> usize {
            assert_ne!(*chunk, 2, "no size");
            1
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    run(|| async {
        let kept = Kept::default();
        let (readable, writable) = TransformStream::builder(kept.clone())
            .readable_strategy(PanicsOnTwo)
            .spawn(spawn)
            .split();
        let reader = readable.get_reader();
        let writer = writable.get_writer();
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        let controller = kept.0.get().expect("start() has run");
        controller.enqueue(1).unwrap();
        let write = writer.write(9);
        let enqueue = AssertUnwindSafe(|| controller.enqueue(2));
        assert!(catch_unwind(enqueue).is_err());

        let error = timeout(reader.read()).await.unwrap_err();
        assert_eq!(error.to_string(), "the queuing strategy's size() panicked");
        assert_eq!(timeout(write).await, Err(error.clone()));
        assert_eq!(timeout(writer.closed()).await, Err(error));
    });
}

mod the_task_dies_under_a_call {
    use super::*;
    use whatwg_streams::{
        QueuingStrategy, TransformStream, TransformStreamDefaultController, Transformer,
    };

    struct Enqueues;

    impl Transformer<u32, u32> for Enqueues {
        async fn transform(
            &mut self,
            chunk: u32,
            controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            if chunk == 0 {
                controller.error("boom".into());
                panic!("the transformer panics")
            }
            controller.enqueue(chunk)
        }

        async fn flush(
            &mut self,
            controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            controller.enqueue(2)
        }
    }

    struct PanicsOnTwo;

    impl QueuingStrategy<u32> for PanicsOnTwo {
        fn size(&self, chunk: &u32) -> usize {
            assert_ne!(*chunk, 2, "no size");
            1
        }

        fn high_water_mark(&self) -> usize {
            8
        }
    }

    /// One task for the whole transform, or one for each of its parts.
    fn start(joined: bool) -> (ReadableStream<u32>, WritableStream<u32>) {
        let builder = TransformStream::builder(Enqueues).readable_strategy(PanicsOnTwo);
        let transform = if joined {
            builder.spawn(spawn)
        } else {
            builder.spawn_parts(spawn, spawn, spawn)
        };
        transform.split()
    }

    /// What a write of `chunk`, a write behind it and the close got, and then `closed()`.
    async fn write_two_and_close(
        joined: bool,
        chunk: u32,
    ) -> ([StreamResult<()>; 3], StreamResult<()>) {
        let (_readable, writable) = start(joined);
        let writer = writable.get_writer();
        let (first, second, close) = (writer.write(chunk), writer.write(3), writer.close());
        let calls = timeout(async { [first.await, second.await, close.await] }).await;
        (calls, timeout(writer.closed()).await)
    }

    #[test]
    fn every_waiting_call_gets_the_error_of_the_size_that_panicked() {
        run(|| async {
            for joined in [true, false] {
                let (calls, closed) = write_two_and_close(joined, 2).await;
                let error = closed.expect_err("the stream has failed").to_string();
                assert_ne!(error, StreamError::TaskDropped.to_string());
                for call in calls {
                    assert_eq!(
                        call.map_err(|e| e.to_string()),
                        Err(error.clone()),
                        "{joined}"
                    );
                }
            }
        });
    }

    #[test]
    fn every_waiting_call_gets_the_error_the_transformer_raised_before_it_panicked() {
        run(|| async {
            for joined in [true, false] {
                let (calls, closed) = write_two_and_close(joined, 0).await;
                for call in calls.into_iter().chain([closed]) {
                    assert_eq!(message(call), "boom", "{joined}");
                }
            }
        });
    }

    #[test]
    fn a_close_gets_the_error_of_a_size_that_panicked_in_flush() {
        run(|| async {
            for joined in [true, false] {
                let (_readable, writable) = start(joined);
                let writer = writable.get_writer();
                let close = timeout(writer.close()).await;
                let closed = timeout(writer.closed()).await;
                let error = closed.expect_err("the stream has failed").to_string();
                assert_ne!(error, StreamError::TaskDropped.to_string());
                assert_eq!(close.map_err(|e| e.to_string()), Err(error), "{joined}");
            }
        });
    }

    /// Says it is in `transform()`, and panics there once released.
    struct PanicsWhenReleased {
        entered: Arc<AtomicBool>,
        release: Arc<Notify>,
    }

    impl Transformer<u32, u32> for PanicsWhenReleased {
        async fn transform(
            &mut self,
            _chunk: u32,
            _controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            self.entered.store(true, SeqCst);
            self.release.notified().await;
            panic!("the transformer panics")
        }
    }

    #[test]
    fn a_running_write_gets_the_reason_of_the_abort_that_came_before_the_panic() {
        run(|| async {
            for joined in [true, false] {
                let entered = Arc::new(AtomicBool::new(false));
                let release = Arc::new(Notify::new());
                let transformer = PanicsWhenReleased {
                    entered: entered.clone(),
                    release: release.clone(),
                };
                // Room on the readable side, so that transform() runs with no read.
                let builder = TransformStream::builder(transformer)
                    .readable_strategy(CountQueuingStrategy::new(1));
                let transform = if joined {
                    builder.spawn(spawn)
                } else {
                    builder.spawn_parts(spawn, spawn, spawn)
                };
                let (_readable, writable) = transform.split();
                let writer = writable.get_writer();
                let write = writer.write(1);
                settle().await;
                assert!(entered.load(SeqCst), "{joined}");
                let abort = writer.abort(Some("enough".into()));
                settle().await;

                release.notify_one();

                let (write, abort) = timeout(async { join!(write, abort) }).await;
                assert_eq!(message(write), "enough", "{joined}");
                assert_eq!(abort, Err(StreamError::TaskDropped), "{joined}");
            }
        });
    }
}

/// The writable side of a transform whose strategy panics, which the standard fails without a word
/// to the readable side.
mod writable_size_panic {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use tokio::sync::Semaphore;
    use whatwg_streams::{
        QueuingStrategy, ReadableStreamDefaultReader, WritableStreamDefaultWriter,
    };

    const POISON: u32 = 0;

    struct PanicsOnPoison;

    impl QueuingStrategy<u32> for PanicsOnPoison {
        fn size(&self, chunk: &u32) -> usize {
            assert_ne!(*chunk, POISON, "no size");
            1
        }

        fn high_water_mark(&self) -> usize {
            8
        }
    }

    /// Enqueues each chunk once a permit lets it, and records the calls to `cancel()`.
    struct Gated {
        transform: Arc<Semaphore>,
        flush: Arc<Semaphore>,
        cancels: Arc<Mutex<u32>>,
        terminates: bool,
    }

    impl Transformer<u32, u32> for Gated {
        async fn transform(
            &mut self,
            chunk: u32,
            controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            self.transform
                .acquire()
                .await
                .expect("never closed")
                .forget();
            controller.enqueue(chunk)?;
            if self.terminates {
                controller.terminate();
            }
            Ok(())
        }

        async fn flush(&mut self, _controller: &mut Controller) -> StreamResult<()> {
            self.flush.acquire().await.expect("never closed").forget();
            Ok(())
        }

        async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
            *self.cancels.lock().unwrap() += 1;
            Ok(())
        }
    }

    struct Handles {
        reader: ReadableStreamDefaultReader<u32>,
        writer: WritableStreamDefaultWriter<u32>,
        transform: Arc<Semaphore>,
        flush: Arc<Semaphore>,
        cancels: Arc<Mutex<u32>>,
    }

    fn start(joined: bool, terminates: bool) -> Handles {
        let transform = Arc::new(Semaphore::new(0));
        let flush = Arc::new(Semaphore::new(0));
        let cancels = Arc::default();
        let transformer = Gated {
            transform: transform.clone(),
            flush: flush.clone(),
            cancels: Arc::clone(&cancels),
            terminates,
        };
        let builder = TransformStream::builder(transformer)
            .writable_strategy(PanicsOnPoison)
            .readable_strategy(CountQueuingStrategy::new(8));
        let stream = if joined {
            builder.spawn(spawn)
        } else {
            builder.spawn_parts(spawn, spawn, spawn)
        };
        let (readable, writable) = stream.split();
        Handles {
            reader: readable.get_reader(),
            writer: writable.get_writer(),
            transform,
            flush,
            cancels,
        }
    }

    fn poison(writer: &WritableStreamDefaultWriter<u32>) {
        let caught = catch_unwind(AssertUnwindSafe(|| drop(writer.write(POISON))));
        assert!(caught.is_err(), "size() panics");
    }

    /// The error that `closed()` on the writer reports for the panic.
    async fn size_error(writer: &WritableStreamDefaultWriter<u32>) -> StreamError {
        let error = timeout(writer.closed()).await.expect_err("errored");
        assert_ne!(error, StreamError::WritableDropped);
        error
    }

    #[test]
    fn a_waiting_read_and_both_sides_get_the_same_error() {
        run(|| async {
            for joined in [true, false] {
                let handles = start(joined, false);
                let read = handles.reader.read();
                settle().await;

                poison(&handles.writer);

                let error = size_error(&handles.writer).await;
                assert_eq!(timeout(read).await, Err(error.clone()), "{joined}");
                assert_eq!(timeout(handles.reader.closed()).await, Err(error));
                assert_eq!(*handles.cancels.lock().unwrap(), 0);
            }
        });
    }

    #[test]
    fn what_is_queued_is_read_first_also_without_the_writer() {
        run(|| async {
            for joined in [true, false] {
                let handles = start(joined, false);
                handles.transform.add_permits(1);
                timeout(handles.writer.write(1)).await.unwrap();

                poison(&handles.writer);
                let error = size_error(&handles.writer).await;
                drop(handles.writer);
                settle().await;

                assert_eq!(
                    timeout(handles.reader.read()).await,
                    Ok(Some(1)),
                    "{joined}"
                );
                assert_eq!(timeout(handles.reader.read()).await, Err(error), "{joined}");
            }
        });
    }

    /// As when the panic unwinds through whoever holds the writer.
    #[test]
    fn a_writer_dropped_before_the_stream_has_seen_the_panic_changes_nothing() {
        run(|| async {
            for joined in [true, false] {
                let handles = start(joined, false);

                poison(&handles.writer);
                drop(handles.writer);

                let error = message(timeout(handles.reader.read()).await);
                assert_eq!(error, "the queuing strategy's size() panicked", "{joined}");
            }
        });
    }

    #[test]
    fn a_running_transform_finishes_and_its_chunk_comes_before_the_error() {
        run(|| async {
            for joined in [true, false] {
                let handles = start(joined, false);
                let running = handles.writer.write(1);
                settle().await;

                poison(&handles.writer);
                handles.transform.add_permits(1);

                assert_eq!(timeout(running).await, Ok(()), "{joined}");
                let error = size_error(&handles.writer).await;
                assert_eq!(
                    timeout(handles.reader.read()).await,
                    Ok(Some(1)),
                    "{joined}"
                );
                assert_eq!(timeout(handles.reader.read()).await, Err(error), "{joined}");
            }
        });
    }

    #[test]
    fn a_readable_side_that_ended_first_stays_as_it_ended() {
        run(|| async {
            for joined in [true, false] {
                // terminate() closes it from a call that was running at the panic.
                let handles = start(joined, true);
                let running = handles.writer.write(1);
                settle().await;

                poison(&handles.writer);
                handles.transform.add_permits(1);

                assert_eq!(timeout(running).await, Ok(()), "{joined}");
                assert_eq!(
                    timeout(handles.reader.read()).await,
                    Ok(Some(1)),
                    "{joined}"
                );
                assert_eq!(timeout(handles.reader.read()).await, Ok(None), "{joined}");
            }
        });
    }

    #[test]
    fn a_panic_after_a_close_leaves_the_output_alone() {
        run(|| async {
            for joined in [true, false] {
                let handles = start(joined, false);
                handles.transform.add_permits(1);
                handles.flush.add_permits(1);
                timeout(handles.writer.write(1)).await.unwrap();
                timeout(handles.writer.close()).await.unwrap();

                poison(&handles.writer);
                settle().await;

                assert_eq!(
                    timeout(handles.reader.read()).await,
                    Ok(Some(1)),
                    "{joined}"
                );
                assert_eq!(timeout(handles.reader.read()).await, Ok(None), "{joined}");
            }
        });
    }

    #[test]
    fn a_running_flush_finishes_and_the_close_stands() {
        run(|| async {
            for joined in [true, false] {
                let handles = start(joined, false);
                let closing = handles.writer.close();
                settle().await;

                poison(&handles.writer);
                handles.flush.add_permits(1);

                assert_eq!(timeout(closing).await, Ok(()), "{joined}");
                assert_eq!(timeout(handles.reader.read()).await, Ok(None), "{joined}");
            }
        });
    }

    #[test]
    fn whichever_of_an_abort_and_the_panic_came_first_is_the_error() {
        run(|| async {
            for joined in [true, false] {
                let aborted = start(joined, false);
                let abort = aborted.writer.abort(Some("why".into()));
                poison(&aborted.writer);
                assert_eq!(timeout(abort).await, Ok(()), "{joined}");
                assert_eq!(message(timeout(aborted.reader.read()).await), "why");
                assert_eq!(*aborted.cancels.lock().unwrap(), 1, "{joined}");

                let panicked = start(joined, false);
                poison(&panicked.writer);
                let abort = panicked.writer.abort(Some("why".into()));
                let error = size_error(&panicked.writer).await;
                let _ = timeout(abort).await;
                assert_eq!(
                    timeout(panicked.reader.read()).await,
                    Err(error),
                    "{joined}"
                );
                assert_eq!(*panicked.cancels.lock().unwrap(), 0, "{joined}");
            }
        });
    }

    #[test]
    fn a_reader_past_a_pipe_through_gets_the_error() {
        run(|| async {
            let transformer = Gated {
                transform: Arc::new(Semaphore::new(8)),
                flush: Arc::new(Semaphore::new(8)),
                cancels: Arc::default(),
                terminates: false,
            };
            let transform = TransformStream::builder(transformer)
                .writable_strategy(PanicsOnPoison)
                .spawn(spawn);
            let output = ReadableStream::from_vec(vec![POISON])
                .spawn(spawn)
                .pipe_through(transform, None)
                .spawn(spawn);

            let error = message(timeout(output.get_reader().read()).await);
            assert_eq!(error, "the queuing strategy's size() panicked");
        });
    }
}
