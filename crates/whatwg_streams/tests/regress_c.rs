//! How a pipe and a tee end: what each side hears when the other closes, fails or goes away.

mod support;

use futures::poll;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use std::time::Duration;
use support::{run, spawn, timeout};
use tokio::{
    sync::{Notify, Semaphore},
    task::yield_now,
};
use whatwg_streams::{
    AbortController, BackpressureMode, CountQueuingStrategy, DefaultStream, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamPipeOptions, StreamResult, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

type Controller = ReadableStreamDefaultController<u32>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

/// Two errors with the same message are not equal, so results are compared by message.
type Outcome = Result<(), String>;

fn outcome(result: StreamResult<()>) -> Outcome {
    result.map_err(|error| error.to_string())
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn push(&self, event: impl Into<String>) {
        self.0.lock().unwrap().push(event.into());
    }

    fn events(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// Enqueues nothing by itself. The test drives it through the controller it captures.
#[derive(Clone, Default)]
struct Push {
    controller: Arc<Mutex<Option<Controller>>>,
    pulls: Arc<AtomicUsize>,
    log: Log,
    cancel_error: Option<&'static str>,
}

impl Push {
    fn controller(&self) -> Controller {
        let controller = self.controller.lock().unwrap();
        controller.clone().expect("start() has run")
    }
}

impl ReadableSource<u32> for Push {
    async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
        *self.controller.lock().unwrap() = Some(controller.clone());
        Ok(())
    }

    async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
        self.pulls.fetch_add(1, SeqCst);
        Ok(())
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        let reason = reason.map(|reason| reason.to_string());
        self.log.push(format!("cancel {reason:?}"));
        self.cancel_error.map_or(Ok(()), |error| Err(error.into()))
    }
}

mod pipe {
    use super::*;

    /// Logs a call when it finishes. Each write takes a permit from `writes`.
    struct GatedSink {
        log: Log,
        writes: Arc<Semaphore>,
        fail_on: Option<u32>,
    }

    impl GatedSink {
        fn new(log: &Log, permits: usize) -> Self {
            Self {
                log: log.clone(),
                writes: Arc::new(Semaphore::new(permits)),
                fail_on: None,
            }
        }
    }

    impl WritableSink<u32> for GatedSink {
        async fn write(
            &mut self,
            chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.writes.acquire().await.unwrap().forget();
            if self.fail_on == Some(chunk) {
                return Err("disk full".into());
            }
            self.log.push(format!("write {chunk}"));
            Ok(())
        }

        async fn close(self) -> StreamResult<()> {
            self.log.push("close");
            Ok(())
        }

        async fn abort(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            let reason = reason.map(|reason| reason.to_string());
            self.log.push(format!("abort {reason:?}"));
            Ok(())
        }
    }

    /// Takes every chunk at once, and finishes closing only when told to.
    #[derive(Clone, Default)]
    struct SlowClose {
        log: Log,
        started: Arc<Notify>,
        finish: Arc<Notify>,
        controller: Arc<Mutex<Option<WritableStreamDefaultController>>>,
    }

    impl WritableSink<u32> for SlowClose {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.controller.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn write(
            &mut self,
            chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.log.push(format!("write {chunk}"));
            Ok(())
        }

        async fn close(self) -> StreamResult<()> {
            self.started.notify_one();
            self.finish.notified().await;
            Ok(())
        }
    }

    #[test]
    fn a_closing_destination_costs_the_source_nothing() {
        run(|| async {
            for prevent_close in [false, true] {
                let taken = Arc::new(AtomicUsize::new(0));
                let counted = taken.clone();
                let source = ReadableStream::from_iterator((0u32..3).inspect(move |_| {
                    counted.fetch_add(1, SeqCst);
                }))
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
                let sink = SlowClose::default();
                let dest = WritableStream::builder(sink.clone()).spawn(spawn);
                let mut close = Box::pin(dest.close());
                assert!(poll!(&mut close).is_pending());
                timeout(sink.started.notified()).await;

                let options = StreamPipeOptions {
                    prevent_close,
                    ..Default::default()
                };
                let result = timeout(source.pipe_to(&dest, Some(options))).await;
                assert_eq!(result, Err(StreamError::Closed), "{prevent_close}");
                assert_eq!(taken.load(SeqCst), 0, "{prevent_close}");
                sink.finish.notify_one();
                assert_eq!(timeout(close).await, Ok(()));
            }
        });
    }

    // Nothing happens at the source, so the close is all there is to wake the pipe.
    #[test]
    fn closing_the_destination_ends_a_pipe_that_waits_for_a_chunk() {
        run(|| async {
            let push = Push::default();
            let source = ReadableStream::builder(push.clone()).spawn(spawn);
            let sink = SlowClose::default();
            let dest = WritableStream::builder(sink.clone()).spawn(spawn);
            let options = StreamPipeOptions {
                prevent_close: true,
                ..Default::default()
            };
            let mut pipe = Box::pin(source.pipe_to(&dest, Some(options)));
            assert!(poll!(&mut pipe).is_pending());
            settle().await;
            push.controller().enqueue(1).unwrap();
            for _ in 0..4 {
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
            }
            assert_eq!(sink.log.events(), ["write 1"]);

            let mut close = Box::pin(dest.close());
            assert!(poll!(&mut close).is_pending());
            assert_eq!(timeout(pipe).await, Err(StreamError::Closed));
            let reason = StreamError::Closed.to_string();
            assert_eq!(push.log.events(), [format!("cancel Some({reason:?})")]);
        });
    }

    #[test]
    fn a_source_that_fails_first_is_reported_while_waiting_for_a_chunk() {
        run(|| async {
            // Cancelling a failed source returns its error, which hides a wrong choice here.
            for prevent_cancel in [false, true] {
                let push = Push::default();
                let source = ReadableStream::builder(push.clone()).spawn(spawn);
                let sink = SlowClose::default();
                let dest = WritableStream::builder(sink.clone()).spawn(spawn);
                let options = StreamPipeOptions {
                    prevent_cancel,
                    ..Default::default()
                };
                let mut pipe = Box::pin(source.pipe_to(&dest, Some(options)));
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
                assert!(poll!(&mut pipe).is_pending());

                push.controller().error("source".into()).unwrap();
                settle().await;
                let controller = sink.controller.lock().unwrap().clone().unwrap();
                controller.error("destination".into());
                settle().await;
                let result = outcome(timeout(pipe).await);
                assert_eq!(result, Err("source".into()), "{prevent_cancel}");
            }
        });
    }

    #[test]
    fn a_chunk_read_before_the_source_failed_is_written() {
        type Captured = Arc<Mutex<Option<ReadableByteStreamController>>>;
        struct Idle(Captured);
        impl ReadableByteSource for Idle {
            async fn start(
                &mut self,
                controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                *self.0.lock().unwrap() = Some(controller.clone());
                Ok(())
            }

            async fn pull(
                &mut self,
                _controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                Ok(())
            }
        }
        struct Record(Log);
        impl WritableSink<bytes::Bytes> for Record {
            async fn write(
                &mut self,
                chunk: bytes::Bytes,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                self.0.push(format!("write {:?}", &chunk[..]));
                Ok(())
            }
        }

        run(|| async {
            let captured = Captured::default();
            let log = Log::default();
            let source = ReadableStream::builder_bytes(Idle(captured.clone())).spawn(spawn);
            let dest = WritableStream::builder(Record(log.clone())).spawn(spawn);
            let mut pipe = Box::pin(source.pipe_to(&dest, None));
            settle().await;
            assert!(poll!(&mut pipe).is_pending());

            let controller = captured.lock().unwrap().clone().unwrap();
            controller.enqueue(vec![1]).unwrap();
            controller.error("boom".into()).unwrap();
            assert_eq!(outcome(timeout(pipe).await), Err("boom".into()));
            assert_eq!(log.events(), ["write [1]"]);
        });
    }

    #[test]
    fn closed_source_reaches_hwm_zero_dest() {
        run(|| async {
            let log = Log::default();
            let source = ReadableStream::from_vec(Vec::<u32>::new())
                .strategy(CountQueuingStrategy::new(1))
                .spawn(spawn);
            let dest = WritableStream::builder(GatedSink::new(&log, 0))
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            assert_eq!(timeout(source.pipe_to(&dest, None)).await, Ok(()));
            assert_eq!(log.events(), ["close"]);
        });
    }

    #[test]
    fn errored_source_reaches_hwm_zero_dest() {
        run(|| async {
            let log = Log::default();
            let push = Push::default();
            let source = ReadableStream::builder(push.clone()).spawn(spawn);
            let dest = WritableStream::builder(GatedSink::new(&log, 0))
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            let mut pipe = Box::pin(source.pipe_to(&dest, None));
            assert!(poll!(&mut pipe).is_pending());
            settle().await;

            push.controller().error("boom".into()).unwrap();
            assert_eq!(outcome(timeout(pipe).await), Err("boom".into()));
            assert_eq!(log.events(), ["abort Some(\"boom\")"]);
        });
    }

    // The spec applies the source's error before it looks at the destination.
    #[test]
    fn a_source_error_outranks_a_destination_error() {
        struct Broken;
        impl WritableSink<u32> for Broken {
            async fn start(
                &mut self,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Err("destination".into())
            }

            async fn write(
                &mut self,
                _chunk: u32,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Ok(())
            }
        }

        run(|| async {
            for prevent_cancel in [false, true] {
                let push = Push::default();
                let source = ReadableStream::builder(push.clone()).spawn(spawn);
                let dest = WritableStream::builder(Broken).spawn(spawn);
                settle().await;
                push.controller().error("source".into()).unwrap();
                settle().await;
                let options = StreamPipeOptions {
                    prevent_cancel,
                    ..Default::default()
                };
                let result = timeout(source.pipe_to(&dest, Some(options))).await;
                assert_eq!(outcome(result), Err("source".into()), "{prevent_cancel}");
            }
        });
    }

    // Two reads that got their chunks and were then dropped give them back to a stream that has
    // closed in the meantime. Its `closed()` has resolved, but it is not empty.
    #[test]
    fn chunks_given_back_to_a_closed_source_are_piped() {
        run(|| async {
            let source = ReadableStream::from_vec(vec![1u32, 2]).spawn(spawn);
            let (_locked, reader) = source.get_reader().unwrap();
            {
                let mut first = Box::pin(reader.read());
                let mut second = Box::pin(reader.read());
                let mut end = Box::pin(reader.read());
                assert!(poll!(&mut first).is_pending());
                assert!(poll!(&mut second).is_pending());
                assert!(poll!(&mut end).is_pending());
                settle().await;
                drop(second);
                drop(first);
            }
            assert_eq!(timeout(reader.closed()).await, Ok(()));

            let log = Log::default();
            let sink = GatedSink::new(&log, 0);
            let writes = sink.writes.clone();
            let dest = WritableStream::builder(sink).spawn(spawn);
            let source = reader.release_lock();
            let mut pipe = Box::pin(source.pipe_to(&dest, None));
            for _ in 0..8 {
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
            }
            writes.add_permits(2);
            assert_eq!(timeout(pipe).await, Ok(()));
            assert_eq!(log.events(), ["write 1", "write 2", "close"]);
        });
    }

    // The pipe reads such a chunk without watching the destination, so that read must not wait for
    // the source's `pull()`.
    #[test]
    fn a_chunk_given_back_is_read_beside_a_pull_that_never_ends() {
        #[derive(Clone)]
        struct Stuck<C> {
            controller: Arc<Mutex<Option<C>>>,
            pulling: Arc<Notify>,
        }
        impl<C> Stuck<C> {
            fn new() -> Self {
                Self {
                    controller: Arc::default(),
                    pulling: Arc::default(),
                }
            }
        }
        impl<C: Clone> Stuck<C> {
            async fn hang(&mut self, controller: &C) -> StreamResult<()> {
                *self.controller.lock().unwrap() = Some(controller.clone());
                self.pulling.notify_one();
                std::future::pending().await
            }
        }
        impl ReadableSource<u32> for Stuck<Controller> {
            async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
                self.hang(controller).await
            }
        }
        impl ReadableByteSource for Stuck<ReadableByteStreamController> {
            async fn pull(
                &mut self,
                controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                self.hang(controller).await
            }
        }
        struct Take(Log);
        impl<T: std::fmt::Debug + Send + 'static> WritableSink<T> for Take {
            async fn write(
                &mut self,
                chunk: T,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                self.0.push(format!("write {chunk:?}"));
                Ok(())
            }
        }

        // The two kinds of stream have no type in common that could name them here.
        macro_rules! check {
            ($source:expr, $stuck:expr, $chunk:expr, $written:expr) => {{
                let (_locked, reader) = $source.get_reader().unwrap();
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut read).is_pending());
                timeout($stuck.pulling.notified()).await;
                let controller = $stuck.controller.lock().unwrap().clone().unwrap();
                controller.enqueue($chunk).unwrap();
                settle().await;
                controller.close().unwrap();
                drop(read);
                assert_eq!(timeout(reader.closed()).await, Ok(()));

                let log = Log::default();
                let dest = WritableStream::builder(Take(log.clone())).spawn(spawn);
                let pipe = reader.release_lock().pipe_to(&dest, None);
                assert_eq!(timeout(pipe).await, Ok(()));
                assert_eq!(log.events(), [$written]);
            }};
        }

        run(|| async {
            let stuck = Stuck::<Controller>::new();
            let source = ReadableStream::builder(stuck.clone()).spawn(spawn);
            check!(source, stuck, 1, "write 1");
            let stuck = Stuck::<ReadableByteStreamController>::new();
            let source = ReadableStream::builder_bytes(stuck.clone()).spawn(spawn);
            check!(source, stuck, vec![1], "write b\"\\x01\"");
        });
    }

    /// Pipes three chunks into a destination that has room for them all and has written none,
    /// then ends the source with `end`. Returns what the pipe did once the writes went through.
    async fn end_source_with_writes_queued(
        options: StreamPipeOptions,
        fail_on: Option<u32>,
        end: impl FnOnce(Controller),
    ) -> (Outcome, Vec<String>) {
        let log = Log::default();
        let push = Push::default();
        let source = ReadableStream::builder(push.clone()).spawn(spawn);
        let mut sink = GatedSink::new(&log, 0);
        sink.fail_on = fail_on;
        let writes = sink.writes.clone();
        let dest = WritableStream::builder(sink)
            .strategy(CountQueuingStrategy::new(8))
            .spawn(spawn);
        let pipe = async {
            let result = source.pipe_to(&dest, Some(options)).await;
            log.push("returned");
            result
        };
        let drive = async {
            settle().await;
            let controller = push.controller();
            for chunk in 1..=3 {
                controller.enqueue(chunk).unwrap();
            }
            settle().await;
            end(controller);
            settle().await;
            writes.add_permits(3);
        };
        let (result, ()) = timeout(async { futures::join!(pipe, drive) }).await;
        (outcome(result), log.events())
    }

    #[test]
    fn prevent_close_waits_for_writes() {
        run(|| async {
            let options = StreamPipeOptions {
                prevent_close: true,
                ..Default::default()
            };
            let (result, events) =
                end_source_with_writes_queued(options, None, |c| c.close().unwrap()).await;
            assert_eq!(result, Ok(()));
            assert_eq!(events, ["write 1", "write 2", "write 3", "returned"]);
        });
    }

    #[test]
    fn prevent_abort_waits_for_writes() {
        run(|| async {
            let options = StreamPipeOptions {
                prevent_abort: true,
                ..Default::default()
            };
            let (result, events) =
                end_source_with_writes_queued(options, None, |c| c.error("boom".into()).unwrap())
                    .await;
            assert_eq!(result, Err("boom".into()));
            assert_eq!(events, ["write 1", "write 2", "write 3", "returned"]);
        });
    }

    #[test]
    fn source_error_aborts_only_after_queued_writes() {
        run(|| async {
            let (result, events) = end_source_with_writes_queued(Default::default(), None, |c| {
                c.error("boom".into()).unwrap()
            })
            .await;
            assert_eq!(result, Err("boom".into()));
            assert_eq!(
                events,
                [
                    "write 1",
                    "write 2",
                    "write 3",
                    "abort Some(\"boom\")",
                    "returned"
                ]
            );
        });
    }

    #[test]
    fn prevent_close_reports_a_write_that_fails_after_the_source_closed() {
        run(|| async {
            let options = StreamPipeOptions {
                prevent_close: true,
                ..Default::default()
            };
            let (result, events) =
                end_source_with_writes_queued(options, Some(3), |c| c.close().unwrap()).await;
            assert_eq!(result, Err("disk full".into()));
            assert_eq!(events, ["write 1", "write 2", "returned"]);
        });
    }

    /// Fills the destination's queue, runs `stop` while the first write is still in the sink, and
    /// returns the pipe's result once that write has been let through.
    async fn stop_during_first_write(
        options: StreamPipeOptions,
        stop: impl FnOnce(WritableStreamDefaultController),
    ) -> (Outcome, Vec<String>) {
        type Captured = Arc<Mutex<Option<WritableStreamDefaultController>>>;
        struct Capturing {
            sink: GatedSink,
            controller: Captured,
        }
        impl WritableSink<u32> for Capturing {
            async fn write(
                &mut self,
                chunk: u32,
                controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                *self.controller.lock().unwrap() = Some(controller.clone());
                self.sink.write(chunk, controller).await
            }
        }

        let log = Log::default();
        let push = Push::default();
        let source = ReadableStream::builder(push.clone()).spawn(spawn);
        let captured = Captured::default();
        let sink = GatedSink::new(&log, 0);
        let writes = sink.writes.clone();
        let dest = WritableStream::builder(Capturing {
            sink,
            controller: captured.clone(),
        })
        .strategy(CountQueuingStrategy::new(8))
        .spawn(spawn);
        let pipe = async {
            let result = source.pipe_to(&dest, Some(options)).await;
            log.push("returned");
            result
        };
        let drive = async {
            settle().await;
            for chunk in 1..=2 {
                push.controller().enqueue(chunk).unwrap();
            }
            settle().await;
            let controller = captured.lock().unwrap().clone();
            stop(controller.expect("the first write has started"));
            settle().await;
            writes.add_permits(2);
        };
        let (result, ()) = timeout(async { futures::join!(pipe, drive) }).await;
        (outcome(result), log.events())
    }

    #[test]
    fn a_destination_error_waits_for_the_write_in_the_sink() {
        run(|| async {
            let (result, events) =
                stop_during_first_write(Default::default(), |c| c.error("boom".into())).await;
            assert_eq!(result, Err("boom".into()));
            assert_eq!(events, ["write 1", "returned"]);
        });
    }

    // The spec would write the second chunk before it aborts the destination.
    #[test]
    fn a_signal_rejects_queued_writes_at_once() {
        run(|| async {
            let controller = AbortController::new();
            let options = StreamPipeOptions {
                signal: Some(controller.signal()),
                ..Default::default()
            };
            let (result, events) =
                stop_during_first_write(options, |_| controller.abort(None)).await;
            assert_eq!(result, outcome(Err(StreamError::Aborted)));
            assert_eq!(events, ["write 1", "returned"]);
        });
    }

    #[test]
    fn a_signal_with_prevent_abort_waits_for_writes() {
        run(|| async {
            let controller = AbortController::new();
            let options = StreamPipeOptions {
                prevent_abort: true,
                signal: Some(controller.signal()),
                ..Default::default()
            };
            let (result, events) =
                stop_during_first_write(options, |_| controller.abort(None)).await;
            assert!(result.is_err());
            assert_eq!(events, ["write 1", "write 2", "returned"]);
        });
    }

    #[test]
    fn signal_during_final_close_is_ignored() {
        run(|| async {
            let sink = SlowClose::default();
            let source = ReadableStream::from_vec(vec![1u32]).spawn(spawn);
            let dest = WritableStream::builder(sink.clone()).spawn(spawn);
            let controller = AbortController::new();
            let options = StreamPipeOptions {
                signal: Some(controller.signal()),
                ..Default::default()
            };
            let pipe = source.pipe_to(&dest, Some(options));
            let stop = async {
                sink.started.notified().await;
                controller.abort(Some("late".into()));
                settle().await;
                sink.finish.notify_one();
            };
            let (result, ()) = timeout(async { futures::join!(pipe, stop) }).await;
            assert_eq!(result, Ok(()));
        });
    }

    // The source closes with its last chunk, while the pipe waits for that chunk.
    #[test]
    fn signal_during_the_last_write_is_ignored() {
        run(|| async {
            let log = Log::default();
            let push = Push::default();
            let source = ReadableStream::builder(push.clone()).spawn(spawn);
            let sink = GatedSink::new(&log, 0);
            let writes = sink.writes.clone();
            let dest = WritableStream::builder(sink).spawn(spawn);
            let controller = AbortController::new();
            let options = StreamPipeOptions {
                signal: Some(controller.signal()),
                ..Default::default()
            };
            let pipe = source.pipe_to(&dest, Some(options));
            let drive = async {
                settle().await;
                push.controller().enqueue(1).unwrap();
                push.controller().close().unwrap();
                settle().await;
                controller.abort(Some("late".into()));
                settle().await;
                writes.add_permits(1);
            };
            let (result, ()) = timeout(async { futures::join!(pipe, drive) }).await;
            assert_eq!(result, Ok(()));
            assert_eq!(log.events(), ["write 1", "close"]);
        });
    }

    /// Fires a signal at an idle pipe whose two shutdown actions each finish only once the other
    /// has started, and fail with the errors given.
    async fn signal_with_linked_actions(
        cancel_error: Option<&'static str>,
        abort_error: Option<&'static str>,
    ) -> Outcome {
        struct Linked {
            both_running: Arc<tokio::sync::Barrier>,
            error: Option<&'static str>,
        }
        impl Linked {
            async fn meet(&self) -> StreamResult<()> {
                self.both_running.wait().await;
                self.error.map_or(Ok(()), |error| Err(error.into()))
            }
        }
        impl ReadableSource<u32> for Linked {
            async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
                self.meet().await
            }
        }
        impl WritableSink<u32> for Linked {
            async fn write(
                &mut self,
                _chunk: u32,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Ok(())
            }

            async fn abort(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
                self.meet().await
            }
        }

        let both_running = Arc::new(tokio::sync::Barrier::new(2));
        let source = ReadableStream::builder(Linked {
            both_running: both_running.clone(),
            error: cancel_error,
        })
        .spawn(spawn);
        let dest = WritableStream::builder(Linked {
            both_running,
            error: abort_error,
        })
        .spawn(spawn);
        let controller = AbortController::new();
        let options = StreamPipeOptions {
            signal: Some(controller.signal()),
            ..Default::default()
        };
        let mut pipe = Box::pin(source.pipe_to(&dest, Some(options)));
        assert!(poll!(&mut pipe).is_pending());
        settle().await;
        controller.abort(Some("stop".into()));
        outcome(timeout(pipe).await)
    }

    #[test]
    fn signal_runs_abort_and_cancel_together() {
        run(|| async {
            assert_eq!(
                signal_with_linked_actions(None, None).await,
                Err("stop".into())
            );
            assert_eq!(
                signal_with_linked_actions(Some("cancel failed"), None).await,
                Err("cancel failed".into())
            );
            assert_eq!(
                signal_with_linked_actions(Some("cancel failed"), Some("abort failed")).await,
                Err("abort failed".into())
            );
        });
    }
}

mod tee {
    use super::*;

    pub type Branch =
        ReadableStream<u32, whatwg_streams::streams::readable::TeeSource<u32>, DefaultStream>;

    pub fn modes() -> [BackpressureMode; 4] {
        [
            BackpressureMode::SpecCompliant,
            BackpressureMode::Unbounded,
            BackpressureMode::SlowestConsumer,
            BackpressureMode::Aggregate,
        ]
    }

    /// Tees a source that never produces anything, once the tee has begun to read from it.
    async fn tee_idle(push: &Push) -> (Branch, Branch) {
        // It pulls only for a read, so a pull shows that the tee is reading.
        let source = ReadableStream::builder(push.clone())
            .strategy(CountQueuingStrategy::new(0))
            .spawn(spawn);
        let branches = source.tee().spawn(spawn).unwrap();
        settle().await;
        assert_eq!(push.pulls.load(SeqCst), 1, "the tee is waiting for a chunk");
        branches
    }

    #[test]
    fn tee_cancel_both_on_idle_source() {
        run(|| async {
            let push = Push::default();
            let (first, second) = tee_idle(&push).await;
            assert_eq!(timeout(first.cancel(None)).await, Ok(()));
            assert_eq!(push.log.events().len(), 0, "the second branch still reads");
            assert_eq!(timeout(second.cancel(None)).await, Ok(()));
            assert_eq!(push.log.events().len(), 1, "the source is cancelled once");
        });
    }

    // The tee has nothing to read for, so only the error itself can tell it.
    #[test]
    fn full_branches_fail_as_soon_as_the_source_does() {
        run(|| async {
            for mode in modes() {
                let name = format!("{mode:?}");
                let push = Push::default();
                let source = ReadableStream::builder(push.clone()).spawn(spawn);
                let (first, second) = source.tee().backpressure_mode(mode).spawn(spawn).unwrap();
                settle().await;
                push.controller().enqueue(1).unwrap();
                settle().await;
                push.controller().error("boom".into()).unwrap();
                for branch in [first, second] {
                    let (_locked, reader) = branch.get_reader().unwrap();
                    let closed = timeout(reader.closed()).await;
                    assert_eq!(outcome(closed), Err("boom".into()), "{name}");
                    let read = timeout(reader.read()).await;
                    assert_eq!(
                        read.map_err(|e| e.to_string()),
                        Err("boom".into()),
                        "{name}"
                    );
                }
            }
        });
    }

    // The slow branch is full and holds the other one back until it leaves.
    #[test]
    fn a_full_branch_that_leaves_releases_the_other() {
        run(|| async {
            for cancel in [false, true] {
                let (fast, slow) = ReadableStream::from_vec(vec![1u32, 2])
                    .spawn(spawn)
                    .tee()
                    .backpressure_mode(BackpressureMode::SlowestConsumer)
                    .spawn(spawn)
                    .unwrap();
                let (_locked, reader) = fast.get_reader().unwrap();
                assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
                assert!(poll!(&mut read).is_pending(), "the slow branch is full");

                if cancel {
                    timeout(slow.cancel(None)).await.unwrap();
                } else {
                    drop(slow);
                }
                assert_eq!(timeout(read).await, Ok(Some(2)), "{cancel}");
            }
        });
    }

    #[test]
    fn dropping_both_branches_releases_an_idle_source() {
        struct Idle(Push, Arc<Notify>);
        impl ReadableSource<u32> for Idle {
            async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
                self.0.cancel(reason).await
            }
        }
        impl Drop for Idle {
            fn drop(&mut self) {
                self.1.notify_one();
            }
        }

        run(|| async {
            let push = Push::default();
            let dropped = Arc::new(Notify::new());
            let source = ReadableStream::builder(Idle(push.clone(), dropped.clone())).spawn(spawn);
            let (first, second) = source.tee().spawn(spawn).unwrap();
            settle().await;
            drop(first);
            settle().await;
            drop(second);
            timeout(dropped.notified()).await;
            assert_eq!(push.log.events().len(), 0, "dropping is not cancelling");
        });
    }

    #[test]
    fn tee_forwards_both_reasons() {
        run(|| async {
            for (first_reason, second_reason, expected) in [
                (Some("a"), Some("b"), r#"cancel Some("a; b")"#),
                (Some("a"), None, r#"cancel Some("a")"#),
                (None, Some("b"), r#"cancel Some("b")"#),
                (None, None, "cancel None"),
            ] {
                for second_cancels_first in [false, true] {
                    let push = Push::default();
                    let source = ReadableStream::builder(push.clone()).spawn(spawn);
                    // No branch asks for anything, so the tee is not waiting for the source.
                    let (first, second) = source
                        .tee()
                        .strategy(CountQueuingStrategy::new(0))
                        .spawn(spawn)
                        .unwrap();
                    let first = first.cancel(first_reason.map(StreamError::from));
                    let second = second.cancel(second_reason.map(StreamError::from));
                    if second_cancels_first {
                        timeout(second).await.unwrap();
                        timeout(first).await.unwrap();
                    } else {
                        timeout(first).await.unwrap();
                        timeout(second).await.unwrap();
                    }
                    assert_eq!(push.log.events(), [expected]);
                }
            }
        });
    }

    #[test]
    fn cancel_beside_a_dropped_branch_reports_the_source_cancel() {
        run(|| async {
            let push = Push {
                cancel_error: Some("cancel failed"),
                ..Default::default()
            };
            let (first, second) = tee_idle(&push).await;
            drop(first);
            settle().await;
            assert_eq!(push.log.events().len(), 0, "dropping is not cancelling");
            let result = timeout(second.cancel(Some("b".into()))).await;
            assert_eq!(outcome(result), Err("cancel failed".into()));
            assert_eq!(push.log.events(), [r#"cancel Some("b")"#]);
        });
    }

    #[test]
    fn dropped_tee_branch_stops_buffering() {
        run(|| async {
            let chunks: Vec<_> = (0..100).map(Arc::new).collect();
            let weak: Vec<_> = chunks.iter().map(Arc::downgrade).collect();
            let source = ReadableStream::from_iterator(chunks.into_iter()).spawn(spawn);
            let (kept, dropped) = source.tee().spawn(spawn).unwrap();
            let (_locked, reader) = kept.get_reader().unwrap();

            let alive = |upto: usize| weak[..upto].iter().filter(|c| c.strong_count() > 0).count();
            for _ in 0..10 {
                timeout(reader.read()).await.unwrap();
            }
            settle().await;
            assert_eq!(alive(10), 10, "the slow branch holds what it has not read");

            drop(dropped);
            settle().await;
            assert_eq!(alive(10), 0, "its queue went with it");
            for _ in 10..50 {
                timeout(reader.read()).await.unwrap();
            }
            settle().await;
            assert_eq!(alive(50), 0, "nothing is kept for a branch that is gone");
        });
    }

    #[test]
    fn tee_hwm_zero_delivers_in_every_mode() {
        run(|| async {
            for mode in modes() {
                let name = format!("{mode:?}");
                let source = ReadableStream::from_vec(vec![1u32, 2]).spawn(spawn);
                let (first, second) = source
                    .tee()
                    .backpressure_mode(mode)
                    .strategy(CountQueuingStrategy::new(0))
                    .spawn(spawn)
                    .unwrap();
                let (_locked, first) = first.get_reader().unwrap();
                let (_locked, second) = second.get_reader().unwrap();
                for expected in [Some(1), Some(2), None] {
                    let reads = async { futures::join!(first.read(), second.read()) };
                    let read = tokio::time::timeout(Duration::from_secs(1), reads).await;
                    assert_eq!(read, Ok((Ok(expected), Ok(expected))), "{name}");
                }
            }
        });
    }

    #[test]
    fn tee_hwm_zero_reads_only_on_demand() {
        run(|| async {
            for mode in modes() {
                let name = format!("{mode:?}");
                let pulls = Arc::new(AtomicUsize::new(0));
                let counted = pulls.clone();
                let source = ReadableStream::from_iterator((1u32..).inspect(move |_| {
                    counted.fetch_add(1, SeqCst);
                }))
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
                let (first, second) = source
                    .tee()
                    .backpressure_mode(mode)
                    .strategy(CountQueuingStrategy::new(0))
                    .spawn(spawn)
                    .unwrap();
                let (_locked, first) = first.get_reader().unwrap();
                let (_locked, second) = second.get_reader().unwrap();
                settle().await;
                assert_eq!(pulls.load(SeqCst), 0, "{name}: nobody has read");
                for read in 1..=3 {
                    let reads = async { futures::join!(first.read(), second.read()) };
                    let _ = timeout(reads).await;
                    settle().await;
                    assert_eq!(pulls.load(SeqCst), read, "{name}: one chunk per read");
                }
            }
        });
    }

    #[test]
    fn tee_branches_get_task_dropped_with_the_coordinator() {
        run(|| async {
            let push = Push::default();
            let source = ReadableStream::builder(push.clone()).spawn(spawn);
            let mut coordinator = None;
            let (first, second) = source
                .tee()
                .spawn_parts(|task| coordinator = Some(task), spawn, spawn)
                .unwrap();
            let (_locked, first) = first.get_reader().unwrap();
            let mut read = Box::pin(first.read());
            assert!(poll!(&mut read).is_pending());
            settle().await;

            drop(coordinator);
            assert_eq!(timeout(read).await, Err(StreamError::TaskDropped));
            let (_locked, second) = second.get_reader().unwrap();
            assert_eq!(timeout(second.read()).await, Err(StreamError::TaskDropped));
        });
    }
}

/// The same tee over a byte stream, whose branches are byte streams too.
mod byte_tee {
    use super::*;

    /// Never produces anything.
    #[derive(Clone, Default)]
    struct Idle {
        pulls: Arc<AtomicUsize>,
        log: Log,
    }

    impl ReadableByteSource for Idle {
        async fn pull(
            &mut self,
            _controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            self.pulls.fetch_add(1, SeqCst);
            Ok(())
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            let reason = reason.map(|reason| reason.to_string());
            self.log.push(format!("cancel {reason:?}"));
            Ok(())
        }
    }

    /// Produces the bytes 1, 2 and 3, one for each pull, and then closes.
    #[derive(Clone, Default)]
    struct ThreeBytes {
        pulls: Arc<AtomicUsize>,
    }

    impl ReadableByteSource for ThreeBytes {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            match self.pulls.fetch_add(1, SeqCst) {
                pull @ 0..3 => controller.enqueue(vec![pull as u8 + 1]),
                _ => controller.close(),
            }
        }
    }

    #[test]
    fn byte_tee_cancel_both_on_idle_source() {
        run(|| async {
            let idle = Idle::default();
            let source = ReadableStream::builder_bytes(idle.clone())
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            let (first, second) = source.tee().spawn(spawn).unwrap();
            let (_locked, first) = first.get_reader().unwrap();
            let mut read = Box::pin(first.read());
            assert!(poll!(&mut read).is_pending());
            settle().await;
            assert_eq!(idle.pulls.load(SeqCst), 1, "the tee is waiting for a chunk");

            assert_eq!(timeout(first.cancel(Some("a".into()))).await, Ok(()));
            assert_eq!(timeout(read).await, Ok(None));
            assert_eq!(timeout(second.cancel(Some("b".into()))).await, Ok(()));
            assert_eq!(idle.log.events(), [r#"cancel Some("a; b")"#]);
        });
    }

    #[test]
    fn byte_tee_hwm_zero_delivers_in_every_mode() {
        run(|| async {
            for mode in tee::modes() {
                let name = format!("{mode:?}");
                let source = ReadableStream::builder_bytes(ThreeBytes::default()).spawn(spawn);
                let (first, second) = source
                    .tee()
                    .backpressure_mode(mode)
                    .strategy(CountQueuingStrategy::new(0))
                    .spawn(spawn)
                    .unwrap();
                // One branch through each kind of reader.
                let (_locked, first) = first.get_reader().unwrap();
                let (_locked, second) = second.get_byob_reader().unwrap();
                for expected in [Some(1u8), Some(2), Some(3), None] {
                    let mut buffer = [0u8; 4];
                    let (chunk, count) =
                        timeout(async { futures::join!(first.read(), second.read(&mut buffer)) })
                            .await;
                    let chunk = chunk.unwrap();
                    let bytes = expected.as_ref().map(std::slice::from_ref);
                    assert_eq!(chunk.as_deref(), bytes, "{name}");
                    assert_eq!(&buffer[..count.unwrap()], expected.as_slice(), "{name}");
                }
            }
        });
    }

    /// Produces a chunk for each pull, and remembers which ones are still held somewhere.
    #[derive(Clone, Default)]
    struct Tracked {
        chunks: Arc<Mutex<Vec<Weak<[u8; 1]>>>>,
    }

    impl Tracked {
        fn alive(&self) -> usize {
            let chunks = self.chunks.lock().unwrap();
            chunks.iter().filter(|c| c.strong_count() > 0).count()
        }
    }

    impl ReadableByteSource for Tracked {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            struct Chunk(Arc<[u8; 1]>);
            impl AsRef<[u8]> for Chunk {
                fn as_ref(&self) -> &[u8] {
                    &self.0[..]
                }
            }
            let chunk = Arc::new([7]);
            self.chunks.lock().unwrap().push(Arc::downgrade(&chunk));
            controller.enqueue(bytes::Bytes::from_owner(Chunk(chunk)))
        }
    }

    #[test]
    fn dropped_byte_branch_stops_buffering() {
        run(|| async {
            let tracked = Tracked::default();
            let source = ReadableStream::builder_bytes(tracked.clone()).spawn(spawn);
            let (kept, dropped) = source.tee().spawn(spawn).unwrap();
            let (_locked, reader) = kept.get_reader().unwrap();
            for _ in 0..10 {
                timeout(reader.read()).await.unwrap();
            }
            settle().await;
            assert_eq!(
                tracked.alive(),
                10,
                "the slow branch holds what it has not read"
            );

            drop(dropped);
            settle().await;
            assert_eq!(tracked.alive(), 0, "its queue went with it");
            for _ in 0..40 {
                timeout(reader.read()).await.unwrap();
            }
            settle().await;
            assert_eq!(
                tracked.alive(),
                0,
                "nothing is kept for a branch that is gone"
            );
        });
    }

    #[test]
    fn dropped_byte_branch_does_not_stall_slowest_consumer() {
        run(|| async {
            let source = ReadableStream::builder_bytes(ThreeBytes::default()).spawn(spawn);
            let (fast, slow) = source
                .tee()
                .backpressure_mode(BackpressureMode::SlowestConsumer)
                .strategy(CountQueuingStrategy::new(1))
                .spawn(spawn)
                .unwrap();
            let (_locked, reader) = fast.get_reader().unwrap();
            let first = timeout(reader.read()).await.unwrap();
            assert_eq!(first.as_deref(), Some(&[1u8][..]));
            let mut read = Box::pin(reader.read());
            assert!(poll!(&mut read).is_pending());
            settle().await;
            assert!(poll!(&mut read).is_pending(), "the slow branch is full");

            drop(slow);
            let second = timeout(read).await.unwrap();
            assert_eq!(second.as_deref(), Some(&[2u8][..]));
        });
    }

    #[test]
    fn dropping_both_byte_branches_releases_an_idle_source() {
        struct Watched(Idle, Arc<Notify>);
        impl ReadableByteSource for Watched {
            async fn pull(
                &mut self,
                controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                self.0.pull(controller).await
            }

            async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
                self.0.cancel(reason).await
            }
        }
        impl Drop for Watched {
            fn drop(&mut self) {
                self.1.notify_one();
            }
        }

        run(|| async {
            let idle = Idle::default();
            let released = Arc::new(Notify::new());
            let watched = Watched(idle.clone(), released.clone());
            let source = ReadableStream::builder_bytes(watched).spawn(spawn);
            let (first, second) = source.tee().spawn(spawn).unwrap();
            settle().await;
            drop(first);
            settle().await;
            drop(second);
            timeout(released.notified()).await;
            assert_eq!(idle.log.events().len(), 0, "dropping is not cancelling");
        });
    }

    #[test]
    fn full_byte_branches_fail_as_soon_as_the_source_does() {
        struct One(Arc<Mutex<Option<ReadableByteStreamController>>>);
        impl ReadableByteSource for One {
            async fn start(
                &mut self,
                controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                *self.0.lock().unwrap() = Some(controller.clone());
                controller.enqueue(vec![1])
            }

            async fn pull(
                &mut self,
                _controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                Ok(())
            }
        }

        run(|| async {
            let captured = Arc::<Mutex<Option<ReadableByteStreamController>>>::default();
            let source = ReadableStream::builder_bytes(One(captured.clone())).spawn(spawn);
            let (first, second) = source
                .tee()
                .strategy(CountQueuingStrategy::new(1))
                .spawn(spawn)
                .unwrap();
            settle().await;
            let controller = captured.lock().unwrap().clone().unwrap();
            controller.error("boom".into()).unwrap();
            for branch in [first, second] {
                let (_locked, reader) = branch.get_reader().unwrap();
                let closed = timeout(reader.closed()).await;
                assert_eq!(outcome(closed), Err("boom".into()));
            }
        });
    }

    #[test]
    fn byte_tee_reads_nothing_before_a_branch_is_read() {
        run(|| async {
            let bytes = ThreeBytes::default();
            let source = ReadableStream::builder_bytes(bytes.clone())
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            let (first, second) = source.tee().spawn(spawn).unwrap();
            settle().await;
            assert_eq!(bytes.pulls.load(SeqCst), 0);

            let (_locked, first) = first.get_reader().unwrap();
            let read = timeout(first.read()).await.unwrap();
            assert_eq!(read.as_deref(), Some(&[1u8][..]));
            settle().await;
            assert_eq!(bytes.pulls.load(SeqCst), 1, "one chunk for one read");

            let (_locked, second) = second.get_reader().unwrap();
            let read = timeout(second.read()).await.unwrap();
            assert_eq!(read.as_deref(), Some(&[1u8][..]));
        });
    }
}

/// The same promises with the source, the destination and the coordinator on different threads.
#[cfg(feature = "send")]
mod parallel {
    use super::*;

    const ROUNDS: usize = 1000;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pipe_returns_with_every_chunk_written() {
        struct Count(Arc<AtomicUsize>);
        impl WritableSink<usize> for Count {
            async fn write(
                &mut self,
                _chunk: usize,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                self.0.fetch_add(1, SeqCst);
                Ok(())
            }
        }

        for round in 0..ROUNDS {
            let chunks = round % 20;
            let written = Arc::new(AtomicUsize::new(0));
            let source = ReadableStream::from_iterator(0..chunks)
                .strategy(CountQueuingStrategy::new(round % 3))
                .spawn(tokio::spawn);
            let dest = WritableStream::builder(Count(written.clone()))
                .strategy(CountQueuingStrategy::new(1 + round % 5))
                .spawn(tokio::spawn);
            let options = StreamPipeOptions {
                prevent_close: true,
                ..Default::default()
            };
            assert_eq!(timeout(source.pipe_to(&dest, Some(options))).await, Ok(()));
            assert_eq!(written.load(SeqCst), chunks, "round {round}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pipe_beside_a_close_does_not_lose_chunks_unreported() {
        struct SlowToClose(Arc<AtomicUsize>);
        impl WritableSink<usize> for SlowToClose {
            async fn write(
                &mut self,
                _chunk: usize,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                self.0.fetch_add(1, SeqCst);
                Ok(())
            }

            async fn close(self) -> StreamResult<()> {
                for _ in 0..20 {
                    yield_now().await;
                }
                Ok(())
            }
        }

        for round in 0..ROUNDS {
            let written = Arc::new(AtomicUsize::new(0));
            let source = ReadableStream::from_iterator(0..10).spawn(tokio::spawn);
            let dest = WritableStream::builder(SlowToClose(written.clone())).spawn(tokio::spawn);
            let options = StreamPipeOptions {
                prevent_close: true,
                ..Default::default()
            };
            let pipe = source.pipe_to(&dest, Some(options));
            let close = async {
                for _ in 0..round % 30 {
                    yield_now().await;
                }
                dest.close().await
            };
            let (piped, closed) = timeout(async { futures::join!(pipe, close) }).await;
            assert_eq!(closed, Ok(()), "round {round}");
            let all_written = written.load(SeqCst) == 10;
            assert!(piped.is_err() || all_written, "round {round}");
        }
    }

    // A destination with a high-water mark of 0 never has room, so the pipe never reads. The source's
    // `closed()` is all that can end it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_full_pipe_hears_a_byte_source_end() {
        struct Hand(Option<tokio::sync::oneshot::Sender<ReadableByteStreamController>>);
        impl ReadableByteSource for Hand {
            async fn start(
                &mut self,
                controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                let _ = self.0.take().unwrap().send(controller.clone());
                Ok(())
            }

            async fn pull(
                &mut self,
                _controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                Ok(())
            }
        }
        struct Never;
        impl WritableSink<bytes::Bytes> for Never {
            async fn write(
                &mut self,
                _chunk: bytes::Bytes,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                unreachable!("nothing is read")
            }
        }

        for round in 0..ROUNDS * 5 {
            let (hand, controller) = tokio::sync::oneshot::channel();
            let source = ReadableStream::builder_bytes(Hand(Some(hand))).spawn(tokio::spawn);
            let dest = WritableStream::builder(Never)
                .strategy(CountQueuingStrategy::new(0))
                .spawn(tokio::spawn);
            let controller = controller.await.unwrap();
            let fail = round % 2 == 1;
            let end = tokio::spawn(async move {
                for _ in 0..round % 97 {
                    std::hint::spin_loop();
                }
                if fail {
                    controller.error("boom".into()).unwrap();
                } else {
                    controller.close().unwrap();
                }
            });
            let result = outcome(timeout(source.pipe_to(&dest, None)).await);
            let expected = if fail { Err("boom".into()) } else { Ok(()) };
            assert_eq!(result, expected, "round {round}");
            end.await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tee_branches_read_and_cancel_concurrently() {
        struct Numbers {
            next: u32,
            log: Log,
        }
        impl ReadableSource<u32> for Numbers {
            async fn pull(
                &mut self,
                controller: &mut ReadableStreamDefaultController<u32>,
            ) -> StreamResult<()> {
                self.next += 1;
                controller.enqueue(self.next)
            }

            async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
                let reason = reason.map(|reason| reason.to_string());
                self.log.push(format!("cancel {reason:?}"));
                Err("cancel failed".into())
            }
        }

        for round in 0..ROUNDS {
            let mode = [
                BackpressureMode::SpecCompliant,
                BackpressureMode::Unbounded,
                BackpressureMode::SlowestConsumer,
                BackpressureMode::Aggregate,
            ][round % 4]
                .clone();
            let log = Log::default();
            let source = ReadableStream::builder(Numbers {
                next: 0,
                log: log.clone(),
            })
            .spawn(tokio::spawn);
            let (first, second) = source
                .tee()
                .backpressure_mode(mode)
                .strategy(CountQueuingStrategy::new(round % 3))
                .spawn_parts(tokio::spawn, tokio::spawn, tokio::spawn)
                .unwrap();
            let read_then_cancel = |branch: tee::Branch, reason: &'static str| {
                tokio::spawn(async move {
                    let (_locked, reader) = branch.get_reader().unwrap();
                    for expected in 1..=5 {
                        assert_eq!(timeout(reader.read()).await, Ok(Some(expected)));
                    }
                    outcome(timeout(reader.cancel(Some(reason.into()))).await)
                })
            };
            let first = read_then_cancel(first, "a");
            let second = read_then_cancel(second, "b");
            let mut results = [first.await.unwrap(), second.await.unwrap()];
            results.sort();
            // The first to cancel has only detached its branch. The last one cancelled the source.
            assert_eq!(results, [Ok(()), Err("cancel failed".into())], "{round}");
            assert_eq!(log.events(), [r#"cancel Some("a; b")"#], "{round}");
        }
    }
}
