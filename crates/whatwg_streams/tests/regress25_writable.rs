//! Writable streams that are failing: what settles at once, and what waits for the sink.

mod support;

use futures::{AsyncWriteExt, FutureExt};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use support::{run, spawn, timeout};
use tokio::sync::Notify;
use whatwg_streams::{
    CountQueuingStrategy, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamResult, WritableSink, WritableStream, WritableStreamDefaultController,
    WritableStreamDefaultWriter,
};

/// Records the calls that a [`HeldSink`] gets. Each call named in `held` waits for
/// [`release`](Self::release).
#[derive(Clone, Default)]
struct Probe {
    held: &'static [&'static str],
    gate: Arc<Notify>,
    calls: Arc<Mutex<Vec<String>>>,
    controller: Arc<Mutex<Option<WritableStreamDefaultController>>>,
}

impl Probe {
    fn holding(held: &'static [&'static str]) -> Self {
        Self {
            held,
            ..Self::default()
        }
    }

    /// The writer comes back once the stream's task has nothing left to do by itself.
    async fn writer(&self) -> WritableStreamDefaultWriter<u32> {
        let writer = WritableStream::builder(HeldSink(self.clone()))
            .strategy(CountQueuingStrategy::new(4))
            .spawn(spawn)
            .get_writer();
        settle().await;
        writer
    }

    async fn call(&self, name: &str, call: String) {
        self.calls.lock().unwrap().push(call);
        if self.held.contains(&name) {
            self.gate.notified().await;
        }
    }

    async fn release(&self) {
        self.gate.notify_one();
        settle().await;
    }

    fn error(&self, message: &str) {
        let controller = self.controller.lock().unwrap();
        controller.as_ref().unwrap().error(message.into());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

struct HeldSink(Probe);

impl WritableSink<u32> for HeldSink {
    async fn start(
        &mut self,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        *self.0.controller.lock().unwrap() = Some(controller.clone());
        if self.0.held.contains(&"start") {
            self.0.gate.notified().await;
        }
        Ok(())
    }

    async fn write(
        &mut self,
        chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.0.call("write", format!("write {chunk}")).await;
        Ok(())
    }

    async fn close(self) -> StreamResult<()> {
        self.0.call("close", "close".into()).await;
        Ok(())
    }

    async fn abort(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
        self.0.call("abort", "abort".into()).await;
        Ok(())
    }
}

struct BrokenSource;

impl ReadableSource<u32> for BrokenSource {
    async fn pull(
        &mut self,
        _controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        Err("source".into())
    }
}

/// Lets the stream's task run until it waits for something.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

type Call<'a> = Pin<Box<dyn Future<Output = StreamResult<()>> + 'a>>;

/// Makes the request that an async method sends on its first poll. The call must not have
/// settled by then.
#[track_caller]
fn begin<'a>(call: impl Future<Output = StreamResult<()>> + 'a) -> Call<'a> {
    let mut call: Call<'a> = Box::pin(call);
    assert_pending(&mut call);
    call
}

#[track_caller]
fn assert_pending(call: &mut Call<'_>) {
    let polled = call.as_mut().now_or_never();
    assert!(polled.is_none(), "settled too early with {polled:?}");
}

/// A result with its error as text, because two `StreamError::Other` are never equal.
type Outcome = Result<(), String>;

fn outcome(result: StreamResult<()>) -> Outcome {
    result.map_err(|error| error.to_string())
}

#[track_caller]
fn settled(call: &mut Call<'_>) -> Outcome {
    outcome(call.as_mut().now_or_never().expect("still pending"))
}

fn aborted() -> Outcome {
    failed("stop")
}

fn failed(message: &str) -> Outcome {
    Err(message.into())
}

mod erroring {
    use super::*;

    #[test]
    fn abort_settles_calls_as_the_sink_finishes() {
        run(|| async {
            let probe = Probe::holding(&["write", "abort"]);
            let writer = probe.writer().await;
            let mut running = begin(writer.write(1));
            let mut queued = begin(writer.write(2));
            let mut close = begin(writer.close());
            let mut closed = begin(writer.closed());
            settle().await;

            let mut abort = begin(writer.abort(Some("stop".into())));
            settle().await;
            for call in [&mut running, &mut queued, &mut close, &mut closed] {
                assert_pending(call);
            }

            probe.release().await;
            assert_eq!(settled(&mut running), Ok(()));
            assert_eq!(settled(&mut queued), aborted());
            for call in [&mut close, &mut closed, &mut abort] {
                assert_pending(call);
            }

            probe.release().await;
            assert_eq!(settled(&mut abort), Ok(()));
            assert_eq!(settled(&mut close), aborted());
            assert_eq!(settled(&mut closed), aborted());
            assert_eq!(probe.calls(), ["write 1", "abort"]);
        });
    }

    #[test]
    fn controller_error_settles_calls_after_the_running_write() {
        run(|| async {
            let probe = Probe::holding(&["write"]);
            let writer = probe.writer().await;
            let mut running = begin(writer.write(1));
            let mut queued = begin(writer.write(2));
            let mut closed = begin(writer.closed());
            settle().await;

            probe.error("boom");
            settle().await;
            for call in [&mut running, &mut queued, &mut closed] {
                assert_pending(call);
            }

            probe.release().await;
            assert_eq!(settled(&mut running), Ok(()));
            assert_eq!(settled(&mut queued), failed("boom"));
            assert_eq!(settled(&mut closed), failed("boom"));
            assert_eq!(probe.calls(), ["write 1"]);
        });
    }

    #[test]
    fn new_work_fails_while_the_sink_is_still_running() {
        run(|| async {
            let probe = Probe::holding(&["write"]);
            let writer = probe.writer().await;
            let _running = begin(writer.write(1));
            settle().await;
            probe.error("boom");
            settle().await;

            assert_eq!(writer.desired_size(), None);
            assert_eq!(settled(&mut writer.ready().boxed_local()), failed("boom"));
            assert_eq!(settled(&mut writer.write(2).boxed_local()), failed("boom"));
            assert_eq!(outcome(writer.enqueue(3)), failed("boom"));
            assert_pending(&mut writer.closed().boxed_local());
        });
    }

    #[test]
    fn new_calls_reject_at_once_while_the_sink_aborts() {
        run(|| async {
            let probe = Probe::holding(&["abort"]);
            let writer = probe.writer().await;
            let mut abort = begin(writer.abort(Some("stop".into())));
            settle().await;

            assert_eq!(settled(&mut writer.close().boxed_local()), aborted());
            assert_eq!(settled(&mut writer.write(1).boxed_local()), aborted());
            assert_pending(&mut writer.closed().boxed_local());
            assert_pending(&mut abort);
        });
    }

    #[test]
    fn writes_after_a_queued_close_report_the_abort_once_the_sink_aborts() {
        run(|| async {
            let probe = Probe::holding(&["write", "abort"]);
            let writer = probe.writer().await;
            let _running = begin(writer.write(1));
            let mut close = begin(writer.close());
            settle().await;
            let _abort = begin(writer.abort(Some("stop".into())));
            settle().await;
            assert_eq!(writer.enqueue(2), Err(StreamError::Closing));

            probe.release().await;
            assert_eq!(outcome(writer.enqueue(3)), aborted());
            assert_eq!(settled(&mut writer.close().boxed_local()), aborted());
            assert_pending(&mut close);
        });
    }

    #[test]
    fn close_of_a_failing_stream_waits_for_the_running_write() {
        run(|| async {
            let probe = Probe::holding(&["write"]);
            let writer = probe.writer().await;
            let _running = begin(writer.write(1));
            settle().await;
            probe.error("boom");
            settle().await;

            let mut close = begin(writer.close());
            settle().await;
            assert_pending(&mut close);

            probe.release().await;
            assert_eq!(settled(&mut close), failed("boom"));
            assert_eq!(probe.calls(), ["write 1"]);
        });
    }

    #[test]
    fn abort_during_start_settles_closed_after_it() {
        run(|| async {
            let probe = Probe::holding(&["start"]);
            let writer = probe.writer().await;
            let mut queued = begin(writer.write(1));
            let mut closed = begin(writer.closed());
            let mut abort = begin(writer.abort(Some("stop".into())));
            settle().await;
            assert_eq!(settled(&mut writer.ready().boxed_local()), aborted());
            assert_pending(&mut queued);
            assert_pending(&mut closed);

            probe.release().await;
            assert_eq!(settled(&mut queued), aborted());
            assert_eq!(settled(&mut abort), Ok(()));
            assert_eq!(settled(&mut closed), aborted());
            assert_eq!(probe.calls(), ["abort"]);
        });
    }

    #[test]
    fn a_pipe_reports_the_error_of_a_destination_that_is_still_failing() {
        run(|| async {
            let probe = Probe::holding(&["start"]);
            let mut destination = WritableStream::builder(HeldSink(probe.clone())).spawn(spawn);
            let mut source = ReadableStream::builder(BrokenSource).spawn(spawn);
            settle().await;
            probe.error("destination");
            settle().await;

            let mut pipe = begin(source.pipe_to(&mut destination, None));
            settle().await;
            assert_pending(&mut pipe);

            probe.release().await;
            assert_eq!(settled(&mut pipe), failed("destination"));
        });
    }

    #[test]
    fn a_running_close_that_succeeds_discards_the_error() {
        run(|| async {
            let probe = Probe::holding(&["close"]);
            let writer = probe.writer().await;
            let mut close = begin(writer.close());
            let mut closed = begin(writer.closed());
            settle().await;
            probe.error("boom");
            settle().await;

            assert_eq!(settled(&mut writer.ready().boxed_local()), failed("boom"));
            assert_eq!(writer.desired_size(), None);
            assert_pending(&mut close);
            assert_pending(&mut closed);

            probe.release().await;
            assert_eq!(settled(&mut close), Ok(()));
            assert_eq!(settled(&mut closed), Ok(()));
            assert_eq!(writer.desired_size(), Some(0));
        });
    }

    /// The close replaces the error, and the stream had the last clone of it.
    #[test]
    fn an_error_that_a_close_discards_can_use_the_stream_as_it_drops() {
        thread_local! {
            static WRITER: RefCell<Option<WritableStreamDefaultWriter<u32>>> = const { RefCell::new(None) };
            static CONTROLLER: RefCell<Option<WritableStreamDefaultController>> = const { RefCell::new(None) };
            static SEEN: Cell<Option<isize>> = const { Cell::new(None) };
        }

        #[derive(Debug)]
        struct LooksBack;
        impl std::fmt::Display for LooksBack {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("looks back")
            }
        }
        impl std::error::Error for LooksBack {}
        impl Drop for LooksBack {
            fn drop(&mut self) {
                let size = WRITER.with_borrow(|writer| writer.as_ref().unwrap().desired_size());
                // Does nothing, as the stream has closed, but takes the lock of its failures.
                if let Some(controller) = CONTROLLER.take() {
                    controller.error(StreamError::Aborted);
                }
                SEEN.set(size);
            }
        }

        run(|| async {
            let probe = Probe::holding(&["close"]);
            let writer = probe.writer().await;
            assert!(writer.close().now_or_never().is_none());
            WRITER.set(Some(writer));
            settle().await;
            let controller = probe.controller.lock().unwrap().clone().unwrap();
            CONTROLLER.set(Some(controller.clone()));
            controller.error(StreamError::other(LooksBack));
            settle().await;

            probe.release().await;
            assert_eq!(SEEN.get(), Some(0));
        });
    }

    #[test]
    fn closed_reports_the_error_of_a_stream_whose_task_dies_while_it_fails() {
        run(|| async {
            let probe = Probe::holding(&["write"]);
            let (stream, task) = WritableStream::builder(HeldSink(probe.clone())).prepare();
            let task = spawn(task);
            let writer = stream.get_writer();
            settle().await;
            let running = begin(writer.write(1));
            settle().await;
            probe.error("boom");
            settle().await;
            let closed = begin(writer.closed());

            task.abort();

            assert_eq!(outcome(timeout(closed).await), failed("boom"));
            assert_eq!(outcome(timeout(running).await), failed("boom"));
        });
    }

    /// The task dies with a write running and others behind it, and returns what the write, the
    /// queued write, the flush and the close got. `took_in` lets the task see what `before` did.
    async fn die_with_calls_waiting(before: fn(&Probe), took_in: bool) -> Vec<Outcome> {
        let probe = Probe::holding(&["write"]);
        let (stream, task) = WritableStream::builder(HeldSink(probe.clone())).prepare();
        let task = spawn(task);
        let writer = stream.get_writer();
        settle().await;
        let running = begin(writer.write(1));
        let queued = begin(writer.write(2));
        let flushed = begin(writer.flush());
        let closed = begin(writer.close());
        settle().await;
        before(&probe);
        if took_in {
            settle().await;
        }

        task.abort();

        let mut outcomes = Vec::new();
        for call in [running, queued, flushed, closed] {
            outcomes.push(outcome(timeout(call).await));
        }
        outcomes
    }

    #[test]
    fn every_waiting_call_gets_the_error_that_came_before_the_task_died() {
        run(|| async {
            for took_in in [false, true] {
                let outcomes = die_with_calls_waiting(|probe| probe.error("boom"), took_in).await;
                assert_eq!(outcomes, vec![failed("boom"); 4], "taken in: {took_in}");
            }
        });
    }

    #[test]
    fn every_waiting_call_gets_task_dropped_when_nothing_had_failed_the_stream() {
        run(|| async {
            let outcomes = die_with_calls_waiting(|_| {}, true).await;
            assert_eq!(outcomes, vec![outcome(Err(StreamError::TaskDropped)); 4]);
        });
    }

    struct PanicsInClose;

    impl WritableSink<u32> for PanicsInClose {
        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }

        async fn start(
            &mut self,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }

        async fn close(self) -> StreamResult<()> {
            panic!("the sink panics")
        }
    }

    struct FailsThenPanicsInClose(Option<WritableStreamDefaultController>);

    impl WritableSink<u32> for FailsThenPanicsInClose {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.0 = Some(controller.clone());
            Ok(())
        }

        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }

        async fn close(self) -> StreamResult<()> {
            self.0.expect("set in start").error("boom".into());
            panic!("the sink panics")
        }
    }

    #[test]
    fn a_running_close_gets_the_error_the_sink_raised_before_it_panicked() {
        run(|| async {
            let plain = WritableStream::builder(PanicsInClose).spawn(spawn);
            let closed = timeout(plain.get_writer().close()).await;
            assert_eq!(closed, Err(StreamError::TaskDropped));

            let failed_first = WritableStream::builder(FailsThenPanicsInClose(None)).spawn(spawn);
            let closed = timeout(failed_first.get_writer().close()).await;
            assert_eq!(outcome(closed), failed("boom"));
        });
    }

    #[test]
    fn an_abort_after_a_failure_gets_that_error_when_the_task_dies() {
        run(|| async {
            let probe = Probe::holding(&["write"]);
            let (stream, task) = WritableStream::builder(HeldSink(probe.clone())).prepare();
            let task = spawn(task);
            let writer = stream.get_writer();
            settle().await;
            let running = begin(writer.write(1));
            settle().await;
            probe.error("boom");
            settle().await;
            let aborted = begin(writer.abort(Some("enough".into())));
            settle().await;

            task.abort();

            assert_eq!(outcome(timeout(aborted).await), failed("boom"));
            assert_eq!(outcome(timeout(running).await), failed("boom"));
        });
    }

    #[test]
    fn calls_made_after_the_task_died_get_the_error_that_failed_the_stream() {
        run(|| async {
            let probe = Probe::holding(&["write"]);
            let (stream, task) = WritableStream::builder(HeldSink(probe.clone())).prepare();
            let task = spawn(task);
            let writer = stream.get_writer();
            settle().await;
            probe.error("boom");
            task.abort();
            settle().await;

            assert_eq!(outcome(timeout(writer.write(1)).await), failed("boom"));
            assert_eq!(outcome(timeout(writer.flush()).await), failed("boom"));
            assert_eq!(outcome(timeout(writer.close()).await), failed("boom"));
            assert_eq!(outcome(timeout(writer.abort(None)).await), failed("boom"));
        });
    }

    #[test]
    fn an_abort_the_task_never_took_in_gets_the_earlier_error() {
        run(|| async {
            let probe = Probe::holding(&["write"]);
            let (stream, task) = WritableStream::builder(HeldSink(probe.clone())).prepare();
            let task = spawn(task);
            let writer = stream.get_writer();
            settle().await;
            probe.error("boom");
            let aborted = begin(writer.abort(Some("enough".into())));

            task.abort();

            assert_eq!(outcome(timeout(aborted).await), failed("boom"));
        });
    }

    /// Never returns from `write()`, and hands out its controller.
    struct StuckWrite(Arc<Mutex<Option<WritableStreamDefaultController>>>);

    impl WritableSink<Vec<u8>> for StuckWrite {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.0.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn write(
            &mut self,
            _chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            std::future::pending().await
        }
    }

    #[test]
    fn an_async_write_wait_gets_the_error_and_its_kind_when_the_task_dies() {
        run(|| async {
            for close in [false, true] {
                let controller = Arc::default();
                let sink = StuckWrite(Arc::clone(&controller));
                let (mut stream, task) = WritableStream::builder(sink).prepare();
                let task = spawn(task);
                settle().await;
                timeout(stream.write_all(b"chunk")).await.unwrap();
                let mut waiting = if close {
                    AsyncWriteExt::close(&mut stream).left_future()
                } else {
                    AsyncWriteExt::flush(&mut stream).right_future()
                };
                assert!((&mut waiting).now_or_never().is_none(), "close: {close}");

                let controller = controller.lock().unwrap().take().expect("set in start");
                controller.error(io::Error::new(io::ErrorKind::NotFound, "gone").into());
                task.abort();

                let error = timeout(waiting).await.expect_err("the stream has failed");
                assert_eq!(error.kind(), io::ErrorKind::NotFound, "close: {close}");
                assert_eq!(error.to_string(), "gone", "close: {close}");
            }
        });
    }

    /// The sink never reports on the abort, so its caller is not handed its own reason back.
    #[test]
    fn an_abort_that_failed_the_stream_gets_task_dropped_when_the_task_dies() {
        run(|| async {
            let probe = Probe::holding(&["write"]);
            let (stream, task) = WritableStream::builder(HeldSink(probe.clone())).prepare();
            let task = spawn(task);
            let writer = stream.get_writer();
            settle().await;
            let running = begin(writer.write(1));
            settle().await;
            let aborted = begin(writer.abort(Some("enough".into())));
            let joined = begin(writer.abort(None));
            settle().await;

            task.abort();

            assert_eq!(timeout(aborted).await, Err(StreamError::TaskDropped));
            assert_eq!(outcome(timeout(joined).await), failed("enough"));
            assert_eq!(outcome(timeout(running).await), failed("enough"));
        });
    }
}

mod order {
    use super::*;

    struct RefusingWhenAborted;

    impl WritableSink<u32> for RefusingWhenAborted {
        async fn write(
            &mut self,
            _chunk: u32,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            if controller.signal().aborted() {
                return Err("aborted before the write".into());
            }
            Ok(())
        }
    }

    #[test]
    fn the_abort_signal_fires_after_the_sink_got_an_earlier_write() {
        run(|| async {
            let stream = WritableStream::builder(RefusingWhenAborted).spawn(spawn);
            let writer = stream.get_writer();
            settle().await;

            let write = writer.write(1);
            timeout(writer.abort(None)).await.unwrap();

            assert_eq!(outcome(timeout(write).await), Ok(()));
        });
    }

    #[test]
    fn a_write_to_an_idle_stream_starts_before_a_later_abort() {
        run(|| async {
            let probe = Probe::default();
            let writer = probe.writer().await;

            let first = writer.write(1);
            let second = writer.write(2);
            let abort = timeout(writer.abort(Some("stop".into()))).await;

            assert_eq!(timeout(first).await, Ok(()));
            assert_eq!(outcome(timeout(second).await), aborted());
            assert_eq!(abort, Ok(()));
            assert_eq!(probe.calls(), ["write 1", "abort"]);
        });
    }

    #[test]
    fn a_write_to_an_idle_stream_starts_before_a_later_controller_error() {
        run(|| async {
            let probe = Probe::default();
            let writer = probe.writer().await;

            let write = writer.write(1);
            probe.error("boom");

            assert_eq!(timeout(write).await, Ok(()));
            assert_eq!(outcome(timeout(writer.closed()).await), failed("boom"));
            assert_eq!(probe.calls(), ["write 1"]);
        });
    }

    #[test]
    fn a_close_of_an_idle_stream_starts_before_a_later_abort() {
        run(|| async {
            let probe = Probe::default();
            let writer = probe.writer().await;

            let close = begin(writer.close());
            let abort = timeout(writer.abort(Some("stop".into()))).await;

            assert_eq!(abort, Ok(()));
            assert_eq!(timeout(close).await, Ok(()));
            assert_eq!(timeout(writer.closed()).await, Ok(()));
            assert_eq!(probe.calls(), ["close"]);
        });
    }

    #[test]
    fn a_write_after_an_abort_never_reaches_the_sink() {
        run(|| async {
            let probe = Probe::default();
            let writer = probe.writer().await;

            let abort = begin(writer.abort(Some("stop".into())));
            let write = writer.write(1);

            assert_eq!(outcome(timeout(write).await), aborted());
            assert_eq!(timeout(abort).await, Ok(()));
            assert_eq!(probe.calls(), ["abort"]);
        });
    }

    /// Runs its action when the last waker made from it is gone.
    ///
    /// A channel lets go of the waker of the previous poll once it has found itself empty. The
    /// task reads the channel of failures last, so the action runs after it has read the requests
    /// and before it reads the failures.
    #[cfg(feature = "send")]
    struct OnRelease(Mutex<Option<Box<dyn FnOnce() + Send>>>);

    #[cfg(feature = "send")]
    #[expect(clippy::manual_noop_waker, reason = "what it does is in its `Drop`")]
    impl std::task::Wake for OnRelease {
        fn wake(self: Arc<Self>) {}
    }

    #[cfg(feature = "send")]
    impl Drop for OnRelease {
        fn drop(&mut self) {
            if let Some(action) = self.0.get_mut().unwrap().take() {
                action();
            }
        }
    }

    /// Makes a request and then a failure between the task's reads of the two channels, as another
    /// thread can. Returns the result of the request and the calls that the sink got.
    #[cfg(feature = "send")]
    fn between_reads(
        request: impl FnOnce(&Writer) -> futures::future::BoxFuture<'static, StreamResult<()>>
        + Send
        + 'static,
        failure: impl FnOnce(&Writer, &Probe) + Send + 'static,
    ) -> (Outcome, Vec<String>) {
        use std::task::{Context, Waker};

        let probe = Probe::default();
        let (stream, task) = WritableStream::builder(HeldSink(probe.clone())).prepare();
        let mut task = Box::pin(task);
        let mut poll = |waker: &Waker| {
            let _ = task.as_mut().poll(&mut Context::from_waker(waker));
        };
        let writer = Arc::new(stream.get_writer());
        for _ in 0..5 {
            poll(Waker::noop());
        }

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let sink = probe.clone();
        let _kept = Arc::clone(&writer);
        let action = move || {
            let mut result = request(&writer);
            assert!(result.as_mut().now_or_never().is_none());
            failure(&writer, &sink);
            result_tx.send(result).unwrap();
        };
        poll(&Arc::new(OnRelease(Mutex::new(Some(Box::new(action))))).into());
        assert!(result_rx.try_recv().is_err(), "the action ran too early");
        poll(Waker::noop());
        let result = result_rx.try_recv().expect("the action did not run");
        for _ in 0..5 {
            poll(Waker::noop());
        }
        let result = result.now_or_never().expect("still pending");
        (outcome(result), probe.calls())
    }

    #[cfg(feature = "send")]
    type Writer = Arc<WritableStreamDefaultWriter<u32>>;

    #[cfg(feature = "send")]
    fn abort(writer: &Writer, _probe: &Probe) {
        let _ = writer.abort(Some("stop".into())).now_or_never();
    }

    #[cfg(feature = "send")]
    fn close(writer: &Writer) -> futures::future::BoxFuture<'static, StreamResult<()>> {
        let writer = Arc::clone(writer);
        async move { writer.close().await }.boxed()
    }

    #[cfg(feature = "send")]
    #[test]
    fn a_write_the_task_has_not_read_starts_before_a_later_abort() {
        let (write, calls) = between_reads(|writer| writer.write(1).boxed(), abort);
        assert_eq!(write, Ok(()));
        assert_eq!(calls, ["write 1", "abort"]);
    }

    #[cfg(feature = "send")]
    #[test]
    fn a_close_the_task_has_not_read_starts_before_a_later_abort() {
        let (closed, calls) = between_reads(close, abort);
        assert_eq!(closed, Ok(()));
        assert_eq!(calls, ["close"]);
    }

    #[cfg(feature = "send")]
    #[test]
    fn a_write_the_task_has_not_read_starts_before_a_later_controller_error() {
        let (write, calls) = between_reads(
            |writer| writer.write(1).boxed(),
            |_writer, probe| probe.error("boom"),
        );
        assert_eq!(write, Ok(()));
        assert_eq!(calls, ["write 1"]);
    }

    // Writes and aborts reach the task through different channels, so it can see them in either
    // order.
    #[cfg(feature = "send")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_write_racing_an_abort_settles_as_the_sink_saw_it() {
        for round in 0..5_000 {
            let probe = Probe::default();
            let writer = Arc::new(
                WritableStream::builder(HeldSink(probe.clone()))
                    .spawn(spawn)
                    .get_writer(),
            );
            let aborter = writer.clone();
            let abort = spawn(async move { aborter.abort(Some("stop".into())).await });

            let write = outcome(timeout(writer.write(1)).await);

            assert_eq!(timeout(abort).await.unwrap(), Ok(()), "round {round}");
            assert_eq!(outcome(timeout(writer.closed()).await), aborted());
            let seen = probe.calls().contains(&"write 1".to_string());
            let expected = if seen { Ok(()) } else { aborted() };
            assert_eq!(write, expected, "round {round}");
        }
    }
}

/// A `size()` that panics errors the stream, and the panic comes out of the call that measured.
#[test]
fn a_panic_in_size_fails_the_stream_and_leaves_the_write() {
    struct Panics;

    impl whatwg_streams::QueuingStrategy<u32> for Panics {
        fn size(&self, _chunk: &u32) -> usize {
            panic!("no size")
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    let writes: [fn(&WritableStreamDefaultWriter<u32>); 3] = [
        |writer| drop(writer.write(1)),
        |writer| drop(writer.try_enqueue(1)),
        |writer| drop(writer.enqueue_when_ready(1).now_or_never()),
    ];
    for write in writes {
        run(move || async move {
            let writer = WritableStream::builder(HeldSink(Probe::default()))
                .strategy(Panics)
                .spawn(spawn)
                .get_writer();
            assert!(catch_unwind(AssertUnwindSafe(|| write(&writer))).is_err());
            let error = timeout(writer.closed()).await.unwrap_err();
            assert_eq!(error.to_string(), "the queuing strategy's size() panicked");
        });
    }
}
