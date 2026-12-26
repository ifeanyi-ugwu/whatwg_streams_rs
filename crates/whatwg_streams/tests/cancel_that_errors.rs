//! `controller.error()` and `terminate()` during a `Transformer::cancel()` reach the writable side
//! at once, however long `cancel()` then takes.

mod support;

use futures::poll;
use std::{
    pin::pin,
    sync::{Arc, Mutex},
};
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    ReadableStreamDefaultReader, StreamError, StreamResult, TransformStream,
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
        let (readable, writable) = TransformStream::builder(self.clone()).spawn(spawn).split();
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
                // A transform() that runs needs a read to have made room for its chunk.
                if stuck_transform {
                    let waiting = reader.read();
                    drop(waiting);
                }
                let write = pin!(writer.write(1));
                settle().await;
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
