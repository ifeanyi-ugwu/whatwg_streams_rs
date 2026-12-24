//! Writable streams: how they end, what they accept, and what their handles report.
#![allow(non_snake_case, reason = "the file is named after its lane")]

mod support;

use futures::{FutureExt, channel::oneshot};
use std::sync::{Arc, Mutex};
use support::{run, spawn, timeout};
use tokio::sync::Notify;
use whatwg_streams::{
    CountQueuingStrategy, StreamError, StreamResult, WritableSink, WritableStream,
    WritableStreamDefaultController, WritableStreamDefaultWriter,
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

/// Hands its controller to the test, and does nothing else.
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

async fn idle_stream(
    high_water_mark: usize,
) -> (
    WritableStreamDefaultWriter<u32, Capture>,
    WritableStreamDefaultController,
) {
    let (captured, controller) = oneshot::channel();
    let stream = WritableStream::builder(Capture(Some(captured)))
        .strategy(CountQueuingStrategy::new(high_water_mark))
        .spawn(spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    (writer, timeout(controller).await.unwrap())
}

mod ending {
    use super::*;
    use futures::future::join_all;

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
            let (writer, controller) = idle_stream(1).await;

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

    #[test]
    fn closed_does_not_keep_an_abandoned_stream_alive() {
        run(|| async {
            let probe = Probe::default();
            let stream = probe.stream(1);
            let (locked, writer) = stream.get_writer().unwrap();
            let closed = writer.closed();
            drop((writer, locked, stream));

            assert_eq!(timeout(closed).await, Err(StreamError::TaskDropped));
            assert_eq!(probe.calls(), ["dropped"]);
        });
    }
}

mod accepting {
    use super::*;
    use futures::{AsyncWriteExt, SinkExt, StreamExt};
    use std::{
        cell::RefCell,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use whatwg_streams::QueuingStrategy;

    #[test]
    fn send_all_respects_hwm() {
        run(|| async {
            let probe = Probe::holding_writes();
            let mut stream = probe.stream(1);
            let taken = Arc::new(AtomicUsize::new(0));
            let counter = taken.clone();
            let mut items = futures::stream::iter(0..50).map(move |item| {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, StreamError>(item)
            });

            assert!(stream.send_all(&mut items).now_or_never().is_none());

            // One item is accepted and one more is held by `send_all` itself.
            assert_eq!(taken.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn start_send_never_rejects_after_poll_ready() {
        run(|| async {
            let probe = Probe::default();
            let mut stream = probe.stream(1);
            for item in 0..500 {
                timeout(futures::future::poll_fn(|cx| stream.poll_ready_unpin(cx)))
                    .await
                    .unwrap();
                // Fills the queue between the two halves of a send, as a second handle can.
                tokio::task::yield_now().await;
                stream.start_send_unpin(item).unwrap();
            }
            timeout(SinkExt::flush(&mut stream)).await.unwrap();
            assert_eq!(probe.calls().len(), 500);

            let probe = Probe::holding_writes();
            let mut stream = probe.stream(1);
            assert!(
                futures::future::poll_fn(|cx| stream.poll_ready_unpin(cx))
                    .now_or_never()
                    .is_some()
            );
            let (_locked, writer) = stream.get_writer().unwrap();
            writer.enqueue(1).unwrap();
            timeout(probe.started.notified()).await;
            stream.start_send_unpin(2).unwrap();
        });
    }

    #[test]
    fn desired_size_drops_synchronously() {
        run(|| async {
            let probe = Probe::default();
            let (_locked, writer) = probe.stream(1).get_writer().unwrap();

            let write = writer.write(1);
            assert_eq!(writer.desired_size(), Some(0));
            assert!(writer.ready().now_or_never().is_none());

            timeout(write).await.unwrap();
            assert_eq!(writer.desired_size(), Some(1));
        });
    }

    #[test]
    fn enqueue_while_closing_is_rejected() {
        run(|| async {
            let probe = Probe::holding_close();
            let mut stream = probe.stream(4);
            let (_locked, writer) = stream.get_writer().unwrap();
            let mut close = Box::pin(writer.close());
            assert!(close.as_mut().now_or_never().is_none());

            assert_eq!(writer.enqueue(1), Err(StreamError::Closing));
            assert_eq!(stream.start_send_unpin(2), Err(StreamError::Closing));

            probe.release_close();
            assert_eq!(timeout(close).await, Ok(()));
        });
    }

    #[test]
    fn poll_close_stops_accepting_writes() {
        run(|| async {
            let probe = Probe::holding_close();
            let mut stream = probe.stream(4);
            let (_locked, writer) = stream.get_writer().unwrap();
            assert!(SinkExt::close(&mut stream).now_or_never().is_none());

            assert_eq!(writer.enqueue(1), Err(StreamError::Closing));
            assert!(timeout(writer.close()).await.is_err());

            probe.release_close();
            assert_eq!(timeout(SinkExt::close(&mut stream)).await, Ok(()));
            assert_eq!(probe.calls(), ["close", "dropped"]);
        });
    }

    #[derive(Clone, Default)]
    struct SlowBytes {
        received: Arc<Mutex<Vec<u8>>>,
        fails: bool,
    }

    impl WritableSink<Vec<u8>> for SlowBytes {
        async fn write(
            &mut self,
            chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            tokio::time::sleep(Duration::from_millis(30)).await;
            if self.fails {
                return Err("disk full".into());
            }
            self.received.lock().unwrap().extend(chunk);
            Ok(())
        }
    }

    #[test]
    fn timed_out_write_all_then_write_all_writes_both() {
        run(|| async {
            let sink = SlowBytes::default();
            let mut stream = WritableStream::builder(sink.clone()).spawn(spawn);

            let limit = Duration::from_millis(5);
            let _ = tokio::time::timeout(limit, stream.write_all(&[1; 100])).await;
            timeout(stream.write_all(&[2; 100])).await.unwrap();
            timeout(AsyncWriteExt::flush(&mut stream)).await.unwrap();

            let expected = [[1; 100], [2; 100]].concat();
            assert_eq!(*sink.received.lock().unwrap(), expected);
        });
    }

    #[test]
    fn failed_async_write_surfaces_on_flush() {
        run(|| async {
            let mut stream = WritableStream::builder(SlowBytes {
                fails: true,
                ..Default::default()
            })
            .spawn(spawn);

            assert_eq!(timeout(stream.write(&[1; 10])).await.unwrap(), 10);
            let error = timeout(AsyncWriteExt::flush(&mut stream))
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "disk full");
            assert!(timeout(stream.write(&[2; 10])).await.is_err());
        });
    }

    #[test]
    fn flush_after_cancelled_flush_covers_new_writes() {
        run(|| async {
            let probe = Probe::holding_writes();
            let mut stream = probe.stream(4);
            timeout(stream.feed(1)).await.unwrap();
            assert!(SinkExt::flush(&mut stream).now_or_never().is_none());
            timeout(stream.feed(2)).await.unwrap();
            timeout(probe.started.notified()).await;
            probe.release_write();
            timeout(probe.started.notified()).await;

            let mut flush = SinkExt::flush(&mut stream);
            assert!((&mut flush).now_or_never().is_none());
            probe.release_write();
            timeout(flush).await.unwrap();
            assert_eq!(probe.calls(), ["write 1", "write 2"]);
        });
    }

    #[test]
    fn flush_after_cancelled_flush_covers_another_handles_write() {
        run(|| async {
            let probe = Probe::holding_writes();
            let mut stream = probe.stream(4);
            timeout(stream.feed(1)).await.unwrap();
            assert!(SinkExt::flush(&mut stream).now_or_never().is_none());
            let (_locked, writer) = stream.get_writer().unwrap();
            writer.enqueue(2).unwrap();

            timeout(probe.started.notified()).await;
            probe.release_write();
            timeout(probe.started.notified()).await;
            let mut flush = SinkExt::flush(&mut stream);
            assert!((&mut flush).now_or_never().is_none());
            probe.release_write();
            timeout(flush).await.unwrap();
            assert_eq!(probe.calls(), ["write 1", "write 2"]);
        });
    }

    struct Huge;

    impl QueuingStrategy<u32> for Huge {
        fn size(&self, _chunk: &u32) -> usize {
            usize::MAX
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    #[test]
    fn huge_sizes_stay_counted() {
        run(|| async {
            let probe = Probe::holding_writes();
            let stream = WritableStream::builder(ProbeSink(probe.clone()))
                .strategy(Huge)
                .spawn(spawn);
            let (_locked, writer) = stream.get_writer().unwrap();
            let (first, second) = (writer.write(1), writer.write(2));
            probe.release_write();
            timeout(first).await.unwrap();
            assert_eq!(writer.desired_size(), Some(0));

            probe.release_write();
            timeout(second).await.unwrap();
            assert_eq!(writer.desired_size(), Some(1));
        });
    }

    /// Reports a larger size on every call, so a size taken twice for one chunk differs.
    struct Growing(AtomicUsize);

    impl QueuingStrategy<u32> for Growing {
        fn size(&self, _chunk: &u32) -> usize {
            self.0.fetch_add(1, Ordering::SeqCst) + 1
        }

        fn high_water_mark(&self) -> usize {
            10
        }
    }

    #[test]
    fn growing_size_does_not_underflow() {
        run(|| async {
            let probe = Probe::holding_writes();
            let stream = WritableStream::builder(ProbeSink(probe.clone()))
                .strategy(Growing(AtomicUsize::new(0)))
                .spawn(spawn);
            let (_locked, writer) = stream.get_writer().unwrap();
            let (first, second, third) = (writer.write(1), writer.write(2), writer.write(3));
            tokio::task::yield_now().await;
            assert_eq!(writer.desired_size(), Some(10 - (1 + 2 + 3)));

            probe.release_write();
            timeout(first).await.unwrap();
            assert_eq!(writer.desired_size(), Some(10 - (2 + 3)));
            probe.release_write();
            timeout(second).await.unwrap();
            probe.release_write();
            timeout(third).await.unwrap();
            assert_eq!(writer.desired_size(), Some(10));
        });
    }

    thread_local! {
        static REENTRANT_WRITER: RefCell<Option<WritableStreamDefaultWriter<u32, ProbeSink>>> =
            const { RefCell::new(None) };
    }

    /// Enqueues a chunk of its own the first time it is asked for a size.
    struct Reentrant;

    impl QueuingStrategy<u32> for Reentrant {
        fn size(&self, _chunk: &u32) -> usize {
            if let Some(writer) = REENTRANT_WRITER.take() {
                writer.enqueue(1).unwrap();
            }
            1
        }

        fn high_water_mark(&self) -> usize {
            4
        }
    }

    #[test]
    fn size_can_write_to_its_own_stream() {
        run(|| async {
            let probe = Probe::default();
            let stream = WritableStream::builder(ProbeSink(probe.clone()))
                .strategy(Reentrant)
                .spawn(spawn);
            let (_locked, writer) = stream.get_writer().unwrap();
            REENTRANT_WRITER.set(Some(writer.clone()));

            timeout(writer.write(2)).await.unwrap();
            assert_eq!(probe.calls(), ["write 1", "write 2"]);
        });
    }
}

mod controller_futures {
    use super::*;

    #[test]
    fn writer_futures_are_spawnable() {
        run(|| async {
            let probe = Probe::holding_writes();
            let (locked, writer) = probe.stream(1).get_writer().unwrap();
            let write = spawn(writer.write(1));
            let ready = spawn(writer.ready());
            let closed = spawn(writer.closed());
            drop((writer, locked));
            probe.release_write();

            assert_eq!(timeout(write).await.unwrap(), Ok(()));
            assert_eq!(timeout(ready).await.unwrap(), Ok(()));
            assert_eq!(
                timeout(closed).await.unwrap(),
                Err(StreamError::TaskDropped)
            );
        });
    }

    /// Writes into its own buffer from inside `with_abort`, then hangs.
    struct Buffering {
        buffer: Vec<u32>,
        entered: Arc<Notify>,
    }

    impl WritableSink<u32> for Buffering {
        async fn write(
            &mut self,
            chunk: u32,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            controller
                .with_abort(async {
                    self.buffer.push(chunk);
                    self.entered.notify_one();
                    std::future::pending().await
                })
                .await
        }
    }

    #[test]
    fn with_abort_borrows_sink_and_returns_reason() {
        run(|| async {
            let entered = Arc::new(Notify::new());
            let stream = WritableStream::builder(Buffering {
                buffer: Vec::new(),
                entered: entered.clone(),
            })
            .spawn(spawn);
            let (_locked, writer) = stream.get_writer().unwrap();
            let write = writer.write(1);
            timeout(entered.notified()).await;

            timeout(writer.abort(Some("stop".into()))).await.unwrap();
            assert_eq!(
                timeout(write).await,
                Err(StreamError::Aborted(Some("stop".into())))
            );
        });
    }

    /// Waits for the abort signal from several tasks at once.
    struct Watching(Arc<Notify>);

    impl WritableSink<u32> for Watching {
        async fn write(
            &mut self,
            _chunk: u32,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            let (woken_tx, mut woken) = tokio::sync::mpsc::unbounded_channel();
            for _ in 0..3 {
                let (controller, woken_tx) = (controller.clone(), woken_tx.clone());
                spawn(async move {
                    controller.abort_future().await;
                    let _ = woken_tx.send(());
                });
            }
            tokio::task::yield_now().await;
            self.0.notify_one();
            for _ in 0..3 {
                woken.recv().await.unwrap();
            }
            Ok(())
        }
    }

    #[test]
    fn all_abort_futures_wake() {
        run(|| async {
            let entered = Arc::new(Notify::new());
            let stream = WritableStream::builder(Watching(entered.clone())).spawn(spawn);
            let (_locked, writer) = stream.get_writer().unwrap();
            let write = writer.write(1);
            timeout(entered.notified()).await;

            timeout(writer.abort(None)).await.unwrap();
            assert_eq!(timeout(write).await, Ok(()));
        });
    }
}

#[test]
fn async_write_keeps_error_kind() {
    struct Full;
    impl WritableSink<Vec<u8>> for Full {
        async fn write(
            &mut self,
            _: Vec<u8>,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into())
        }
    }

    run(|| async {
        let mut stream = WritableStream::builder(Full).spawn(spawn);

        let result = timeout(async {
            futures::AsyncWriteExt::write_all(&mut stream, b"x").await?;
            futures::AsyncWriteExt::flush(&mut stream).await
        })
        .await;

        let error = result.expect_err("the sink failed");
        assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
    });
}

mod waking {
    use super::*;
    use futures::{SinkExt, future::LocalBoxFuture};
    use std::{
        cell::RefCell,
        future::Future,
        task::{Context, Wake, Waker},
    };
    use whatwg_streams::AbortController;

    struct Idle;

    #[allow(
        clippy::manual_noop_waker,
        reason = "`Waker::noop()` has no count of its copies"
    )]
    impl Wake for Idle {
        fn wake(self: Arc<Self>) {}
    }

    /// Polls a future once, drops it, and reports how many copies of its waker are left.
    fn wakers_left_by(future: impl Future) -> usize {
        let idle = Arc::new(Idle);
        {
            let waker = Waker::from(idle.clone());
            let mut future = Box::pin(future);
            let poll = future.as_mut().poll(&mut Context::from_waker(&waker));
            assert!(poll.is_pending());
        }
        Arc::strong_count(&idle) - 1
    }

    #[test]
    fn dropped_waits_leave_no_wakers() {
        run(|| async {
            let (writer, controller) = idle_stream(0).await;
            let left = [
                ("closed", wakers_left_by(writer.closed())),
                ("ready", wakers_left_by(writer.ready())),
                ("abort_future", wakers_left_by(controller.abort_future())),
                (
                    "with_abort",
                    wakers_left_by(controller.with_abort(std::future::pending::<()>())),
                ),
            ];
            assert_eq!(left.map(|(_, count)| count), [0; 4], "{left:?}");

            let signal = AbortController::new().signal();
            assert_eq!(wakers_left_by(signal.aborted_future()), 0);

            let mut stream = WritableStream::builder(ProbeSink(Probe::default()))
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            assert_eq!(wakers_left_by(async move { stream.send(1).await }), 0);
        });
    }

    thread_local! {
        static INLINE_TASK: RefCell<Option<LocalBoxFuture<'static, ()>>> =
            const { RefCell::new(None) };
    }

    /// Polls its task inside `wake()`, as an executor may.
    struct Inline;

    impl Wake for Inline {
        fn wake(self: Arc<Self>) {
            if let Some(mut task) = INLINE_TASK.take() {
                let waker = Waker::from(self);
                if task
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
                {
                    INLINE_TASK.set(Some(task));
                }
            }
        }
    }

    #[test]
    fn waking_may_poll_inline() {
        run(|| async {
            let probe = Probe::default();
            let (_locked, writer) = probe.stream(1).get_writer().unwrap();
            let producer = writer.clone();
            INLINE_TASK.set(Some(Box::pin(async move {
                for chunk in 0..3 {
                    producer.ready().await.unwrap();
                    producer.enqueue(chunk).unwrap();
                }
            })));
            Arc::new(Inline).wake();

            timeout(async {
                while probe.calls().len() < 3 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert_eq!(probe.calls(), ["write 0", "write 1", "write 2"]);
        });
    }
}
