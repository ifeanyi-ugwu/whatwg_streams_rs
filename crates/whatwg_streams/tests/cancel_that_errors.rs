//! `controller.error()` and `terminate()` during a `Transformer::cancel()` reach the writable side
//! at once, however long `cancel()` then takes.

mod support;

use futures::poll;
use std::{
    future::Future,
    pin::{Pin, pin},
    sync::{Arc, Mutex},
};
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    CountQueuingStrategy, ReadableStreamDefaultReader, StreamError, StreamResult, TransformStream,
    TransformStreamDefaultController, Transformer, WritableStreamDefaultWriter,
};

type Controller = TransformStreamDefaultController<u32>;

async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

fn message<T: std::fmt::Debug>(result: StreamResult<T>) -> String {
    result.expect_err("expected an error").to_string()
}

#[derive(Clone, Copy, PartialEq)]
enum Raise {
    Nothing,
    Error,
    Terminate,
}

/// Raises what it is told to from inside `cancel()`, then waits to be released.
#[derive(Clone)]
struct Stuck {
    raise: Raise,
    stuck_start: bool,
    /// Once released, `start()` cancels this reader and returns `Err`, so it has failed before the
    /// transform's task hears of the cancel.
    failing_start: Option<Arc<Notify>>,
    reader: Arc<Mutex<Option<ReadableStreamDefaultReader<u32>>>>,
    stuck_transform: bool,
    transforming: Arc<Notify>,
    controller: Arc<Mutex<Option<Controller>>>,
    release: Arc<Notify>,
}

impl Stuck {
    fn new(raise: Raise) -> Self {
        Self {
            raise,
            stuck_start: false,
            failing_start: None,
            reader: Arc::default(),
            stuck_transform: false,
            transforming: Arc::default(),
            controller: Arc::default(),
            release: Arc::default(),
        }
    }

    fn controller(&self) -> Controller {
        self.controller.lock().unwrap().clone().unwrap()
    }

    fn spawn(
        &self,
    ) -> (
        ReadableStreamDefaultReader<u32>,
        WritableStreamDefaultWriter<u32>,
    ) {
        // A transform() runs only for a chunk that the readable side has room for.
        let mark = usize::from(self.stuck_transform);
        let (readable, writable) = TransformStream::builder(self.clone())
            .readable_strategy(CountQueuingStrategy::new(mark))
            .spawn(spawn)
            .split();
        (readable.get_reader(), writable.get_writer())
    }
}

impl Transformer<u32, u32> for Stuck {
    async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
        *self.controller.lock().unwrap() = Some(controller.clone());
        if self.stuck_start {
            std::future::pending::<()>().await;
        }
        if let Some(fail) = &self.failing_start {
            fail.notified().await;
            drop(self.reader.lock().unwrap().as_ref().unwrap().cancel(None));
            return Err("start failed".into());
        }
        Ok(())
    }

    async fn transform(&mut self, _chunk: u32, _controller: &mut Controller) -> StreamResult<()> {
        if self.stuck_transform {
            self.transforming.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
        match self.raise {
            Raise::Nothing => {}
            Raise::Error => self.controller().error("broke".into()),
            Raise::Terminate => self.controller().terminate(),
        }
        self.release.notified().await;
        Ok(())
    }
}

#[test]
fn a_waiting_write_and_closed_fail_while_cancel_still_runs() {
    run(|| async {
        for (raise, expected) in [
            (Raise::Error, "broke"),
            (Raise::Terminate, &*StreamError::Terminated.to_string()),
        ] {
            for stuck_transform in [false, true] {
                let mut transformer = Stuck::new(raise);
                transformer.stuck_transform = stuck_transform;
                let (reader, writer) = transformer.spawn();
                let write = pin!(writer.write(1));
                if stuck_transform {
                    timeout(transformer.transforming.notified()).await;
                } else {
                    settle().await;
                }
                let mut cancelled = pin!(reader.cancel(None));

                assert_eq!(message(timeout(write).await), expected);
                assert_eq!(message(timeout(writer.closed()).await), expected);
                assert!(poll!(&mut cancelled).is_pending());
                transformer.release.notify_one();
                timeout(cancelled).await.ok();
            }
        }
    });
}

#[test]
fn an_error_raised_from_outside_cancel_releases_the_write() {
    run(|| async {
        let transformer = Stuck::new(Raise::Nothing);
        let (reader, writer) = transformer.spawn();
        let mut write = pin!(writer.write(1));
        settle().await;
        let mut cancelled = pin!(reader.cancel(None));
        settle().await;
        assert!(poll!(&mut write).is_pending());

        transformer.controller().error("broke".into());

        assert_eq!(message(timeout(write).await), "broke");
        assert_eq!(message(timeout(writer.closed()).await), "broke");
        assert!(poll!(&mut cancelled).is_pending());
    });
}

#[test]
fn an_abort_that_came_first_stays_the_write_error() {
    run(|| async {
        let transformer = Stuck::new(Raise::Nothing);
        let (reader, writer) = transformer.spawn();
        let mut write = pin!(writer.write(1));
        settle().await;
        let cancelled = pin!(reader.cancel(None));
        settle().await;
        let aborted = writer.abort(Some("abort".into()));
        settle().await;
        assert!(poll!(&mut write).is_pending());

        transformer.controller().error("broke".into());

        assert_eq!(message(timeout(write).await), "abort");
        transformer.release.notify_one();
        assert_eq!(message(timeout(writer.closed()).await), "abort");
        timeout(cancelled).await.ok();
        timeout(aborted).await.ok();
    });
}

#[test]
fn an_abort_that_overlaps_a_quiet_cancel_gives_the_write_its_reason() {
    run(|| async {
        let transformer = Stuck::new(Raise::Nothing);
        let (reader, writer) = transformer.spawn();
        let write = pin!(writer.write(1));
        settle().await;
        let cancelled = pin!(reader.cancel(Some("cancel".into())));
        settle().await;
        let aborted = writer.abort(Some("abort".into()));
        settle().await;
        transformer.release.notify_one();

        assert_eq!(message(timeout(write).await), "abort");
        assert_eq!(message(timeout(writer.closed()).await), "abort");
        timeout(cancelled).await.unwrap();
        timeout(aborted).await.unwrap();
    });
}

#[test]
fn closed_fails_while_cancel_runs_during_start() {
    run(|| async {
        let mut transformer = Stuck::new(Raise::Error);
        transformer.stuck_start = true;
        let (reader, writer) = transformer.spawn();
        settle().await;
        let mut cancelled = pin!(reader.cancel(None));

        assert_eq!(message(timeout(writer.closed()).await), "broke");
        assert!(poll!(&mut cancelled).is_pending());
    });
}

#[test]
fn a_write_made_in_the_same_turn_as_the_cancel_fails_too() {
    run(|| async {
        let transformer = Stuck::new(Raise::Error);
        let (reader, writer) = transformer.spawn();
        settle().await;
        let mut cancelled = pin!(reader.cancel(None));
        // Made before the transform's task hears of the cancel, so nothing has failed it yet.
        let write = writer.write(1);

        assert_eq!(message(timeout(write).await), "broke");
        assert_eq!(message(timeout(writer.closed()).await), "broke");
        assert!(poll!(&mut cancelled).is_pending());
    });
}

#[test]
fn a_write_that_reaches_a_running_cancel_fails_with_its_error() {
    run(|| async {
        let transformer = Stuck::new(Raise::Nothing);
        let (reader, writer) = transformer.spawn();
        settle().await;
        let mut cancelled = pin!(reader.cancel(None));
        settle().await;
        let mut write = pin!(writer.write(1));
        settle().await;
        assert!(poll!(&mut write).is_pending());

        transformer.controller().error("broke".into());

        assert_eq!(message(timeout(write).await), "broke");
        assert_eq!(message(timeout(writer.closed()).await), "broke");
        assert!(poll!(&mut cancelled).is_pending());
    });
}

#[test]
fn a_start_that_fails_during_the_cancel_does_not_hold_the_write() {
    run(|| async {
        let mut transformer = Stuck::new(Raise::Error);
        let fail = Arc::new(Notify::new());
        transformer.failing_start = Some(fail.clone());
        let (reader, writer) = transformer.spawn();
        *transformer.reader.lock().unwrap() = Some(reader);
        let write = pin!(writer.write(1));
        settle().await;
        fail.notify_one();

        assert_eq!(message(timeout(write).await), "broke");
        assert_eq!(message(timeout(writer.closed()).await), "broke");
    });
}

/// How a `transform()` ends once it has cancelled the reader itself, which leaves its result to be
/// seen before the transform's task hears of the cancel.
#[derive(Clone, Copy)]
enum AfterCancel {
    Fails,
    Enqueues,
    /// Enqueues, and returns an error of its own for the refusal.
    EnqueuesAndConverts,
    TerminatesAndFails,
}

/// What `Transformer::cancel()` does.
#[derive(Clone, Copy)]
enum Cancel {
    /// Returns once released.
    Waits,
    Succeeds,
    Fails,
}

#[derive(Clone)]
struct CancelsMidTransform {
    then: AfterCancel,
    on_cancel: Cancel,
    reader: Arc<Mutex<Option<ReadableStreamDefaultReader<u32>>>>,
    release: Arc<Notify>,
    cancel: std::sync::mpsc::Sender<Cancelled>,
}

#[cfg(feature = "send")]
type Cancelled = Pin<Box<dyn Future<Output = StreamResult<()>> + Send>>;
#[cfg(not(feature = "send"))]
type Cancelled = Pin<Box<dyn Future<Output = StreamResult<()>>>>;

impl Transformer<u32, u32> for CancelsMidTransform {
    async fn transform(&mut self, chunk: u32, controller: &mut Controller) -> StreamResult<()> {
        let cancel = self.reader.lock().unwrap().as_ref().unwrap().cancel(None);
        self.cancel.send(Box::pin(cancel)).unwrap();
        match self.then {
            AfterCancel::Fails => Err("bad chunk".into()),
            AfterCancel::Enqueues => controller.enqueue(chunk),
            AfterCancel::EnqueuesAndConverts => controller
                .enqueue(chunk)
                .map_err(|refused| format!("not sent: {refused}").into()),
            AfterCancel::TerminatesAndFails => {
                controller.terminate();
                Err("bad chunk".into())
            }
        }
    }

    async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
        match self.on_cancel {
            Cancel::Waits => self.release.notified().await,
            Cancel::Succeeds => {}
            Cancel::Fails => return Err("cancel failed".into()),
        }
        Ok(())
    }
}

/// Runs a write whose `transform()` cancels the reader, and returns how the write, `closed()` and the
/// cancel ended.
async fn cancel_from_transform(then: AfterCancel, on_cancel: Cancel) -> [StreamResult<()>; 3] {
    let (cancel, cancelled) = std::sync::mpsc::channel();
    let transformer = CancelsMidTransform {
        then,
        on_cancel,
        reader: Arc::default(),
        release: Arc::default(),
        cancel,
    };
    let (readable, writable) = TransformStream::builder(transformer.clone())
        .readable_strategy(CountQueuingStrategy::new(1))
        .spawn(spawn)
        .split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();
    *transformer.reader.lock().unwrap() = Some(reader);
    let write = writer.write(1);
    settle().await;
    let cancel = cancelled.try_recv().expect("transform() ran");
    let mut write = pin!(write);
    // Before `cancel()` is let go, to tell what waited for it from what did not.
    let early = poll!(&mut write);
    transformer.release.notify_one();
    let write = match early {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => timeout(write).await,
    };
    [write, timeout(writer.closed()).await, timeout(cancel).await]
}

// The spec errors the stream with the error of the call, and then fails the cancel with it.
#[test]
fn a_transform_that_fails_just_after_a_cancel_errors_the_stream() {
    run(|| async {
        for result in cancel_from_transform(AfterCancel::Fails, Cancel::Waits).await {
            assert_eq!(message(result), "bad chunk");
        }
    });
}

// The spec's one thread cannot interleave a cancel with a running call, so it never sees this.
#[test]
fn an_enqueue_refused_by_the_cancel_does_not_fail_it() {
    run(|| async {
        for (then, refusal) in [
            (AfterCancel::Enqueues, StreamError::Closed.to_string()),
            (
                AfterCancel::EnqueuesAndConverts,
                format!("not sent: {}", StreamError::Closed),
            ),
        ] {
            let [write, closed, cancel] = cancel_from_transform(then, Cancel::Waits).await;
            assert_eq!(message(write), refusal);
            assert_eq!(closed, Err(StreamError::Canceled));
            assert_eq!(cancel, Ok(()));
        }
    });
}

// The spec settles such a cancel before it hears of the call's failure.
#[test]
fn a_cancel_that_finishes_at_once_keeps_its_own_outcome() {
    run(|| async {
        let [write, closed, cancel] =
            cancel_from_transform(AfterCancel::Fails, Cancel::Succeeds).await;
        assert_eq!(message(write), "bad chunk");
        assert_eq!(closed, Err(StreamError::Canceled));
        assert_eq!(cancel, Ok(()));

        let [write, closed, cancel] =
            cancel_from_transform(AfterCancel::Fails, Cancel::Fails).await;
        assert_eq!(message(write), "bad chunk");
        assert_eq!(message(closed), "cancel failed");
        assert_eq!(message(cancel), "cancel failed");
    });
}

#[test]
fn a_writable_side_that_had_failed_already_gives_the_cancel_its_error() {
    run(|| async {
        let [write, closed, cancel] =
            cancel_from_transform(AfterCancel::TerminatesAndFails, Cancel::Waits).await;
        assert_eq!(message(write), "bad chunk");
        assert_eq!(closed, Err(StreamError::Terminated));
        assert_eq!(cancel, Err(StreamError::Terminated));
    });
}

#[test]
fn a_write_fails_with_the_transforms_error_while_cancel_still_runs() {
    run(|| async {
        let (cancel, cancelled) = std::sync::mpsc::channel();
        let transformer = CancelsMidTransform {
            then: AfterCancel::Fails,
            on_cancel: Cancel::Waits,
            reader: Arc::default(),
            release: Arc::default(),
            cancel,
        };
        let (readable, writable) = TransformStream::builder(transformer.clone())
            .readable_strategy(CountQueuingStrategy::new(1))
            .spawn(spawn)
            .split();
        let (reader, writer) = (readable.get_reader(), writable.get_writer());
        *transformer.reader.lock().unwrap() = Some(reader);
        let write = writer.write(1);

        assert_eq!(message(timeout(write).await), "bad chunk");
        assert_eq!(message(timeout(writer.closed()).await), "bad chunk");
        let mut cancel = cancelled.try_recv().expect("transform() ran");
        assert!(poll!(&mut cancel).is_pending());
    });
}

#[cfg(feature = "send")]
#[test]
fn a_cancel_on_another_thread_succeeds_while_transform_enqueues() {
    /// Says that it runs, then enqueues until that fails.
    struct Flood(std::sync::mpsc::Sender<()>, bool);
    impl Transformer<u32, u32> for Flood {
        async fn transform(&mut self, chunk: u32, controller: &mut Controller) -> StreamResult<()> {
            self.0.send(()).unwrap();
            loop {
                let sent = controller.enqueue(chunk);
                if self.1 {
                    sent.map_err(|refused| StreamError::from(format!("not sent: {refused}")))?;
                } else {
                    sent?;
                }
            }
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for round in 0..500 {
            let (running, ran) = std::sync::mpsc::channel();
            let flood = Flood(running, round % 2 == 1);
            let (readable, writable) = TransformStream::builder(flood)
                .readable_strategy(CountQueuingStrategy::new(1))
                .spawn_parts(spawn, spawn, spawn)
                .split();
            let (reader, writer) = (readable.get_reader(), writable.get_writer());
            let write = writer.write(1);
            ran.recv().unwrap();
            assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
            assert!(timeout(write).await.is_err());
        }
    });
}
