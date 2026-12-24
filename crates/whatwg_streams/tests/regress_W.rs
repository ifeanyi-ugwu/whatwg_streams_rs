//! Writable streams: how they end, what they accept, and what their handles report.
#![allow(non_snake_case, reason = "the file is named after its lane")]

mod support;

use futures::FutureExt;
use std::sync::{Arc, Mutex};
use support::{run, spawn, timeout};
use tokio::sync::Notify;
use whatwg_streams::{
    CountQueuingStrategy, StreamError, StreamResult, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

/// Records the calls it receives. A test can hold a call open, fail it, or have a write error
/// the stream through its controller.
#[derive(Clone, Default)]
struct Probe {
    calls: Arc<Mutex<Vec<String>>>,
    started: Arc<Notify>,
    write_gate: Option<Arc<Notify>>,
    close_gate: Option<Arc<Notify>>,
    write_error: Option<&'static str>,
    close_error: Option<&'static str>,
    controller_error: Option<&'static str>,
}

impl Probe {
    fn holding_writes() -> Self {
        Self {
            write_gate: Some(Arc::default()),
            ..Self::default()
        }
    }

    fn holding_close() -> Self {
        Self {
            close_gate: Some(Arc::default()),
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn note(&self, call: impl Into<String>) {
        self.calls.lock().unwrap().push(call.into());
    }

    fn release_write(&self) {
        self.write_gate.as_ref().unwrap().notify_one();
    }

    fn release_close(&self) {
        self.close_gate.as_ref().unwrap().notify_one();
    }

    fn stream(&self, high_water_mark: usize) -> WritableStream<u32, ProbeSink> {
        WritableStream::builder(ProbeSink(self.clone()))
            .strategy(CountQueuingStrategy::new(high_water_mark))
            .spawn(spawn)
    }
}

struct ProbeSink(Probe);

impl WritableSink<u32> for ProbeSink {
    async fn write(
        &mut self,
        chunk: u32,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.0.started.notify_one();
        if let Some(gate) = &self.0.write_gate {
            gate.notified().await;
        }
        if let Some(error) = self.0.controller_error {
            controller.error(error.into());
        }
        if let Some(error) = self.0.write_error {
            return Err(error.into());
        }
        self.0.note(format!("write {chunk}"));
        Ok(())
    }

    async fn close(self) -> StreamResult<()> {
        self.0.note("close");
        self.0.started.notify_one();
        if let Some(gate) = &self.0.close_gate {
            gate.notified().await;
        }
        self.0.close_error.map_or(Ok(()), |e| Err(e.into()))
    }

    async fn abort(&mut self, reason: Option<String>) -> StreamResult<()> {
        self.0.note(format!("abort {reason:?}"));
        Ok(())
    }
}

impl Drop for ProbeSink {
    fn drop(&mut self) {
        self.0.note("dropped");
    }
}

fn message<T: std::fmt::Debug>(result: Result<T, StreamError>) -> String {
    result.expect_err("expected an error").to_string()
}

mod ending {
    use super::*;
    use futures::{channel::oneshot, future::join_all};

    #[test]
    fn abort_rejects_queued_close() {
        run(|| async {
            let probe = Probe::holding_writes();
            let (_locked, writer) = probe.stream(1).get_writer().unwrap();

            let write = writer.write(1);
            let mut close = Box::pin(writer.close());
            assert!(close.as_mut().now_or_never().is_none());
            timeout(probe.started.notified()).await;
            let mut abort = Box::pin(writer.abort(Some("stop".into())));
            assert!(abort.as_mut().now_or_never().is_none());
            tokio::task::yield_now().await;
            probe.release_write();

            assert_eq!(
                timeout(close).await,
                Err(StreamError::Aborted(Some("stop".into())))
            );
            assert_eq!(timeout(write).await, Ok(()));
            assert_eq!(timeout(abort).await, Ok(()));
            assert_eq!(
                probe.calls(),
                ["write 1", "abort Some(\"stop\")", "dropped"]
            );
        });
    }

    #[test]
    fn abort_with_queued_write_and_close_runs_sink_abort() {
        run(|| async {
            let probe = Probe::default();
            let (_locked, writer) = probe.stream(4).get_writer().unwrap();

            let (write, close, abort) = timeout(async {
                futures::join!(writer.write(1), writer.close(), writer.abort(None))
            })
            .await;

            assert_eq!(write, Err(StreamError::Aborted(None)));
            assert_eq!(close, Err(StreamError::Aborted(None)));
            assert_eq!(abort, Ok(()));
            assert_eq!(probe.calls(), ["abort None", "dropped"]);
        });
    }

    #[test]
    fn controller_error_beats_queued_close() {
        run(|| async {
            let probe = Probe {
                controller_error: Some("boom"),
                ..Probe::holding_writes()
            };
            let (_locked, writer) = probe.stream(1).get_writer().unwrap();

            let _write = writer.write(1);
            let mut close = Box::pin(writer.close());
            assert!(close.as_mut().now_or_never().is_none());
            timeout(probe.started.notified()).await;
            probe.release_write();

            assert_eq!(message(timeout(close).await), "boom");
            assert_eq!(message(timeout(writer.closed()).await), "boom");
            assert!(!probe.calls().contains(&"close".to_string()));
        });
    }

    #[test]
    fn queued_write_rejects_with_controller_error() {
        run(|| async {
            let probe = Probe {
                controller_error: Some("boom"),
                ..Probe::default()
            };
            let (_locked, writer) = probe.stream(4).get_writer().unwrap();

            let (in_flight, queued) =
                timeout(async { futures::join!(writer.write(1), writer.write(2)) }).await;

            assert_eq!(in_flight, Ok(()));
            assert_eq!(message(queued), "boom");
        });
    }

    #[test]
    fn flush_rejects_after_failed_write() {
        run(|| async {
            let probe = Probe {
                write_error: Some("disk full"),
                ..Probe::default()
            };
            let (_locked, writer) = probe.stream(1).get_writer().unwrap();

            writer.enqueue(1).unwrap();
            assert_eq!(message(timeout(writer.flush()).await), "disk full");
        });
    }

    // The wrong answer needs the caller to look between two steps of the stream task, so it
    // takes real parallelism and many rounds to see.
    #[cfg(feature = "send")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn send_never_ok_on_failed_write() {
        let probe = Probe {
            write_error: Some("disk full"),
            ..Probe::default()
        };
        for round in 0..20_000 {
            let mut stream = probe.stream(1);
            assert!(
                timeout(futures::SinkExt::send(&mut stream, 1))
                    .await
                    .is_err(),
                "round {round} reported a failed write as sent"
            );
        }
    }

    #[test]
    fn flush_rejects_on_abort() {
        run(|| async {
            let probe = Probe::holding_writes();
            let (_locked, writer) = probe.stream(4).get_writer().unwrap();
            writer.enqueue(1).unwrap();
            writer.enqueue(2).unwrap();

            let mut flush = Box::pin(writer.flush());
            assert!(flush.as_mut().now_or_never().is_none());
            timeout(probe.started.notified()).await;
            let mut abort = Box::pin(writer.abort(None));
            assert!(abort.as_mut().now_or_never().is_none());

            assert_eq!(timeout(flush).await, Err(StreamError::Aborted(None)));
            probe.release_write();
            assert_eq!(timeout(abort).await, Ok(()));
        });
    }

    #[test]
    fn inflight_close_wins_over_abort() {
        run(|| async {
            let probe = Probe::holding_close();
            let (_locked, writer) = probe.stream(1).get_writer().unwrap();

            let mut close = Box::pin(writer.close());
            assert!(close.as_mut().now_or_never().is_none());
            timeout(probe.started.notified()).await;
            let mut abort = Box::pin(writer.abort(Some("late".into())));
            assert!(abort.as_mut().now_or_never().is_none());
            tokio::task::yield_now().await;
            assert!(abort.as_mut().now_or_never().is_none());
            probe.release_close();

            assert_eq!(timeout(close).await, Ok(()));
            assert_eq!(timeout(abort).await, Ok(()));
            assert_eq!(timeout(writer.closed()).await, Ok(()));
            assert_eq!(probe.calls(), ["close", "dropped"]);
        });
    }

    #[test]
    fn inflight_close_failure_rejects_abort() {
        run(|| async {
            let probe = Probe {
                close_error: Some("sync failed"),
                ..Probe::holding_close()
            };
            let (_locked, writer) = probe.stream(1).get_writer().unwrap();

            let mut close = Box::pin(writer.close());
            assert!(close.as_mut().now_or_never().is_none());
            timeout(probe.started.notified()).await;
            let mut abort = Box::pin(writer.abort(Some("late".into())));
            assert!(abort.as_mut().now_or_never().is_none());
            tokio::task::yield_now().await;
            probe.release_close();

            assert_eq!(message(timeout(close).await), "sync failed");
            assert_eq!(message(timeout(abort).await), "sync failed");
            // The abort errored the stream first, so its reason is the stored error.
            assert_eq!(
                timeout(writer.closed()).await,
                Err(StreamError::Aborted(Some("late".into())))
            );
        });
    }

    /// In the hook named by `hangs_in`, waits for the abort signal and nothing else.
    struct HangingSink {
        hangs_in: &'static str,
        entered: Arc<Notify>,
        controller: Option<WritableStreamDefaultController>,
    }

    impl HangingSink {
        async fn hang(&self, hook: &str) -> StreamResult<()> {
            if hook != self.hangs_in {
                return Ok(());
            }
            let controller = self.controller.clone().unwrap();
            self.entered.notify_one();
            controller.abort_future().await;
            Err(StreamError::Aborted(controller.abort_reason()))
        }
    }

    impl WritableSink<u32> for HangingSink {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.controller = Some(controller.clone());
            self.hang("start").await
        }

        async fn write(
            &mut self,
            _chunk: u32,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            if self.hangs_in == "write after error" {
                controller.error("first".into());
            }
            self.hang("write after error").await
        }

        async fn close(self) -> StreamResult<()> {
            self.hang("close").await
        }
    }

    fn hanging(hangs_in: &'static str) -> (Arc<Notify>, WritableStream<u32, HangingSink>) {
        let entered = Arc::new(Notify::new());
        let stream = WritableStream::builder(HangingSink {
            hangs_in,
            entered: entered.clone(),
            controller: None,
        })
        .spawn(spawn);
        (entered, stream)
    }

    #[test]
    fn abort_signal_releases_hung_close() {
        run(|| async {
            let (entered, stream) = hanging("close");
            let (_locked, writer) = stream.get_writer().unwrap();

            let mut close = Box::pin(writer.close());
            assert!(close.as_mut().now_or_never().is_none());
            timeout(entered.notified()).await;

            let given_up = Err(StreamError::Aborted(Some("too slow".into())));
            assert_eq!(
                timeout(writer.abort(Some("too slow".into()))).await,
                given_up
            );
            assert_eq!(timeout(close).await, given_up);
        });
    }

    #[test]
    fn abort_signal_releases_hung_start() {
        run(|| async {
            let (entered, stream) = hanging("start");
            timeout(entered.notified()).await;

            assert_eq!(timeout(stream.abort(None)).await, Ok(()));
        });
    }

    #[test]
    fn abort_of_errored_stream_releases_running_write() {
        run(|| async {
            let (entered, stream) = hanging("write after error");
            let (_locked, writer) = stream.get_writer().unwrap();
            let write = writer.write(1);
            timeout(entered.notified()).await;

            let aborts = timeout(join_all([
                writer.abort(Some("second".into())).boxed_local(),
                writer.abort(Some("third".into())).boxed_local(),
            ]))
            .await;

            for abort in aborts {
                assert_eq!(message(abort), "first");
            }
            assert_eq!(
                timeout(write).await,
                Err(StreamError::Aborted(Some("second".into())))
            );
        });
    }

    #[test]
    fn earlier_abort_beats_controller_error() {
        run(|| async {
            struct Capture(Option<oneshot::Sender<WritableStreamDefaultController>>);
            impl WritableSink<u32> for Capture {
                async fn start(
                    &mut self,
                    controller: &mut WritableStreamDefaultController,
                ) -> StreamResult<()> {
                    let _ = self.0.take().unwrap().send(controller.clone());
                    Ok(())
                }
                async fn write(
                    &mut self,
                    _chunk: u32,
                    _controller: &mut WritableStreamDefaultController,
                ) -> StreamResult<()> {
                    Ok(())
                }
            }
            let (captured, controller) = oneshot::channel();
            let stream = WritableStream::builder(Capture(Some(captured))).spawn(spawn);
            let (_locked, writer) = stream.get_writer().unwrap();
            let controller = timeout(controller).await.unwrap();

            let mut abort = Box::pin(writer.abort(Some("first".into())));
            assert!(abort.as_mut().now_or_never().is_none());
            controller.error("second".into());

            timeout(abort).await.unwrap();
            assert_eq!(
                timeout(writer.closed()).await,
                Err(StreamError::Aborted(Some("first".into())))
            );
        });
    }
}

mod abandoned {
    use super::*;
    use futures::SinkExt;

    async fn wait_until_dropped(probe: &Probe) {
        timeout(async {
            while !probe.calls().contains(&"dropped".to_string()) {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    #[test]
    fn dropping_handles_drains_accepted_writes() {
        run(|| async {
            let probe = Probe::default();
            let stream = probe.stream(1);
            let (locked, writer) = stream.get_writer().unwrap();
            writer.enqueue(1).unwrap();
            writer.enqueue(2).unwrap();
            drop((writer, locked, stream));

            wait_until_dropped(&probe).await;
            assert_eq!(probe.calls(), ["write 1", "write 2", "dropped"]);
        });
    }

    #[test]
    fn dropping_handles_finishes_requested_close() {
        run(|| async {
            let probe = Probe::default();
            let stream = probe.stream(1);
            stream.close().now_or_never();
            drop(stream);
            wait_until_dropped(&probe).await;
            assert_eq!(probe.calls(), ["close", "dropped"]);

            let probe = Probe::default();
            let (locked, writer) = probe.stream(1).get_writer().unwrap();
            writer.enqueue(1).unwrap();
            writer.close().now_or_never();
            drop((writer, locked));
            wait_until_dropped(&probe).await;
            assert_eq!(probe.calls(), ["write 1", "close", "dropped"]);
        });
    }

    #[test]
    fn dropping_handles_finishes_requested_abort() {
        run(|| async {
            let probe = Probe::default();
            let stream = probe.stream(1);
            stream.abort(None).now_or_never();
            drop(stream);
            wait_until_dropped(&probe).await;
            assert_eq!(probe.calls(), ["abort None", "dropped"]);
        });
    }

    struct PanickingSink;

    impl WritableSink<Vec<u8>> for PanickingSink {
        async fn write(
            &mut self,
            _chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            panic!("sink panicked (expected by this test)");
        }
    }

    #[test]
    fn waiters_get_task_dropped_after_sink_panic() {
        run(|| async {
            let mut stream = WritableStream::builder(PanickingSink).spawn(spawn);
            let (locked, writer) = stream.get_writer().unwrap();

            let (write, ready, closed, close) = timeout(async {
                futures::join!(
                    writer.write(vec![1]),
                    writer.ready(),
                    writer.closed(),
                    writer.close()
                )
            })
            .await;
            assert_eq!(write, Err(StreamError::TaskDropped));
            // The queued close lifts backpressure, so `ready()` may resolve before the panic.
            assert!(matches!(ready, Ok(()) | Err(StreamError::TaskDropped)));
            assert_eq!(closed, Err(StreamError::TaskDropped));
            assert_eq!(close, Err(StreamError::TaskDropped));

            assert_eq!(timeout(writer.ready()).await, Err(StreamError::TaskDropped));
            assert_eq!(timeout(writer.flush()).await, Err(StreamError::TaskDropped));
            assert_eq!(
                timeout(writer.abort(None)).await,
                Err(StreamError::TaskDropped)
            );
            assert_eq!(writer.enqueue(vec![2]), Err(StreamError::TaskDropped));
            assert_eq!(writer.desired_size(), None);
            drop((writer, locked));
            assert_eq!(
                timeout(SinkExt::flush(&mut stream)).await,
                Err(StreamError::TaskDropped)
            );
            assert_eq!(
                timeout(stream.send(vec![3])).await,
                Err(StreamError::TaskDropped)
            );
        });
    }

    #[test]
    fn waiters_get_task_dropped_when_task_never_polled() {
        run(|| async {
            let (stream, task) = WritableStream::builder(ProbeSink(Probe::default()))
                .strategy(CountQueuingStrategy::new(0))
                .prepare();
            let (_locked, writer) = stream.get_writer().unwrap();
            let mut ready = Box::pin(writer.ready());
            let mut closed = Box::pin(writer.closed());
            assert!(ready.as_mut().now_or_never().is_none());
            assert!(closed.as_mut().now_or_never().is_none());
            drop(task);

            assert_eq!(timeout(ready).await, Err(StreamError::TaskDropped));
            assert_eq!(timeout(closed).await, Err(StreamError::TaskDropped));

            let mut stream = WritableStream::<u32, _>::builder(ProbeSink(Probe::default()))
                .strategy(CountQueuingStrategy::new(0))
                .spawn(drop);
            assert_eq!(
                timeout(futures::future::poll_fn(|cx| stream.poll_ready_unpin(cx))).await,
                Err(StreamError::TaskDropped)
            );
        });
    }
}
