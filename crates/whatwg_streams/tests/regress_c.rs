//! How a pipe and a tee end: what each side hears when the other closes, fails or goes away.

mod support;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use support::{run, spawn, timeout};
use tokio::{
    sync::{Notify, Semaphore},
    task::yield_now,
};
use whatwg_streams::{
    AbortController, CountQueuingStrategy, ReadableSource, ReadableStream,
    ReadableStreamDefaultController, StreamPipeOptions, StreamResult, WritableSink, WritableStream,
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

    async fn cancel(&mut self, reason: Option<String>) -> StreamResult<()> {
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

        async fn abort(&mut self, reason: Option<String>) -> StreamResult<()> {
            self.log.push(format!("abort {reason:?}"));
            Ok(())
        }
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
        #[derive(Clone, Default)]
        struct SlowClose {
            started: Arc<Notify>,
            finish: Arc<Notify>,
        }
        impl WritableSink<u32> for SlowClose {
            async fn write(
                &mut self,
                _chunk: u32,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Ok(())
            }

            async fn close(self) -> StreamResult<()> {
                self.started.notify_one();
                self.finish.notified().await;
                Ok(())
            }
        }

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
}
