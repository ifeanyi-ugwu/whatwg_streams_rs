//! What a tee does when one branch lags, and what a pipe reports when its signal fires as one of
//! its ends fails.

mod support;

use bytes::Bytes;
use futures::poll;
use std::{
    fmt::Debug,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::SeqCst},
    },
    task::Poll,
};
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    AbortController, AbortSignal, BackpressureMode, ByteStream, CountQueuingStrategy,
    DefaultStream, Locked, QueuingStrategy, ReadableByteSource, ReadableByteStreamController,
    ReadableSource, ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader,
    StreamPipeOptions, StreamResult, StreamTypeMarker, WritableSink, WritableStream,
    WritableStreamDefaultController, streams::readable::TeeSource,
};

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

/// Produces 1, 2, 3 and so on up to `last`, one per pull, and closes with the last.
struct Numbers {
    pulls: Arc<AtomicU32>,
    last: u32,
}

impl ReadableSource<u32> for Numbers {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        let next = self.pulls.fetch_add(1, SeqCst) + 1;
        controller.enqueue(next)?;
        if next == self.last {
            controller.close()?;
        }
        Ok(())
    }
}

impl ReadableByteSource for Numbers {
    async fn pull(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        let next = self.pulls.fetch_add(1, SeqCst) + 1;
        controller.enqueue(vec![next as u8])?;
        if next == self.last {
            controller.close()?;
        }
        Ok(())
    }
}

/// The readers of a tee's two branches, and how often its source has been pulled.
struct Tee<T: Send + 'static, S: StreamTypeMarker> {
    fast: ReadableStreamDefaultReader<T, TeeSource<T>, S, Locked>,
    slow: ReadableStreamDefaultReader<T, TeeSource<T>, S, Locked>,
    pulls: Arc<AtomicU32>,
    chunk: fn(u32) -> T,
}

/// Tees [`Numbers`] up to `last`, which are pulled only when the tee reads.
fn tee_numbers(
    mode: BackpressureMode,
    high_water_mark: usize,
    last: u32,
) -> Tee<u32, DefaultStream> {
    let pulls = Arc::new(AtomicU32::new(0));
    let (fast, slow) = ReadableStream::builder(Numbers {
        pulls: pulls.clone(),
        last,
    })
    .strategy(CountQueuingStrategy::new(0))
    .spawn(spawn)
    .tee()
    .backpressure_mode(mode)
    .strategy(CountQueuingStrategy::new(high_water_mark))
    .spawn(spawn)
    .unwrap();
    Tee {
        fast: fast.get_reader().unwrap().1,
        slow: slow.get_reader().unwrap().1,
        pulls,
        chunk: |n| n,
    }
}

/// The same over a byte stream, whose chunks are one byte each.
fn tee_bytes(mode: BackpressureMode, high_water_mark: usize, last: u32) -> Tee<Bytes, ByteStream> {
    let pulls = Arc::new(AtomicU32::new(0));
    let (fast, slow) = ReadableStream::builder_bytes(Numbers {
        pulls: pulls.clone(),
        last,
    })
    .spawn(spawn)
    .tee()
    .backpressure_mode(mode)
    .strategy(CountQueuingStrategy::new(high_water_mark))
    .spawn(spawn)
    .unwrap();
    Tee {
        fast: fast.get_reader().unwrap().1,
        slow: slow.get_reader().unwrap().1,
        pulls,
        chunk: |n| Bytes::from(vec![n as u8]),
    }
}

/// Both branches together may hold `limit` chunks. The slow one is over its own mark for most of
/// this, and does not ask for a chunk when it takes one.
async fn check_that_room_in_one_branch_serves_the_other<T, S>(tee: Tee<T, S>, limit: u32)
where
    T: Send + PartialEq + Debug + 'static,
    S: StreamTypeMarker,
{
    let Tee {
        fast,
        slow,
        pulls,
        chunk,
    } = tee;
    for n in 1..=limit {
        assert_eq!(timeout(fast.read()).await, Ok(Some(chunk(n))), "{limit}");
    }
    for n in 1..=5 {
        let mut waiting = Box::pin(fast.read());
        assert!(poll!(&mut waiting).is_pending());
        settle().await;
        assert!(poll!(&mut waiting).is_pending(), "no room yet, {limit}");
        assert_eq!(pulls.load(SeqCst), limit + n - 1, "{limit}");

        assert_eq!(timeout(slow.read()).await, Ok(Some(chunk(n))), "{limit}");
        settle().await;
        assert_eq!(
            poll!(&mut waiting),
            Poll::Ready(Ok(Some(chunk(limit + n)))),
            "the slow branch made room, {limit}"
        );
        assert_eq!(pulls.load(SeqCst), limit + n, "one pull for it, {limit}");
    }
}

#[test]
fn aggregate_serves_a_waiting_read_when_the_other_branch_takes_a_chunk() {
    run(|| async {
        for high_water_mark in [1, 2, 3] {
            let limit = 2 * high_water_mark as u32;
            let mode = BackpressureMode::Aggregate;
            let tee = tee_numbers(mode.clone(), high_water_mark, 100);
            check_that_room_in_one_branch_serves_the_other(tee, limit).await;
            let tee = tee_bytes(mode, high_water_mark, 100);
            check_that_room_in_one_branch_serves_the_other(tee, limit).await;
        }
    });
}

// Only a waiting read counts as room here, and for one chunk.
#[test]
fn aggregate_without_queues_needs_only_the_unread_chunk_taken() {
    run(|| async {
        let mode = BackpressureMode::Aggregate;
        check_that_room_in_one_branch_serves_the_other(tee_numbers(mode.clone(), 0, 100), 1).await;
        check_that_room_in_one_branch_serves_the_other(tee_bytes(mode, 0, 100), 1).await;
    });
}

async fn check_that_every_chunk_arrives<T, S>(tee: Tee<T, S>, last: u32)
where
    T: Send + PartialEq + Debug + 'static,
    S: StreamTypeMarker,
{
    for n in 1..=last {
        let expected = Ok(Some((tee.chunk)(n)));
        assert_eq!(timeout(tee.fast.read()).await, expected);
        assert_eq!(timeout(tee.slow.read()).await, expected);
    }
}

// The room in both branches together is more than an `isize` holds.
#[test]
fn aggregate_adds_up_unlimited_high_water_marks() {
    run(|| async {
        let mode = BackpressureMode::Aggregate;
        check_that_every_chunk_arrives(tee_numbers(mode.clone(), usize::MAX, 3), 3).await;
        check_that_every_chunk_arrives(tee_bytes(mode, usize::MAX, 3), 3).await;
    });
}

async fn check_that_a_full_branch_does_not_withhold_the_end<T, S>(tee: Tee<T, S>, last: u32)
where
    T: Send + PartialEq + Debug + 'static,
    S: StreamTypeMarker,
{
    let Tee {
        fast, slow, chunk, ..
    } = tee;
    for n in 1..=last {
        assert_eq!(timeout(fast.read()).await, Ok(Some(chunk(n))), "{last}");
    }
    assert_eq!(timeout(fast.read()).await, Ok(None), "{last}");
    assert_eq!(timeout(fast.closed()).await, Ok(()), "{last}");
    for n in 1..=last {
        assert_eq!(timeout(slow.read()).await, Ok(Some(chunk(n))), "{last}");
    }
    assert_eq!(timeout(slow.read()).await, Ok(None), "{last}");
}

#[test]
fn slowest_consumer_ends_a_branch_that_has_every_chunk() {
    run(|| async {
        for high_water_mark in [1, 3] {
            let last = high_water_mark as u32;
            let mode = BackpressureMode::SlowestConsumer;
            let tee = tee_numbers(mode.clone(), high_water_mark, last);
            check_that_a_full_branch_does_not_withhold_the_end(tee, last).await;
            let tee = tee_bytes(mode, high_water_mark, last);
            check_that_a_full_branch_does_not_withhold_the_end(tee, last).await;
        }
    });
}

// The slow branch holds as many chunks as both may, so there is no room for another.
#[test]
fn aggregate_ends_a_branch_that_has_every_chunk() {
    run(|| async {
        for high_water_mark in [0, 1, 3] {
            let last = (2 * high_water_mark as u32).max(1);
            let mode = BackpressureMode::Aggregate;
            let tee = tee_numbers(mode.clone(), high_water_mark, last);
            check_that_a_full_branch_does_not_withhold_the_end(tee, last).await;
            let tee = tee_bytes(mode, high_water_mark, last);
            check_that_a_full_branch_does_not_withhold_the_end(tee, last).await;
        }
    });
}

// Only another item asked of the iterator tells that there is none, and it may produce one.
#[test]
fn an_end_that_takes_a_pull_to_find_waits_for_room() {
    run(|| async {
        let numbers = (1u32..).take_while(|n| *n <= 3);
        let (fast, slow) = ReadableStream::from_iterator(numbers)
            .spawn(spawn)
            .tee()
            .backpressure_mode(BackpressureMode::SlowestConsumer)
            .strategy(CountQueuingStrategy::new(3))
            .spawn(spawn)
            .unwrap();
        let (_locked, fast) = fast.get_reader().unwrap();
        let (_locked, slow) = slow.get_reader().unwrap();
        for n in 1..=3 {
            assert_eq!(timeout(fast.read()).await, Ok(Some(n)));
        }
        let mut end = Box::pin(fast.read());
        assert!(poll!(&mut end).is_pending());
        settle().await;
        assert!(poll!(&mut end).is_pending(), "the slow branch is full");
        assert_eq!(timeout(slow.read()).await, Ok(Some(1)));
        assert_eq!(timeout(end).await, Ok(None));
    });
}

/// `ready()` asks for a chunk as a read does, under the same limits, and leaves it in the queue.
async fn check_that_ready_fetches_one_chunk<T, S>(tee: Tee<T, S>, needs_both: bool)
where
    T: Send + PartialEq + Debug + 'static,
    S: StreamTypeMarker,
{
    let Tee {
        fast,
        slow,
        pulls,
        chunk,
    } = tee;
    settle().await;
    assert_eq!(pulls.load(SeqCst), 0, "nobody has asked");

    let mut ready = Box::pin(fast.ready());
    assert!(poll!(&mut ready).is_pending());
    settle().await;
    if needs_both {
        assert!(poll!(&mut ready).is_pending(), "only one branch has asked");
        assert_eq!(pulls.load(SeqCst), 0);
        let mut other = Box::pin(slow.ready());
        assert!(poll!(&mut other).is_pending());
        settle().await;
        assert_eq!(poll!(&mut other), Poll::Ready(Ok(())));
    }
    assert_eq!(poll!(&mut ready), Poll::Ready(Ok(())));
    settle().await;
    assert_eq!(pulls.load(SeqCst), 1, "one chunk for it");

    assert_eq!(timeout(fast.read()).await, Ok(Some(chunk(1))));
    assert_eq!(timeout(slow.read()).await, Ok(Some(chunk(1))));
    settle().await;
    assert_eq!(pulls.load(SeqCst), 1);
}

#[test]
fn ready_on_a_branch_without_a_queue_is_demand_in_every_mode() {
    run(|| async {
        for (mode, needs_both) in [
            (BackpressureMode::SpecCompliant, false),
            (BackpressureMode::Unbounded, false),
            (BackpressureMode::Aggregate, false),
            (BackpressureMode::SlowestConsumer, true),
        ] {
            let tee = tee_numbers(mode.clone(), 0, 100);
            check_that_ready_fetches_one_chunk(tee, needs_both).await;
            check_that_ready_fetches_one_chunk(tee_bytes(mode, 0, 100), needs_both).await;
        }
    });
}

async fn check_that_ready_hears_of_room_and_of_the_end<T, S>(tee: Tee<T, S>)
where
    T: Send + PartialEq + Debug + 'static,
    S: StreamTypeMarker,
{
    let Tee {
        fast, slow, chunk, ..
    } = tee;
    // Both branches together may hold 2 chunks, and the slow one holds 1 and 2.
    for n in 1..=2 {
        assert_eq!(timeout(fast.read()).await, Ok(Some(chunk(n))));
    }
    let mut ready = Box::pin(fast.ready());
    assert!(poll!(&mut ready).is_pending());
    settle().await;
    assert!(poll!(&mut ready).is_pending(), "no room yet");
    assert_eq!(timeout(slow.read()).await, Ok(Some(chunk(1))));
    assert_eq!(timeout(ready).await, Ok(()));
    assert_eq!(timeout(fast.read()).await, Ok(Some(chunk(3))));

    // 3 was the last, and the slow branch is full again.
    assert_eq!(timeout(fast.ready()).await, Ok(()));
    assert_eq!(timeout(fast.read()).await, Ok(None));
}

#[test]
fn ready_on_an_aggregate_branch_hears_of_room_and_of_the_end() {
    run(|| async {
        let mode = BackpressureMode::Aggregate;
        check_that_ready_hears_of_room_and_of_the_end(tee_numbers(mode.clone(), 1, 3)).await;
        check_that_ready_hears_of_room_and_of_the_end(tee_bytes(mode, 1, 3)).await;
    });
}

/// A closed stream that still holds 1, 2 and 3, because the reads that took them were dropped.
async fn closed_with_chunks() -> ReadableStream<u32, Numbers, DefaultStream> {
    let source = Numbers {
        pulls: Arc::default(),
        last: 3,
    };
    let (_locked, reader) = ReadableStream::builder(source)
        .spawn(spawn)
        .get_reader()
        .unwrap();
    let mut reads: Vec<_> = (0..3).map(|_| Box::pin(reader.read())).collect();
    for read in &mut reads {
        assert!(poll!(read).is_pending());
    }
    settle().await;
    assert_eq!(timeout(reader.closed()).await, Ok(()));
    // Each one goes back to the front of the queue.
    while let Some(read) = reads.pop() {
        drop(read);
        settle().await;
    }
    drop(reads);
    reader.release_lock()
}

#[test]
fn chunks_left_in_a_closed_source_still_wait_for_room() {
    run(|| async {
        let (fast, slow) = closed_with_chunks()
            .await
            .tee()
            .backpressure_mode(BackpressureMode::SlowestConsumer)
            .spawn(spawn)
            .unwrap();
        let (_locked, fast) = fast.get_reader().unwrap();
        let (_locked, slow) = slow.get_reader().unwrap();
        for n in 1..=3 {
            let mut read = Box::pin(fast.read());
            assert_eq!(timeout(&mut read).await, Ok(Some(n)));
            let mut next = Box::pin(fast.read());
            assert!(poll!(&mut next).is_pending());
            settle().await;
            let end = if n == 3 {
                Poll::Ready(Ok(None))
            } else {
                Poll::Pending
            };
            assert_eq!(poll!(&mut next), end, "the slow branch still holds {n}");
            drop(next);
            assert_eq!(timeout(slow.read()).await, Ok(Some(n)));
        }
        assert_eq!(timeout(slow.read()).await, Ok(None));
    });
}

struct Accepting;

impl<T: Send + 'static> WritableSink<T> for Accepting {
    async fn write(
        &mut self,
        _chunk: T,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Ok(())
    }
}

/// Never produces a chunk, and fails when the signal fires.
struct FailsOnSignal(AbortSignal);

impl ReadableSource<u32> for FailsOnSignal {
    async fn pull(
        &mut self,
        _controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        self.0.aborted_future().await;
        Err("request failed".into())
    }
}

impl ReadableByteSource for FailsOnSignal {
    async fn pull(&mut self, _controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        self.0.aborted_future().await;
        Err("request failed".into())
    }
}

/// Its write goes on until it is let through. The test fails the stream through the controller it
/// captures.
#[derive(Clone, Default)]
struct Writing {
    finish: Arc<Notify>,
    controller: Arc<Mutex<Option<WritableStreamDefaultController>>>,
}

impl Writing {
    fn controller(&self) -> WritableStreamDefaultController {
        let controller = self.controller.lock().unwrap().clone();
        controller.expect("the write has started")
    }
}

impl WritableSink<u32> for Writing {
    async fn write(
        &mut self,
        _chunk: u32,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        *self.controller.lock().unwrap() = Some(controller.clone());
        self.finish.notified().await;
        Ok(())
    }
}

fn with_signal(controller: &AbortController) -> Option<StreamPipeOptions> {
    Some(StreamPipeOptions {
        signal: Some(controller.signal()),
        ..Default::default()
    })
}

/// What a pipe returns once this controller has stopped it.
fn stopped(controller: &AbortController) -> StreamResult<()> {
    Err(controller.signal().reason().expect("aborted with a reason"))
}

#[test]
fn a_fired_signal_outranks_a_source_that_has_failed() {
    run(|| async {
        let controller = AbortController::new();
        controller.abort(Some("stop".into()));
        let source = ReadableStream::builder(FailsOnSignal(controller.signal())).spawn(spawn);
        settle().await;
        let dest = WritableStream::builder(Accepting).spawn(spawn);
        let pipe = source.pipe_to(&dest, with_signal(&controller));
        assert_eq!(timeout(pipe).await, stopped(&controller));

        let source = ReadableStream::builder_bytes(FailsOnSignal(controller.signal())).spawn(spawn);
        let (_locked, reader) = source.get_reader().unwrap();
        // A byte stream does not pull before it is read.
        assert!(timeout(reader.read()).await.is_err());
        let dest = WritableStream::builder(Accepting).spawn(spawn);
        let pipe = reader
            .release_lock()
            .pipe_to(&dest, with_signal(&controller));
        assert_eq!(timeout(pipe).await, stopped(&controller));
    });
}

#[test]
fn a_fired_signal_outranks_a_source_that_fails_on_it() {
    run(|| async {
        let controller = AbortController::new();
        let source = ReadableStream::builder(FailsOnSignal(controller.signal())).spawn(spawn);
        let dest = WritableStream::builder(Accepting).spawn(spawn);
        let stop = async {
            settle().await;
            controller.abort(Some("stop".into()));
        };
        let pipe = source.pipe_to(&dest, with_signal(&controller));
        let (result, ()) = timeout(async { futures::join!(pipe, stop) }).await;
        assert_eq!(result, stopped(&controller));
    });
}

// The pipe has already looked at the signal when it measures a chunk. The signal fires then, and the
// source fails on it before the pipe looks at the source again.
#[test]
fn a_signal_that_fires_while_the_pipe_runs_outranks_the_failure_it_causes() {
    struct StopsWhenMeasured {
        controller: AbortController,
        source: ReadableByteStreamController,
    }
    impl QueuingStrategy<Bytes> for StopsWhenMeasured {
        fn size(&self, _chunk: &Bytes) -> usize {
            self.controller.abort(Some("stop".into()));
            self.source.error("request failed".into()).unwrap();
            1
        }

        fn high_water_mark(&self) -> usize {
            8
        }
    }

    #[derive(Clone, Default)]
    struct Captures(Arc<Mutex<Option<ReadableByteStreamController>>>);
    impl ReadableByteSource for Captures {
        async fn start(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            *self.0.lock().unwrap() = Some(controller.clone());
            controller.enqueue(&b"a"[..])
        }

        async fn pull(
            &mut self,
            _controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    run(|| async {
        let captured = Captures::default();
        let source = ReadableStream::builder_bytes(captured.clone()).spawn(spawn);
        settle().await;
        let controller = AbortController::new();
        let dest = WritableStream::builder(Accepting)
            .strategy(StopsWhenMeasured {
                controller: controller.clone(),
                source: captured.0.lock().unwrap().clone().unwrap(),
            })
            .spawn(spawn);
        let pipe = source.pipe_to(&dest, with_signal(&controller));
        assert_eq!(timeout(pipe).await, stopped(&controller));
    });
}

// The write in the sink is still running, so the destination has not finished failing.
#[test]
fn a_fired_signal_leaves_a_failing_destination_alone() {
    run(|| async {
        let sink = Writing::default();
        let dest = WritableStream::builder(sink.clone()).spawn(spawn);
        let (_locked, writer) = dest.get_writer().unwrap();
        writer.enqueue(1).unwrap();
        settle().await;
        sink.controller().error("disk full".into());
        settle().await;
        writer.release_lock().unwrap();

        let controller = AbortController::new();
        controller.abort(Some("stop".into()));
        let source = ReadableStream::from_vec(vec![1u32]).spawn(spawn);
        let pipe = source.pipe_to(&dest, with_signal(&controller));
        assert_eq!(timeout(pipe).await, stopped(&controller));
        assert!(!sink.controller().is_aborted());
        sink.finish.notify_one();
    });
}

// Without the abort nothing would end the write, and the pipe waits for it.
#[test]
fn a_fired_signal_ends_the_write_of_a_destination_that_has_failed() {
    #[derive(Clone, Default)]
    struct UntilAborted(Arc<Mutex<Option<WritableStreamDefaultController>>>);
    impl WritableSink<u32> for UntilAborted {
        async fn write(
            &mut self,
            _chunk: u32,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.0.lock().unwrap() = Some(controller.clone());
            controller.abort_future().await;
            Err("write stopped".into())
        }
    }

    run(|| async {
        let sink = UntilAborted::default();
        let dest = WritableStream::builder(sink.clone()).spawn(spawn);
        let controller = AbortController::new();
        let source = ReadableStream::from_vec(vec![1u32, 2, 3]).spawn(spawn);
        let mut pipe = Box::pin(source.pipe_to(&dest, with_signal(&controller)));
        for _ in 0..4 {
            assert!(poll!(&mut pipe).is_pending());
            settle().await;
        }

        // The pipe is not polled between the two, so it finds both at once.
        let sink_controller = sink.0.lock().unwrap().clone();
        sink_controller.unwrap().error("disk full".into());
        settle().await;
        controller.abort(Some("stop".into()));
        assert_eq!(timeout(pipe).await, stopped(&controller));
    });
}

#[test]
fn a_fired_signal_outranks_a_destination_error_ahead_of_its_abort() {
    run(|| async {
        let sink = Writing::default();
        let dest = WritableStream::builder(sink.clone()).spawn(spawn);
        let controller = AbortController::new();
        let source = ReadableStream::from_vec(vec![1u32, 2, 3]).spawn(spawn);
        let mut pipe = Box::pin(source.pipe_to(&dest, with_signal(&controller)));
        for _ in 0..4 {
            assert!(poll!(&mut pipe).is_pending());
            settle().await;
        }

        // The destination's task takes the error only after the pipe has asked for the abort.
        sink.controller().error("disk full".into());
        controller.abort(Some("stop".into()));
        assert!(poll!(&mut pipe).is_pending());
        settle().await;
        sink.finish.notify_one();
        assert_eq!(timeout(pipe).await, stopped(&controller));
    });
}

/// Fails in `start()`, which then goes on until it is let through.
struct FailsInStart(Arc<Notify>);

impl ReadableSource<u32> for FailsInStart {
    async fn start(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.error("source".into())
    }
}

impl WritableSink<u32> for FailsInStart {
    async fn start(
        &mut self,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        controller.error("destination".into());
        self.0.notified().await;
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

/// Pipes a source that fails in `start()` into a destination that does too, at once or when both
/// have had time to fail. The destination's `start()` returns at once, or when the pipe has seen
/// both failures.
async fn pipe_between_failed_ends(
    settle_first: bool,
    start_returns_at_once: bool,
    options: StreamPipeOptions,
) -> Result<(), String> {
    let finish = Arc::new(Notify::new());
    if start_returns_at_once {
        finish.notify_one();
    }
    let source = ReadableStream::builder(FailsInStart(Arc::default())).spawn(spawn);
    let dest = WritableStream::builder(FailsInStart(finish.clone())).spawn(spawn);
    if settle_first {
        settle().await;
    }
    let pipe = async { source.pipe_to(&dest, Some(options)).await };
    let finish_start = async {
        settle().await;
        finish.notify_one();
    };
    let (result, ()) = timeout(async { futures::join!(pipe, finish_start) }).await;
    result.map_err(|error| error.to_string())
}

#[test]
fn a_destination_that_is_still_failing_reports_its_own_error() {
    run(|| async {
        for settle_first in [false, true] {
            let result = pipe_between_failed_ends(settle_first, false, Default::default()).await;
            assert_eq!(result, Err("destination".into()), "{settle_first}");

            let options = StreamPipeOptions {
                prevent_abort: true,
                ..Default::default()
            };
            let result = pipe_between_failed_ends(settle_first, false, options).await;
            assert_eq!(result, Err("source".into()), "{settle_first}");
        }
    });
}

// With both streams piped at once, the spec reports the destination's error. Its `start()` runs in
// the constructor, before the pipe, and here it runs in the stream's task, after.
#[test]
fn a_destination_that_has_failed_leaves_the_source_error_to_be_reported() {
    run(|| async {
        for settle_first in [false, true] {
            let result = pipe_between_failed_ends(settle_first, true, Default::default()).await;
            assert_eq!(result, Err("source".into()), "{settle_first}");
        }
    });
}

/// Interleavings that one thread cannot produce.
#[cfg(feature = "send")]
mod on_several_threads {
    use super::*;

    const ROUNDS: usize = 500;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_hears_of_room_made_while_a_read_arrives() {
        for round in 0..ROUNDS {
            let high_water_mark = round % 3;
            let limit = (2 * high_water_mark as u32).max(1);
            let source = Numbers {
                pulls: Arc::default(),
                last: u32::MAX,
            };
            let (fast, slow) = ReadableStream::builder(source)
                .spawn(tokio::spawn)
                .tee()
                .backpressure_mode(BackpressureMode::Aggregate)
                .strategy(CountQueuingStrategy::new(high_water_mark))
                .spawn_parts(tokio::spawn, tokio::spawn, tokio::spawn)
                .unwrap();
            let (_locked, fast) = fast.get_reader().unwrap();
            let (_locked, slow) = slow.get_reader().unwrap();
            for n in 1..=limit {
                assert_eq!(timeout(fast.read()).await, Ok(Some(n)), "{round}");
            }
            let read = tokio::spawn(async move { timeout(fast.read()).await });
            // The slow branch takes this one chunk and no more.
            assert_eq!(timeout(slow.read()).await, Ok(Some(1)), "{round}");
            assert_eq!(read.await.unwrap(), Ok(Some(limit + 1)), "{round}");
        }
    }

    // Whether the failure or the cancel reaches the source first differs from round to round.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_fired_signal_outranks_a_source_that_fails_on_it() {
        for round in 0..ROUNDS * 4 {
            let controller = AbortController::new();
            let options = with_signal(&controller);
            let source =
                ReadableStream::builder(FailsOnSignal(controller.signal())).spawn(tokio::spawn);
            let dest = WritableStream::builder(Accepting).spawn(tokio::spawn);
            let pipe = tokio::spawn(async move { source.pipe_to(&dest, options).await });
            yield_now().await;
            controller.abort(Some("stop".into()));
            assert_eq!(
                timeout(pipe).await.unwrap(),
                stopped(&controller),
                "{round}"
            );
        }
    }
}
