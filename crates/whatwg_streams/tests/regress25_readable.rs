//! What a readable stream does with a chunk it accepted, how iteration ends, and what the
//! ready-made sources take before anyone reads.

mod support;

use futures::{FutureExt, Stream, StreamExt, stream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use std::{
    cell::RefCell,
    pin::Pin,
    rc::Rc,
    task::{Context, Wake, Waker},
};
use support::{run, spawn, timeout};
use tokio::task::yield_now;
use whatwg_streams::{
    BackpressureMode, CountQueuingStrategy, QueuingStrategy, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    ReadableStreamDefaultReader, StreamError, StreamResult, StreamTypeMarker,
};

type Controller = ReadableStreamDefaultController<u32>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

/// Enqueues nothing by itself. The test drives it through the controller it captures.
#[derive(Clone, Default)]
struct Push {
    controller: Arc<Mutex<Option<Controller>>>,
    pulls: Arc<AtomicUsize>,
    cancels: Arc<AtomicUsize>,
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

    async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
        self.cancels.fetch_add(1, SeqCst);
        Ok(())
    }
}

mod accepted_chunks {
    use super::*;

    /// Closes the stream from `size()`, between the moment `enqueue()` finds it open and the moment
    /// it adds the chunk.
    struct ClosesStream(Push);

    impl QueuingStrategy<u32> for ClosesStream {
        fn size(&self, _chunk: &u32) -> usize {
            let _ = self.0.controller().close();
            1
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    #[test]
    fn a_chunk_whose_size_call_closes_the_stream_is_refused() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(ClosesStream(source.clone()))
                .spawn(spawn);
            settle().await;
            assert!(source.controller().enqueue(1).is_err());
            assert_eq!(source.controller().desired_size(), Some(0));
            let reader = stream.get_reader();
            assert_eq!(timeout(reader.read()).await.unwrap(), None);
        });
    }

    /// Closes the stream while another thread enqueues. Returns the chunks that were accepted, and
    /// those that the stream then delivered.
    #[cfg(feature = "send")]
    async fn enqueue_against_close(read_waiting: bool) -> (Vec<u32>, Vec<u32>) {
        use std::{sync::Barrier, thread};

        let source = Push::default();
        let stream = ReadableStream::builder(source.clone()).spawn(spawn);
        settle().await;
        let controller = source.controller();
        let reader = stream.get_reader();
        let mut first = Box::pin(reader.read());
        if read_waiting {
            assert!(futures::poll!(&mut first).is_pending());
            settle().await;
        }

        let barrier = Arc::new(Barrier::new(2));
        let producer = thread::spawn({
            let (controller, barrier) = (controller.clone(), barrier.clone());
            move || {
                barrier.wait();
                (0..64)
                    .take_while(|n| controller.enqueue(*n).is_ok())
                    .collect()
            }
        });
        barrier.wait();
        controller.close().unwrap();
        let accepted = producer.join().unwrap();

        let mut delivered = Vec::new();
        delivered.extend(timeout(first).await.unwrap());
        while let Some(chunk) = timeout(reader.read()).await.unwrap() {
            delivered.push(chunk);
        }
        (accepted, delivered)
    }

    #[cfg(feature = "send")]
    #[test]
    fn a_concurrent_close_keeps_every_accepted_chunk() {
        use std::time::{Duration, Instant};

        run(|| async {
            // A loaded machine can take long over each round, and few are needed to hit the race.
            let started = Instant::now();
            for round in 0..500 {
                if started.elapsed() > Duration::from_secs(5) {
                    break;
                }
                let (accepted, delivered) = enqueue_against_close(round % 2 == 0).await;
                assert_eq!(delivered, accepted, "round {round}");
            }
        });
    }
}

mod iteration {
    use super::*;

    struct Failing;

    impl ReadableSource<u32> for Failing {
        async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
            controller.enqueue(1)
        }

        async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
            Err("source broke".into())
        }
    }

    impl ReadableByteSource for Failing {
        async fn pull(
            &mut self,
            _controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            Err("source broke".into())
        }
    }

    /// Drains the stream. The cap stops one that never ends.
    async fn items<T, S>(stream: S) -> Vec<String>
    where
        S: Stream<Item = StreamResult<T>> + Unpin,
        T: std::fmt::Debug,
    {
        let describe = |item: StreamResult<T>| match item {
            Ok(chunk) => format!("{chunk:?}"),
            Err(err) => err.to_string(),
        };
        timeout(stream.map(describe).take(10).collect()).await
    }

    #[test]
    fn default_stream_iteration_ends_after_the_error() {
        run(|| async {
            // At a mark above 0 the pull would fail before the read, and discard the chunk.
            let mut stream = ReadableStream::builder(Failing)
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            assert_eq!(items(&mut stream).await, ["1", "source broke"]);
            assert!(timeout(stream.next()).await.is_none());
        });
    }

    #[test]
    fn byte_stream_iteration_ends_after_the_error() {
        run(|| async {
            let mut stream = ReadableStream::builder_bytes(Failing).spawn(spawn);
            assert_eq!(items(&mut stream).await, ["source broke"]);
            assert!(timeout(stream.next()).await.is_none());
        });
    }

    #[test]
    fn iteration_ends_after_the_task_died() {
        run(|| async {
            let mut stream = ReadableStream::from_vec(vec![1u32]).spawn(drop);
            let dropped = StreamError::TaskDropped.to_string();
            assert_eq!(items(&mut stream).await, [dropped]);
        });
    }

    struct ErrorsThenPanics;

    impl ReadableByteSource for ErrorsThenPanics {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            controller.error("source broke".into());
            panic!("the source panics")
        }
    }

    #[test]
    fn a_cancel_after_the_task_died_gets_the_error_of_a_byte_stream() {
        run(|| async {
            let stream = ReadableStream::builder_bytes(ErrorsThenPanics).spawn(spawn);
            let reader = stream.get_reader();
            let read = timeout(reader.read()).await.map_err(|e| e.to_string());
            assert_eq!(read, Err("source broke".into()));
            settle().await;

            let cancelled = timeout(reader.cancel(None)).await;
            assert_eq!(
                cancelled.map_err(|e| e.to_string()),
                Err("source broke".into())
            );
        });
    }

    /// Keeps its controller, for the test to use.
    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Option<ReadableByteStreamController>>>);

    impl ReadableByteSource for Kept {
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

    #[test]
    fn a_cancel_the_dead_task_had_accepted_gets_the_error_of_a_byte_stream() {
        run(|| async {
            let source = Kept::default();
            let (stream, task) = ReadableStream::builder_bytes(source.clone()).prepare();
            let task = spawn(task);
            let reader = stream.get_reader();
            settle().await;

            let controller = source.0.lock().unwrap().take().expect("set in start");
            controller.error("source broke".into());
            let cancelled = reader.cancel(None);
            task.abort();

            let cancelled = timeout(cancelled).await;
            assert_eq!(
                cancelled.map_err(|e| e.to_string()),
                Err("source broke".into())
            );
        });
    }

    /// The end belongs to the iteration, and the stream stays errored for everyone else.
    #[test]
    fn a_reader_still_gets_the_error_after_iteration_ended() {
        run(|| async {
            let mut stream = ReadableStream::builder_bytes(Failing).spawn(spawn);
            assert_eq!(items(&mut stream).await, ["source broke"]);
            let reader = stream.get_reader();
            let err = timeout(reader.read()).await.unwrap_err();
            assert_eq!(err.to_string(), "source broke");
        });
    }
}

mod sizes {
    use super::*;

    /// Chunk 0 is as large as a chunk can be, and every other one has size 1.
    struct FirstIsHuge;

    impl QueuingStrategy<u32> for FirstIsHuge {
        fn size(&self, chunk: &u32) -> usize {
            if *chunk == 0 { usize::MAX } else { 1 }
        }

        fn high_water_mark(&self) -> usize {
            4
        }
    }

    #[test]
    fn the_queue_total_does_not_wrap() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(FirstIsHuge)
                .spawn(spawn);
            settle().await;
            assert_eq!(source.pulls.load(SeqCst), 1);

            let controller = source.controller();
            controller.enqueue(0).unwrap();
            assert_eq!(controller.desired_size(), Some(isize::MIN));
            controller.enqueue(1).unwrap();
            assert_eq!(controller.desired_size(), Some(isize::MIN));
            settle().await;
            assert_eq!(source.pulls.load(SeqCst), 1, "pulled a queue over its mark");

            let reader = stream.get_reader();
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(0));
            assert_eq!(controller.desired_size(), Some(3));
        });
    }

    #[test]
    fn a_total_past_the_largest_mark_is_negative() {
        struct Unbounded;
        impl QueuingStrategy<u32> for Unbounded {
            fn size(&self, chunk: &u32) -> usize {
                FirstIsHuge.size(chunk)
            }

            fn high_water_mark(&self) -> usize {
                usize::MAX
            }
        }
        run(|| async {
            let source = Push::default();
            let _stream = ReadableStream::builder(source.clone())
                .strategy(Unbounded)
                .spawn(spawn);
            settle().await;
            let controller = source.controller();
            let sizes = [0, 1, 1].map(|chunk| {
                controller.enqueue(chunk).unwrap();
                controller.desired_size()
            });
            assert_eq!(sizes, [Some(0), Some(-1), Some(-2)]);
        });
    }

    #[derive(Clone, Default)]
    struct Counting(Arc<AtomicUsize>);

    impl QueuingStrategy<u32> for Counting {
        fn size(&self, _chunk: &u32) -> usize {
            self.0.fetch_add(1, SeqCst);
            1
        }

        fn high_water_mark(&self) -> usize {
            0
        }
    }

    fn counted() -> (Push, Counting, ReadableStream<u32>) {
        let (source, strategy) = (Push::default(), Counting::default());
        let stream = ReadableStream::builder(source.clone())
            .strategy(strategy.clone())
            .spawn(spawn);
        (source, strategy, stream)
    }

    #[test]
    fn a_chunk_for_a_waiting_read_is_not_measured() {
        run(|| async {
            let (source, strategy, stream) = counted();
            let reader = stream.get_reader();
            settle().await;
            let read = reader.read();

            let controller = source.controller();
            controller.enqueue(7).unwrap();
            assert_eq!(strategy.0.load(SeqCst), 0);
            assert_eq!(controller.desired_size(), Some(0));
            assert_eq!(timeout(read).await.unwrap(), Some(7));
        });
    }

    #[test]
    fn a_read_counts_as_waiting_from_the_call() {
        run(|| async {
            let (source, strategy, stream) = counted();
            settle().await;
            let reader = stream.get_reader();
            // Neither polled nor seen by the stream's task.
            let (first, second) = (reader.read(), reader.read());
            let controller = source.controller();
            controller.enqueue(1).unwrap();
            controller.enqueue(2).unwrap();
            controller.enqueue(3).unwrap();
            assert_eq!(strategy.0.load(SeqCst), 1, "only the chunk that was queued");
            assert_eq!(timeout(second).await.unwrap(), Some(2));
            assert_eq!(timeout(first).await.unwrap(), Some(1));
        });
    }

    #[test]
    fn a_chunk_that_a_dropped_read_gives_back_is_measured_by_the_task() {
        run(|| async {
            let (source, strategy, stream) = counted();
            settle().await;
            let reader = stream.get_reader();
            let read = reader.read();
            let controller = source.controller();
            controller.enqueue(1).unwrap();
            // So that nothing but the drop is left to wake the task.
            settle().await;
            drop(read);
            assert_eq!(strategy.0.load(SeqCst), 0, "not from the drop");
            settle().await;
            assert_eq!(strategy.0.load(SeqCst), 1);
            controller.enqueue(2).unwrap();
            settle().await;
            assert_eq!(strategy.0.load(SeqCst), 2);
            assert_eq!(controller.desired_size(), Some(-2));
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(1));
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(2));
        });
    }

    /// A chunk given back waits for the task to measure it. A read does not wait for that.
    #[test]
    fn a_read_takes_a_chunk_that_has_yet_to_be_measured() {
        run(|| async {
            let (source, strategy, stream) = counted();
            settle().await;
            let reader = stream.get_reader();
            let read = reader.read();
            source.controller().enqueue(1).unwrap();
            drop(read);
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(1));
            assert_eq!(strategy.0.load(SeqCst), 0);
        });
    }

    struct Panics;

    impl QueuingStrategy<u32> for Panics {
        fn size(&self, _chunk: &u32) -> usize {
            panic!("no size")
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    const PANICKED: &str = "the queuing strategy's size() panicked";

    /// Starts a read from inside `size()`.
    struct ReadsFromSize;

    type Reader = ReadableStreamDefaultReader<u32>;
    type Read = Pin<Box<dyn Future<Output = StreamResult<Option<u32>>>>>;

    // A strategy has to be `Send`, and the reader of a stream of `local` and its reads are not.
    thread_local! {
        static READER: RefCell<Option<Rc<Reader>>> = const { RefCell::new(None) };
        static STARTED: RefCell<Option<Read>> = const { RefCell::new(None) };
    }

    impl QueuingStrategy<u32> for ReadsFromSize {
        fn size(&self, _chunk: &u32) -> usize {
            let reader = READER.take().expect("set before the enqueue");
            STARTED.set(Some(Box::pin(reader.read())));
            READER.set(Some(reader));
            1
        }

        fn high_water_mark(&self) -> usize {
            0
        }
    }

    #[test]
    fn a_read_that_starts_inside_size_gets_the_chunk() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(ReadsFromSize)
                .spawn(spawn);
            READER.set(Some(Rc::new(stream.get_reader())));
            settle().await;
            let controller = source.controller();
            controller.enqueue(1).unwrap();
            assert_eq!(controller.desired_size(), Some(0));
            let read = STARTED.take().expect("size() started one");
            assert_eq!(timeout(read).await.unwrap(), Some(1));
            drop(READER.take());
        });
    }

    /// Calls `run` on the reader from inside the first `size()`, which is the one that the stream's
    /// task calls for a returned chunk.
    struct FromSize(fn(&Reader));

    impl QueuingStrategy<u32> for FromSize {
        fn size(&self, _chunk: &u32) -> usize {
            if let Some(reader) = READER.take() {
                (self.0)(&reader);
            }
            1
        }

        fn high_water_mark(&self) -> usize {
            0
        }
    }

    thread_local! {
        static SOURCE: RefCell<Option<Controller>> = const { RefCell::new(None) };
    }

    /// Has the task measure a chunk that went to a read which was then dropped, with `run` called
    /// from that `size()`. Returns the reader.
    async fn while_measuring(run: fn(&Reader)) -> Rc<Reader> {
        let source = Push::default();
        let stream = ReadableStream::builder(source.clone())
            .strategy(FromSize(run))
            .spawn(spawn);
        let reader = Rc::new(stream.get_reader());
        settle().await;
        let first = reader.read();
        SOURCE.set(Some(source.controller()));
        source.controller().enqueue(1).unwrap();
        READER.set(Some(reader.clone()));
        drop(first);
        settle().await;
        reader
    }

    #[test]
    fn a_cancel_while_a_returned_chunk_is_measured_discards_it() {
        run(|| async {
            let reader = while_measuring(|reader| {
                STARTED.set(Some(Box::pin(reader.read())));
                drop(reader.cancel(None));
            })
            .await;
            let read = STARTED.take().expect("size() started one");
            assert_eq!(timeout(read).await, Ok(None));
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    #[test]
    fn a_read_that_follows_an_end_inside_size_gets_that_end() {
        run(|| async {
            let ends: [(End, Result<Option<u32>, String>); 2] = [
                (|reader| drop(reader.cancel(None)), Ok(None)),
                (
                    |_| {
                        SOURCE
                            .take()
                            .expect("set with the reader")
                            .error("boom".into())
                    },
                    Err("boom".into()),
                ),
            ];
            END.set(None);
            for (end, expected) in ends {
                END.set(Some(end));
                let _reader = while_measuring(|reader| {
                    END.take().expect("set before")(reader);
                    STARTED.set(Some(Box::pin(reader.read())));
                })
                .await;
                let read = STARTED.take().expect("size() started one");
                assert_eq!(timeout(read).await.map_err(|e| e.to_string()), expected);
            }
        });
    }

    type End = fn(&Reader);

    thread_local! {
        static END: RefCell<Option<End>> = const { RefCell::new(None) };
    }

    #[test]
    fn no_later_chunk_passes_one_that_is_being_measured() {
        run(|| async {
            let reader = while_measuring(|reader| {
                let controller = SOURCE.take().expect("set with the reader");
                controller.enqueue(2).unwrap();
                STARTED.set(Some(Box::pin(reader.read())));
                controller.close().unwrap();
            })
            .await;
            let read = STARTED.take().expect("size() started one");
            assert_eq!(timeout(read).await, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    // As `WOKEN`: a waker cannot hold a read of `local`.
    thread_local! {
        static DOOMED: RefCell<Option<Read>> = const { RefCell::new(None) };
    }

    /// Drops the next read in line from inside the wake of the one before it.
    struct DropsTheNext;

    impl Wake for DropsTheNext {
        fn wake(self: Arc<Self>) {
            drop(DOOMED.take());
        }
    }

    /// Two reads are given their chunks in one go, and the second is dropped before its chunk has
    /// reached it.
    #[test]
    fn a_chunk_for_a_read_that_is_dropped_before_it_arrives_is_not_lost() {
        run(|| async {
            let reader = while_measuring(|reader| {
                let controller = SOURCE.take().expect("set with the reader");
                controller.enqueue(2).unwrap();
                let mut first = Box::pin(reader.read());
                let waker = Waker::from(Arc::new(DropsTheNext));
                assert!(
                    first
                        .as_mut()
                        .poll(&mut Context::from_waker(&waker))
                        .is_pending()
                );
                STARTED.set(Some(first));
                DOOMED.set(Some(Box::pin(reader.read())));
            })
            .await;
            assert!(
                DOOMED.with_borrow(Option::is_none),
                "the first read was woken"
            );
            let first = STARTED.take().expect("size() started one");
            assert_eq!(timeout(first).await, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
        });
    }

    /// A read that has to wait lets other tasks run, so the count of ready reads starts again.
    #[test]
    fn only_reads_that_are_ready_in_a_row_are_made_to_yield() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone()).spawn(spawn);
            settle().await;
            let reader = stream.get_reader();
            let controller = source.controller();
            for round in 0..3 {
                for chunk in 0..100 {
                    controller.enqueue(chunk).unwrap();
                    let read = reader.read().now_or_never();
                    assert_eq!(read, Some(Ok(Some(chunk))), "round {round}");
                }
                let waiting = reader.read();
                controller.enqueue(100).unwrap();
                assert_eq!(timeout(waiting).await, Ok(Some(100)));
            }
        });
    }

    #[test]
    fn a_close_while_a_chunk_is_measured_waits_for_it() {
        run(|| async {
            let reader = while_measuring(|reader| {
                let controller = SOURCE.take().expect("set with the reader");
                controller.close().unwrap();
                STARTED.set(Some(Box::pin(reader.read())));
            })
            .await;
            let read = STARTED.take().expect("size() started one");
            assert_eq!(timeout(read).await, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    #[test]
    fn a_close_waits_for_a_chunk_that_has_yet_to_be_measured() {
        run(|| async {
            let (source, _, stream) = counted();
            settle().await;
            let reader = stream.get_reader();
            let read = reader.read();
            source.controller().enqueue(1).unwrap();
            drop(read);
            source.controller().close().unwrap();
            let mut closed = Box::pin(reader.closed());
            settle().await;
            assert!(futures::poll!(&mut closed).is_pending());
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            assert_eq!(timeout(closed).await, Ok(()));
        });
    }

    #[test]
    fn the_task_measures_every_returned_chunk_in_turns() {
        run(|| async {
            const RETURNED: u32 = 300;
            let source = Push::default();
            let strategy = Counting::default();
            let (stream, task) = ReadableStream::builder(source.clone())
                .strategy(strategy.clone())
                .prepare();
            let mut task = Box::pin(task);
            assert!(futures::poll!(&mut task).is_pending());
            let reader = stream.get_reader();
            let reads: Vec<_> = (0..RETURNED).map(|_| reader.read()).collect();
            for chunk in 0..RETURNED {
                source.controller().enqueue(chunk).unwrap();
            }
            drop(reads);
            assert!(futures::poll!(&mut task).is_pending());
            let one_turn = strategy.0.load(SeqCst);
            assert!(one_turn < RETURNED as usize, "{one_turn} in one poll");
            spawn(task);
            settle().await;
            assert_eq!(strategy.0.load(SeqCst), RETURNED as usize);
        });
    }

    #[test]
    fn a_chunk_that_goes_back_to_a_closed_stream_is_not_measured() {
        run(|| async {
            let (source, strategy, stream) = counted();
            settle().await;
            let reader = stream.get_reader();
            let read = reader.read();
            source.controller().enqueue(1).unwrap();
            source.controller().close().unwrap();
            drop(read);
            settle().await;
            assert_eq!(strategy.0.load(SeqCst), 0);
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
        });
    }

    // A waker has to be `Send`, which a controller of `local` is not.
    thread_local! {
        static WOKEN: RefCell<Option<Controller>> = const { RefCell::new(None) };
    }

    /// Enqueues from inside the wake of the read that the chunk before went to.
    struct EnqueuesOnWake;

    impl Wake for EnqueuesOnWake {
        fn wake(self: Arc<Self>) {
            let controller = WOKEN.take().expect("woken once");
            controller.enqueue(2).unwrap();
        }
    }

    #[test]
    fn a_waker_that_an_enqueue_runs_can_enqueue() {
        run(|| async {
            let (source, strategy, stream) = counted();
            settle().await;
            let reader = stream.get_reader();
            let mut read = Box::pin(reader.read());
            let controller = source.controller();
            WOKEN.set(Some(controller.clone()));
            let waker = Waker::from(Arc::new(EnqueuesOnWake));
            let mut cx = Context::from_waker(&waker);
            assert!(read.as_mut().poll(&mut cx).is_pending());

            controller.enqueue(1).unwrap();
            assert_eq!(strategy.0.load(SeqCst), 1);
            assert_eq!(timeout(read).await.unwrap(), Some(1));
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(2));
        });
    }

    #[test]
    fn a_panic_in_size_fails_the_stream_and_leaves_enqueue() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(Panics)
                .spawn(spawn);
            let reader = stream.get_reader();
            settle().await;
            let controller = source.controller();
            let enqueue = AssertUnwindSafe(|| controller.enqueue(1));
            assert!(catch_unwind(enqueue).is_err());

            let error = timeout(reader.read()).await.unwrap_err();
            assert_eq!(error.to_string(), PANICKED);
            assert_eq!(timeout(reader.closed()).await, Err(error));
            assert_eq!(controller.desired_size(), None);
        });
    }

    #[test]
    fn a_panic_in_size_for_a_returned_chunk_fails_the_stream() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(Panics)
                .spawn(spawn);
            let reader = stream.get_reader();
            settle().await;
            let read = reader.read();
            source.controller().enqueue(1).unwrap();
            drop(read);
            let error = timeout(reader.closed()).await.unwrap_err();
            assert_eq!(error.to_string(), PANICKED);
            assert_eq!(timeout(reader.read()).await, Err(error.clone()));
            assert_eq!(timeout(reader.cancel(None)).await, Err(error));
        });
    }

    /// Reaches its stream when it is dropped, as an error that holds a controller can.
    #[derive(Debug)]
    struct AsksOnDrop;

    impl std::fmt::Display for AsksOnDrop {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("asks on drop")
        }
    }

    impl std::error::Error for AsksOnDrop {}

    impl Drop for AsksOnDrop {
        fn drop(&mut self) {
            SOURCE.with_borrow(|controller| {
                if let Some(controller) = controller {
                    controller.desired_size();
                }
            });
        }
    }

    /// Each call here drops the error that it was given, or one that it replaces.
    #[test]
    fn an_error_that_the_stream_does_not_keep_drops_outside_its_lock() {
        run(|| async {
            let refusals: [fn(&Controller, &ReadableStream<u32>); 4] = [
                |controller, _| {
                    controller.close().unwrap();
                    controller.error(StreamError::other(AsksOnDrop));
                },
                |controller, _| {
                    controller.error("first".into());
                    controller.error(StreamError::other(AsksOnDrop));
                },
                |controller, stream| {
                    controller.close().unwrap();
                    drop(stream.cancel(Some(StreamError::other(AsksOnDrop))));
                },
                |controller, stream| {
                    controller.error("first".into());
                    drop(stream.cancel(Some(StreamError::other(AsksOnDrop))));
                },
            ];
            for refuse in refusals {
                let source = Push::default();
                let stream = ReadableStream::builder(source.clone()).spawn(spawn);
                settle().await;
                SOURCE.set(Some(source.controller()));
                refuse(&source.controller(), &stream);
                drop(SOURCE.take());
            }
        });
    }
}

mod ready_made_sources {
    use super::*;

    /// Counts the items taken from an iterator of five.
    fn counted() -> (Arc<AtomicUsize>, impl Iterator<Item = u32> + Send + 'static) {
        let taken = Arc::new(AtomicUsize::new(0));
        let count = taken.clone();
        let items = (0..5).inspect(move |_| {
            count.fetch_add(1, SeqCst);
        });
        (taken, items)
    }

    async fn assert_lazy(taken: Arc<AtomicUsize>, stream: ReadableStream<u32>) {
        settle().await;
        assert_eq!(taken.load(SeqCst), 0, "taken before any read");
        let reader = stream.get_reader();
        for expected in 0..2 {
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(expected));
            settle().await;
            assert_eq!(taken.load(SeqCst), expected as usize + 1);
        }
    }

    #[test]
    fn from_iterator_takes_an_item_per_read() {
        run(|| async {
            let (taken, items) = counted();
            assert_lazy(taken, ReadableStream::from_iterator(items).spawn(spawn)).await;
        });
    }

    #[test]
    fn from_stream_takes_an_item_per_read() {
        run(|| async {
            let (taken, items) = counted();
            let stream = ReadableStream::from_stream(stream::iter(items)).spawn(spawn);
            assert_lazy(taken, stream).await;
        });
    }

    #[test]
    fn try_from_stream_takes_an_item_per_read() {
        run(|| async {
            let (taken, items) = counted();
            let items = stream::iter(items.map(Ok::<_, StreamError>));
            assert_lazy(taken, ReadableStream::try_from_stream(items).spawn(spawn)).await;
        });
    }

    /// The items of a `Vec` cannot be watched as they are taken, but the queue can.
    #[test]
    fn from_vec_queues_nothing_before_a_read() {
        run(|| async {
            let stream = ReadableStream::from_vec(vec![1u32]).spawn(spawn);
            let reader = stream.get_reader();
            settle().await;
            assert!(futures::poll!(Box::pin(reader.ready())).is_pending());
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(1));
            assert_eq!(timeout(reader.read()).await.unwrap(), None);
        });
    }

    #[test]
    fn a_known_last_item_closes_the_stream_with_it() {
        run(|| async {
            let stream = ReadableStream::from_vec(vec![1u32, 2]).spawn(spawn);
            let reader = stream.get_reader();
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(1));
            settle().await;
            assert!(futures::poll!(Box::pin(reader.closed())).is_pending());
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(2));
            timeout(reader.closed()).await.unwrap();
            assert_eq!(timeout(reader.read()).await.unwrap(), None);
        });
    }

    /// `Filter` cannot tell that no later item will match, so the end takes one more read.
    #[test]
    fn an_iterator_of_unknown_length_is_not_asked_ahead() {
        run(|| async {
            let (taken, items) = counted();
            let stream = ReadableStream::from_iterator(items.filter(|n| *n < 1)).spawn(spawn);
            let reader = stream.get_reader();
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(0));
            settle().await;
            assert_eq!(taken.load(SeqCst), 1);
            assert!(futures::poll!(Box::pin(reader.closed())).is_pending());
            assert_eq!(timeout(reader.read()).await.unwrap(), None);
        });
    }

    #[test]
    fn a_tee_branch_reaches_the_end_before_the_other_starts() {
        run(|| async {
            let (first, second) = ReadableStream::from_vec(vec![1u32, 2, 3])
                .spawn(spawn)
                .tee()
                .backpressure_mode(BackpressureMode::SlowestConsumer)
                .branch1_strategy(CountQueuingStrategy::new(3))
                .branch2_strategy(CountQueuingStrategy::new(3))
                .spawn(spawn);
            for branch in [first, second] {
                let reader = branch.get_reader();
                for expected in [Some(1), Some(2), Some(3), None] {
                    assert_eq!(timeout(reader.read()).await.unwrap(), expected);
                }
            }
        });
    }

    #[test]
    fn a_strategy_makes_them_read_ahead() {
        run(|| async {
            let (taken, items) = counted();
            let _stream = ReadableStream::from_iterator(items)
                .strategy(CountQueuingStrategy::new(3))
                .spawn(spawn);
            settle().await;
            assert_eq!(taken.load(SeqCst), 3);
        });
    }
}

mod ready {
    use super::*;
    use futures::poll;
    use std::pin::pin;

    /// Reads everything, and waits with `ready()` before each read.
    async fn read_when_ready<T, Kind>(stream: ReadableStream<T, Kind>) -> Vec<T>
    where
        T: Send + 'static,
        Kind: StreamTypeMarker,
    {
        let reader = stream.get_reader();
        let mut chunks = Vec::new();
        loop {
            timeout(reader.ready()).await.unwrap();
            match timeout(reader.read()).await.unwrap() {
                Some(chunk) => chunks.push(chunk),
                None => return chunks,
            }
        }
    }

    /// Enqueues one byte per pull, up to `last`. With `last` at 0 it only counts the pulls.
    struct Bytes {
        next: u8,
        last: u8,
        pulls: Arc<AtomicUsize>,
    }

    impl Bytes {
        fn up_to(last: u8) -> (Arc<AtomicUsize>, Self) {
            let pulls = Arc::new(AtomicUsize::new(0));
            let source = Self {
                next: 1,
                last,
                pulls: pulls.clone(),
            };
            (pulls, source)
        }
    }

    impl ReadableByteSource for Bytes {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            self.pulls.fetch_add(1, SeqCst);
            if self.last == 0 {
                return Ok(());
            }
            if self.next > self.last {
                return controller.close();
            }
            controller.enqueue(vec![self.next])?;
            self.next += 1;
            Ok(())
        }
    }

    #[test]
    fn it_resolves_on_every_ready_made_source() {
        run(|| async {
            let items = || vec![1u32, 2].into_iter();
            let from_vec = ReadableStream::from_vec(vec![1u32, 2]).spawn(spawn);
            assert_eq!(read_when_ready(from_vec).await, [1, 2]);
            let mut left = items();
            let unknown_length = std::iter::from_fn(move || left.next());
            let from_iterator = ReadableStream::from_iterator(unknown_length).spawn(spawn);
            assert_eq!(read_when_ready(from_iterator).await, [1, 2]);
            let from_stream = ReadableStream::from_stream(stream::iter(items())).spawn(spawn);
            assert_eq!(read_when_ready(from_stream).await, [1, 2]);
            let results = stream::iter(items().map(Ok::<_, StreamError>));
            let try_from_stream = ReadableStream::try_from_stream(results).spawn(spawn);
            assert_eq!(read_when_ready(try_from_stream).await, [1, 2]);
        });
    }

    #[test]
    fn it_resolves_on_a_byte_stream_that_does_not_read_ahead() {
        run(|| async {
            let stream = ReadableStream::builder_bytes(Bytes::up_to(2).1).spawn(spawn);
            let chunks = read_when_ready(stream).await;
            assert_eq!(chunks.concat(), [1, 2]);
        });
    }

    #[test]
    fn it_waits_for_a_chunk_that_no_earlier_read_takes() {
        run(|| async {
            let stream = ReadableStream::from_vec(vec![1u32, 2]).spawn(spawn);
            let reader = stream.get_reader();
            let (first, ready) =
                timeout(async { futures::join!(reader.read(), reader.ready()) }).await;
            assert_eq!((first.unwrap(), ready), (Some(1), Ok(())));
            assert_eq!(poll!(pin!(reader.ready())), std::task::Poll::Ready(Ok(())));
            assert_eq!(timeout(reader.read()).await.unwrap(), Some(2));
        });
    }

    #[test]
    fn it_asks_an_idle_source_once() {
        run(|| async {
            let source = Push::default();
            let idle = ReadableStream::builder(source.clone())
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            let (byte_pulls, byte_source) = Bytes::up_to(0);
            let idle_bytes = ReadableStream::builder_bytes(byte_source).spawn(spawn);
            let reader = idle.get_reader();
            let byte_reader = idle_bytes.get_reader();
            let pulls = || (source.pulls.load(SeqCst), byte_pulls.load(SeqCst));
            settle().await;
            {
                // Dropped before the task hears of them.
                assert!(poll!(pin!(reader.ready())).is_pending());
                assert!(poll!(pin!(byte_reader.ready())).is_pending());
                settle().await;
                assert_eq!(pulls(), (0, 0));

                let (mut ready, mut byte_ready) = (pin!(reader.ready()), pin!(byte_reader.ready()));
                for _ in 0..3 {
                    assert!(poll!(&mut ready).is_pending());
                    assert!(poll!(&mut byte_ready).is_pending());
                    settle().await;
                    assert_eq!(pulls(), (1, 1));
                }
            }
            settle().await;
            assert_eq!(pulls(), (1, 1), "a dropped ready() still asks");
        });
    }

    /// The futures are kept, as a `select!` loop or `join!` may do.
    #[test]
    fn once_resolved_it_asks_for_nothing_more() {
        run(|| async {
            let taken = Arc::new(AtomicUsize::new(0));
            let count = taken.clone();
            let items = (0..5u32).inspect(move |_| {
                count.fetch_add(1, SeqCst);
            });
            let stream = ReadableStream::from_iterator(items).spawn(spawn);
            let (byte_pulls, byte_source) = Bytes::up_to(5);
            let bytes = ReadableStream::builder_bytes(byte_source).spawn(spawn);
            let reader = stream.get_reader();
            let byte_reader = bytes.get_reader();

            let (mut ready, mut byte_ready) = (pin!(reader.ready()), pin!(byte_reader.ready()));
            timeout(&mut ready).await.unwrap();
            timeout(&mut byte_ready).await.unwrap();
            settle().await;
            assert_eq!((taken.load(SeqCst), byte_pulls.load(SeqCst)), (1, 1));
            timeout(reader.read()).await.unwrap();
            timeout(byte_reader.read()).await.unwrap();
            settle().await;
            assert_eq!((taken.load(SeqCst), byte_pulls.load(SeqCst)), (1, 1));
        });
    }
}

/// A controller call and a `cancel()` that both come while the stream's task is polling.
#[cfg(feature = "send")]
mod cancel_order {
    use super::*;

    /// Returns the outcome of the cancel, and how often the source was cancelled. `queued` chunks
    /// are left in the queue when `call` runs.
    async fn cancel_after(queued: u32, call: fn(&Controller)) -> (StreamResult<()>, usize) {
        let source = Push::default();
        let stream = ReadableStream::builder(source.clone()).spawn(spawn);
        settle().await;
        for chunk in 0..=queued {
            source.controller().enqueue(chunk).unwrap();
        }
        let reader = stream.get_reader();
        assert_eq!(timeout(reader.read()).await.unwrap(), Some(0));
        call(&source.controller());
        let outcome = timeout(reader.cancel(None)).await;
        (outcome, source.cancels.load(SeqCst))
    }

    #[test]
    fn an_error_wins_over_a_later_cancel() {
        run(|| async {
            for queued in [0, 1] {
                let error = |controller: &Controller| controller.error("boom".into());
                let (outcome, cancels) = cancel_after(queued, error).await;
                assert_eq!(outcome.unwrap_err().to_string(), "boom", "{queued} queued");
                assert_eq!(cancels, 0, "{queued} queued");
            }
        });
    }

    /// With an empty queue the close is already complete. With chunks queued the stream is still
    /// readable, and the cancel reaches the source.
    #[test]
    fn a_close_comes_before_a_later_cancel() {
        run(|| async {
            for (queued, expected_cancels) in [(0, 0), (1, 1)] {
                let close = |controller: &Controller| controller.close().unwrap();
                let (outcome, cancels) = cancel_after(queued, close).await;
                assert_eq!(outcome, Ok(()), "{queued} queued");
                assert_eq!(cancels, expected_cancels, "{queued} queued");
            }
        });
    }
}

mod byte_tee {
    use super::*;
    use bytes::{Bytes, BytesMut};
    use whatwg_streams::{ByobRequest, ByteStream};

    type Branch = ReadableStream<Bytes, ByteStream>;

    /// Produces nothing by itself. The test answers through the controller it captures.
    #[derive(Clone, Default)]
    struct Manual {
        controller: Arc<Mutex<Option<ReadableByteStreamController>>>,
        cancels: Arc<AtomicUsize>,
    }

    impl Manual {
        fn controller(&self) -> ReadableByteStreamController {
            let controller = self.controller.lock().unwrap();
            controller.clone().expect("start() has run")
        }

        /// The buffer that the source has been lent.
        fn request(&self) -> ByobRequest {
            self.controller().byob_request().expect("a buffer is lent")
        }

        fn respond(mut request: ByobRequest, bytes: &[u8]) {
            request[..bytes.len()].copy_from_slice(bytes);
            request.respond(bytes.len()).unwrap();
        }
    }

    impl ReadableByteSource for Manual {
        async fn start(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            *self.controller.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn pull(
            &mut self,
            _controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            Ok(())
        }

        async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
            self.cancels.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    fn tee() -> (Manual, Branch, Branch) {
        let source = Manual::default();
        let (first, second) = ReadableStream::builder_bytes(source.clone())
            .spawn(spawn)
            .tee()
            .spawn(spawn);
        (source, first, second)
    }

    #[test]
    fn what_the_source_writes_into_a_branchs_buffer_reaches_both_branches() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_reader());
            let buf = BytesMut::zeroed(4);
            let address = buf.as_ptr();
            let read = first.read_owned(buf);
            settle().await;
            let request = source.request();
            assert_eq!(request.len(), 4);
            Manual::respond(request, b"ab");
            let buf = timeout(read).await.unwrap();
            assert_eq!((&buf[..], buf.as_ptr()), (&b"ab"[..], address));
            assert_eq!(timeout(second.read()).await.unwrap().unwrap(), "ab");
        });
    }

    #[test]
    fn a_lent_buffer_does_not_cut_a_chunk_that_the_source_enqueues() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_reader());
            let read = first.read_owned(BytesMut::zeroed(2));
            settle().await;
            source.controller().enqueue(&b"abcd"[..]).unwrap();
            assert_eq!(&timeout(read).await.unwrap()[..], b"ab");
            assert_eq!(timeout(second.read()).await.unwrap().unwrap(), "abcd");
            let rest = first.read_owned(BytesMut::zeroed(2));
            assert_eq!(&timeout(rest).await.unwrap()[..], b"cd");
        });
    }

    #[test]
    fn a_source_that_drops_its_request_can_enqueue_instead() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_reader());
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            drop(source.request());
            source.controller().enqueue(&b"ab"[..]).unwrap();
            assert_eq!(&timeout(read).await.unwrap()[..], b"ab");
            assert_eq!(timeout(second.read()).await.unwrap().unwrap(), "ab");
        });
    }

    #[test]
    fn a_read_dropped_while_its_buffer_is_lent_leaves_the_bytes_to_the_next_one() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_reader());
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            let request = source.request();
            drop(read);
            Manual::respond(request, b"ab");
            settle().await;
            let next = first.read_owned(BytesMut::zeroed(4));
            assert_eq!(&timeout(next).await.unwrap()[..], b"ab");
            assert_eq!(timeout(second.read()).await.unwrap().unwrap(), "ab");
        });
    }

    #[test]
    fn cancelling_the_branch_that_lent_leaves_the_bytes_to_the_other() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_reader());
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            let request = source.request();
            timeout(first.cancel(None)).await.unwrap();
            assert!(timeout(read).await.unwrap().is_empty());
            Manual::respond(request, b"ab");
            assert_eq!(timeout(second.read()).await.unwrap().unwrap(), "ab");
            assert_eq!(source.cancels.load(SeqCst), 0);
        });
    }

    #[test]
    fn a_lent_buffer_outlives_the_other_branch() {
        run(|| async {
            let (source, first, second) = tee();
            let first = first.get_byob_reader();
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            let request = source.request();
            drop(second);
            settle().await;
            Manual::respond(request, b"ab");
            assert_eq!(&timeout(read).await.unwrap()[..], b"ab");
        });
    }

    #[test]
    fn cancelling_both_branches_cancels_a_source_that_holds_a_buffer() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_reader());
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            let request = source.request();
            let (one, other) = (first.cancel(None), second.cancel(None));
            let (one, other) = timeout(async { futures::join!(one, other) }).await;
            assert_eq!((one, other), (Ok(()), Ok(())));
            assert!(timeout(read).await.unwrap().is_empty());
            assert_eq!(source.cancels.load(SeqCst), 1);
            drop(request);
        });
    }

    /// The end waits for the buffer, as a read of the source itself would.
    #[test]
    fn a_source_that_closes_while_lent_a_buffer_ends_both_branches_once_it_gives_it_back() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_reader());
            let mut read = std::pin::pin!(first.read_owned(BytesMut::zeroed(4)));
            let mut other = std::pin::pin!(second.read());
            settle().await;
            let request = source.request();
            source.controller().close().unwrap();
            settle().await;
            assert!(futures::poll!(read.as_mut()).is_pending());
            assert!(futures::poll!(other.as_mut()).is_pending());
            request.respond(0).unwrap();
            assert!(timeout(read).await.unwrap().is_empty());
            assert_eq!(timeout(other).await.unwrap(), None);
        });
    }

    #[test]
    fn a_source_error_fails_both_branches_while_it_holds_a_buffer() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_reader());
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            let request = source.request();
            source.controller().error("boom".into());
            assert_eq!(timeout(read).await.unwrap_err().to_string(), "boom");
            assert_eq!(
                timeout(second.read()).await.unwrap_err().to_string(),
                "boom"
            );
            drop(request);
        });
    }

    #[test]
    fn releasing_a_reader_while_its_buffer_is_lent_leaves_the_bytes_in_the_branch() {
        run(|| async {
            let (source, first, _second) = tee();
            let first = first.get_byob_reader();
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            let request = source.request();
            let first = first.release_lock().get_reader();
            assert_eq!(timeout(read).await, Err(StreamError::ReaderReleased));
            Manual::respond(request, b"ab");
            assert_eq!(timeout(first.read()).await.unwrap().unwrap(), "ab");
        });
    }

    #[test]
    fn two_byob_readers_get_the_same_bytes() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_byob_reader(), second.get_byob_reader());
            for bytes in [&b"ab"[..], b"cd"] {
                let one = first.read_owned(BytesMut::zeroed(4));
                let other = second.read_owned(BytesMut::zeroed(4));
                settle().await;
                Manual::respond(source.request(), bytes);
                assert_eq!(&timeout(one).await.unwrap()[..], bytes);
                assert_eq!(&timeout(other).await.unwrap()[..], bytes);
            }
        });
    }

    /// The second read's buffer stays with it until the source asks for one.
    #[test]
    fn a_waiting_read_gets_bytes_that_a_dropped_read_gives_back() {
        run(|| async {
            let (source, first, _second) = tee();
            let first = first.get_byob_reader();
            let dropped = first.read_owned(BytesMut::zeroed(4));
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            source.controller().enqueue(&b"ab"[..]).unwrap();
            settle().await;
            drop(dropped);
            assert_eq!(&timeout(read).await.unwrap()[..], b"ab");
        });
    }

    #[test]
    fn a_read_that_a_cancel_ended_survives_the_release_of_its_reader() {
        run(|| async {
            let (_source, first, _second) = tee();
            let first = first.get_byob_reader();
            let read = first.read_owned(BytesMut::zeroed(4));
            settle().await;
            let cancel = first.cancel(None);
            drop(first.release_lock());
            timeout(cancel).await.unwrap();
            assert!(timeout(read).await.unwrap().is_empty());
        });
    }

    #[test]
    fn a_read_that_begins_while_the_tee_waits_on_the_source_can_be_filled() {
        run(|| async {
            let (source, first, second) = tee();
            let (first, second) = (first.get_reader(), second.get_byob_reader());
            let plain = first.read();
            settle().await;
            assert!(source.controller().byob_request().is_none());
            let read = second.read_owned(BytesMut::zeroed(4));
            settle().await;
            Manual::respond(source.request(), b"ab");
            assert_eq!(&timeout(read).await.unwrap()[..], b"ab");
            assert_eq!(timeout(plain).await.unwrap().unwrap(), "ab");
        });
    }

    #[test]
    fn a_buffer_passes_through_a_tee_of_a_tee() {
        run(|| async {
            let (source, first, second) = tee();
            let (inner, other) = first.tee().spawn(spawn);
            let (inner, other) = (inner.get_byob_reader(), other.get_reader());
            let second = second.get_reader();
            let buf = BytesMut::zeroed(4);
            let address = buf.as_ptr();
            let read = inner.read_owned(buf);
            settle().await;
            drop(source.request());
            Manual::respond(source.request(), b"ab");
            let buf = timeout(read).await.unwrap();
            assert_eq!((&buf[..], buf.as_ptr()), (&b"ab"[..], address));
            assert_eq!(timeout(other.read()).await.unwrap().unwrap(), "ab");
            assert_eq!(timeout(second.read()).await.unwrap().unwrap(), "ab");
        });
    }
}
