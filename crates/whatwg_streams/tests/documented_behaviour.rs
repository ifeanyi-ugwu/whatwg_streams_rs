//! Behaviour that the documentation states and that a user could take for a defect, and divergences from the
//! standard that `docs/explainers/spec-divergences.md` lists.

mod support;

use bytes::BytesMut;
use futures::{FutureExt, poll};
use std::{
    pin::pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering::SeqCst},
    },
};
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    AbortController, CountQueuingStrategy, QueuingStrategy, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamPipeOptions, StreamResult, TransformStream,
    TransformStreamDefaultController, Transformer, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

type Slot<C> = Arc<OnceLock<C>>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

fn text<T: std::fmt::Debug>(result: StreamResult<T>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

#[derive(Clone, Default)]
struct Collect(Arc<Mutex<Vec<u32>>>);

impl WritableSink<u32> for Collect {
    async fn write(
        &mut self,
        chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.0.lock().unwrap().push(chunk);
        Ok(())
    }
}

fn destination_without_room() -> (WritableStream<u32>, Collect) {
    let sink = Collect::default();
    let stream = WritableStream::builder(sink.clone())
        .strategy(CountQueuingStrategy::new(0))
        .spawn(spawn);
    (stream, sink)
}

#[test]
fn a_pipe_into_a_high_water_mark_of_0_never_moves() {
    run(|| async {
        let mut source = ReadableStream::from_iterator(1..).spawn(spawn);
        let (mut destination, sink) = destination_without_room();
        {
            let mut pipe = pin!(source.pipe_to(&mut destination, None));
            for _ in 0..4 {
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
            }
        }
        assert_eq!(*sink.0.lock().unwrap(), []);
        assert_eq!(timeout(source.get_reader().read()).await, Ok(Some(1)));
    });
}

#[test]
fn a_stream_of_nothing_closes_when_it_is_read() {
    run(|| async {
        for mut stream in [
            ReadableStream::<u32>::from_vec(vec![]).spawn(spawn),
            ReadableStream::<u32>::from_iterator([]).spawn(spawn),
        ] {
            let (mut destination, _) = destination_without_room();
            {
                let mut pipe = pin!(stream.pipe_to(&mut destination, None));
                assert!(poll!(&mut pipe).is_pending());
                settle().await;
                assert!(poll!(&mut pipe).is_pending());
            }

            let reader = stream.get_reader();
            let mut closed = pin!(reader.closed());
            settle().await;
            assert!(poll!(&mut closed).is_pending());
            assert_eq!(timeout(reader.read()).await, Ok(None));
            assert_eq!(timeout(closed).await, Ok(()));
        }
        let reader = ReadableStream::<u32>::from_vec(vec![])
            .spawn(spawn)
            .get_reader();
        assert_eq!(timeout(reader.ready()).await, Ok(()));
        assert_eq!(timeout(reader.closed()).await, Ok(()));
    });
}

/// Skips the odd numbers, and returns without a chunk for each of them.
struct Evens {
    pulls: Arc<AtomicU32>,
}

impl ReadableSource<u32> for Evens {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        let n = self.pulls.fetch_add(1, SeqCst) + 1;
        if n.is_multiple_of(2) {
            controller.enqueue(n)?;
        }
        Ok(())
    }
}

#[test]
fn a_pull_without_a_chunk_is_repeated_for_the_next_wait_only() {
    run(|| async {
        let pulls = Arc::new(AtomicU32::new(0));
        let reader = ReadableStream::builder(Evens {
            pulls: pulls.clone(),
        })
        .strategy(CountQueuingStrategy::new(0))
        .spawn(spawn)
        .get_reader();

        let mut first = pin!(reader.read());
        assert!(poll!(&mut first).is_pending());
        settle().await;
        assert!(poll!(&mut first).is_pending());
        assert_eq!(pulls.load(SeqCst), 1);

        let _second = reader.read();
        assert_eq!(timeout(first).await, Ok(Some(2)));
    });
}

#[test]
fn ready_on_a_stream_that_is_closing_or_closed_is_ok() {
    run(|| async {
        let writer = WritableStream::builder(Collect::default())
            .spawn(spawn)
            .get_writer();
        writer.enqueue(1).unwrap();
        let close = writer.close();
        assert_eq!(timeout(writer.ready()).await, Ok(()));
        assert_eq!(writer.enqueue(2), Err(StreamError::Closing));
        timeout(close).await.unwrap();
        assert_eq!(timeout(writer.ready()).await, Ok(()));
        assert_eq!(writer.enqueue(2), Err(StreamError::Closed));
    });
}

/// A source driven from outside, which counts the calls to `cancel`.
#[derive(Clone, Default)]
struct Pushed {
    controller: Slot<ReadableStreamDefaultController<u32>>,
    cancels: Arc<AtomicU32>,
}

impl ReadableSource<u32> for Pushed {
    async fn start(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        let _ = self.controller.set(controller.clone());
        Ok(())
    }

    async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
        self.cancels.fetch_add(1, SeqCst);
        Ok(())
    }
}

/// Holds each write until it is told to finish.
#[derive(Clone, Default)]
struct Held {
    controller: Slot<WritableStreamDefaultController>,
    finish: Arc<Notify>,
}

impl WritableSink<u32> for Held {
    async fn start(
        &mut self,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        let _ = self.controller.set(controller.clone());
        Ok(())
    }

    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.finish.notified().await;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum Then {
    Nothing,
    SignalFires,
    SourceFails,
    SourceCloses,
}

// In the spec the source is cancelled after the write, and each of the other three decides the result.
#[test]
fn a_pipe_stops_as_soon_as_its_destination_fails() {
    run(|| async {
        for then in [
            Then::Nothing,
            Then::SignalFires,
            Then::SourceFails,
            Then::SourceCloses,
        ] {
            let (pushed, held) = (Pushed::default(), Held::default());
            let mut source = ReadableStream::builder(pushed.clone()).spawn(spawn);
            let mut destination = WritableStream::builder(held.clone())
                .strategy(CountQueuingStrategy::new(2))
                .spawn(spawn);
            settle().await;

            let abort = AbortController::new();
            let options = StreamPipeOptions::new()
                .prevent_abort(matches!(then, Then::SourceFails))
                .prevent_close(matches!(then, Then::SourceCloses))
                .signal(abort.signal());
            let mut pipe = pin!(source.pipe_to(&mut destination, Some(options)));
            let input = pushed.controller.get().unwrap();
            input.enqueue(1).unwrap();
            for _ in 0..4 {
                assert!(poll!(&mut pipe).is_pending(), "{then:?}");
                settle().await;
            }

            held.controller.get().unwrap().error("destination".into());
            settle().await;
            assert!(poll!(&mut pipe).is_pending(), "{then:?}");
            settle().await;
            assert_eq!(pushed.cancels.load(SeqCst), 1, "{then:?}");

            match then {
                Then::Nothing => {}
                Then::SignalFires => abort.abort(Some("signal".into())),
                Then::SourceFails => input.error("source".into()),
                Then::SourceCloses => _ = input.close(),
            }
            settle().await;
            held.finish.notify_one();
            assert_eq!(
                text(timeout(pipe).await),
                Err("destination".into()),
                "{then:?}"
            );
        }
    });
}

#[derive(Clone, Default)]
struct Idle(Arc<AtomicU32>);

impl ReadableByteSource for Idle {
    async fn pull(&mut self, _controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        self.0.fetch_add(1, SeqCst);
        Ok(())
    }
}

// In the spec the second BYOB read does not pull.
#[test]
fn each_waiting_byob_read_pulls_an_idle_source() {
    run(|| async {
        let source = Idle::default();
        let reader = ReadableStream::builder_bytes(source.clone())
            .spawn(spawn)
            .get_byob_reader();
        let _first = reader.read_owned(BytesMut::zeroed(3));
        settle().await;
        assert_eq!(source.0.load(SeqCst), 1);
        let _second = reader.read_owned(BytesMut::zeroed(3));
        settle().await;
        assert_eq!(source.0.load(SeqCst), 2);
    });
}

/// Raises an error through its controller in `flush` or `cancel`, unless it is `quiet`, and returns `Ok`
/// when told to.
#[derive(Clone, Default)]
struct RaisesLate {
    controller: Slot<TransformStreamDefaultController<u32>>,
    raise: Arc<Notify>,
    quiet: bool,
    finish: Arc<Notify>,
}

impl RaisesLate {
    async fn end(&self) -> StreamResult<()> {
        self.raise.notified().await;
        if !self.quiet {
            self.controller.get().unwrap().error("late".into());
        }
        self.finish.notified().await;
        Ok(())
    }
}

impl Transformer<u32, u32> for RaisesLate {
    async fn start(
        &mut self,
        controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        let _ = self.controller.set(controller.clone());
        Ok(())
    }

    async fn transform(
        &mut self,
        chunk: u32,
        controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.enqueue(chunk)
    }

    async fn flush(
        &mut self,
        _controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        self.end().await
    }

    async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
        self.end().await
    }
}

// In the spec both calls succeed, because an error does nothing to a readable side that is closed.
#[test]
fn an_error_after_the_cancel_still_fails_a_close_or_an_abort() {
    run(|| async {
        for aborts in [false, true] {
            let transformer = RaisesLate::default();
            let (readable, writable) = TransformStream::builder(transformer.clone())
                .spawn(spawn)
                .split();
            let (reader, writer) = (readable.get_reader(), writable.get_writer());
            settle().await;

            let ending = if aborts {
                writer.abort(None).left_future()
            } else {
                writer.close().right_future()
            };
            settle().await;
            let cancel = reader.cancel(None);
            settle().await;
            transformer.raise.notify_one();
            transformer.finish.notify_one();

            assert_eq!(text(timeout(ending).await), Err("late".into()), "{aborts}");
            assert_eq!(text(timeout(cancel).await), Err("late".into()), "{aborts}");
        }
    });
}

// In the spec the error settles the write and `closed()` at once.
#[test]
fn a_write_that_waits_for_room_waits_for_the_transformers_cancel() {
    run(|| async {
        let transformer = RaisesLate::default();
        let (readable, writable) = TransformStream::builder(transformer.clone())
            .spawn(spawn)
            .split();
        let (reader, writer) = (readable.get_reader(), writable.get_writer());
        settle().await;

        let mut write = pin!(writer.write(1));
        settle().await;
        let cancel = reader.cancel(Some("reason".into()));
        settle().await;
        transformer.raise.notify_one();
        settle().await;
        let mut closed = pin!(writer.closed());
        assert!(poll!(&mut write).is_pending());
        assert!(poll!(&mut closed).is_pending());

        transformer.finish.notify_one();
        assert_eq!(text(timeout(write).await), Err("late".into()));
        assert_eq!(text(timeout(closed).await), Err("late".into()));
        assert_eq!(text(timeout(cancel).await), Err("late".into()));
    });
}

// In the spec the write fails with the reason of the abort too.
#[test]
fn a_write_that_a_cancel_ended_keeps_its_reason_when_an_abort_overlaps() {
    run(|| async {
        let transformer = RaisesLate {
            quiet: true,
            ..Default::default()
        };
        let (readable, writable) = TransformStream::builder(transformer.clone())
            .spawn(spawn)
            .split();
        let (reader, writer) = (readable.get_reader(), writable.get_writer());
        settle().await;

        let write = writer.write(1);
        settle().await;
        let cancel = reader.cancel(Some("cancel".into()));
        settle().await;
        let abort = writer.abort(Some("abort".into()));
        transformer.raise.notify_one();
        transformer.finish.notify_one();

        assert_eq!(text(timeout(write).await), Err("cancel".into()));
        assert_eq!(text(timeout(writer.closed()).await), Err("abort".into()));
        assert_eq!(timeout(cancel).await, Ok(()));
        assert_eq!(timeout(abort).await, Ok(()));
    });
}

type Reenter = fn(&TransformStreamDefaultController<u32>);

/// Calls the stream that it measures, during the first call of `size`.
struct Reentrant {
    controller: Slot<TransformStreamDefaultController<u32>>,
    call: Mutex<Option<Reenter>>,
}

impl QueuingStrategy<u32> for Reentrant {
    fn size(&self, _chunk: &u32) -> usize {
        let call = self.call.lock().unwrap().take();
        if let Some(call) = call {
            call(self.controller.get().unwrap());
        }
        1
    }

    fn high_water_mark(&self) -> usize {
        1
    }
}

struct PassThrough(Slot<TransformStreamDefaultController<u32>>);

impl Transformer<u32, u32> for PassThrough {
    async fn start(
        &mut self,
        controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        let _ = self.0.set(controller.clone());
        Ok(())
    }

    async fn transform(
        &mut self,
        chunk: u32,
        controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.enqueue(chunk)
    }
}

/// Writes 1 through a transform whose readable strategy makes `call`, and returns what the write and
/// two reads give.
async fn write_with(call: Reenter) -> [Result<Option<u32>, String>; 3] {
    let controller = Slot::default();
    let (readable, writable) = TransformStream::builder(PassThrough(controller.clone()))
        .readable_strategy(Reentrant {
            controller,
            call: Mutex::new(Some(call)),
        })
        .spawn(spawn)
        .split();
    let (reader, writer) = (readable.get_reader(), writable.get_writer());
    let write = timeout(writer.write(1)).await.map(|()| None);
    let first = timeout(reader.read()).await;
    let second = timeout(reader.read()).await;
    [text(write), text(first), text(second)]
}

// WPT transform-streams/reentrant-strategies.any.js. In the second and the third case the spec drops the
// chunk and lets the write succeed.
#[test]
fn a_strategy_can_call_the_transform_that_it_measures_for() {
    run(|| async {
        let enqueue = write_with(|controller| controller.enqueue(2).unwrap()).await;
        assert_eq!(enqueue, [Ok(None), Ok(Some(2)), Ok(Some(1))]);

        let terminate = write_with(|controller| controller.terminate()).await;
        assert_eq!(
            terminate,
            [Err(StreamError::Closed.to_string()), Ok(None), Ok(None)]
        );

        let error = write_with(|controller| controller.error("raised".into())).await;
        assert!(error[0].is_err());
        assert_eq!(error[1..], [Err("raised".into()), Err("raised".into())]);
    });
}
