//! What a readable stream does with a chunk it accepted, how iteration ends, and what the
//! ready-made sources take before anyone reads.

mod support;

use futures::{Stream, StreamExt, stream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use support::{run, spawn, timeout};
use tokio::task::yield_now;
use whatwg_streams::{
    BackpressureMode, CountQueuingStrategy, QueuingStrategy, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamResult, StreamTypeMarker,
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
            let (_locked, reader) = stream.get_reader().unwrap();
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
        let (_locked, reader) = stream.get_reader().unwrap();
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

    /// The end belongs to the iteration, and the stream stays errored for everyone else.
    #[test]
    fn a_reader_still_gets_the_error_after_iteration_ended() {
        run(|| async {
            let mut stream = ReadableStream::builder_bytes(Failing).spawn(spawn);
            assert_eq!(items(&mut stream).await, ["source broke"]);
            let (_locked, reader) = stream.get_reader().unwrap();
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

            let (_locked, reader) = stream.get_reader().unwrap();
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

    /// The divergence recorded in `spec-divergences.md`: the spec does not measure this chunk.
    #[test]
    fn a_chunk_for_a_waiting_read_is_measured() {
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
        run(|| async {
            let measured = Arc::new(AtomicUsize::new(0));
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(Counting(measured.clone()))
                .spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let mut read = Box::pin(reader.read());
            assert!(futures::poll!(&mut read).is_pending());
            settle().await;

            let controller = source.controller();
            controller.enqueue(7).unwrap();
            assert_eq!(measured.load(SeqCst), 1);
            assert_eq!(controller.desired_size(), Some(-1));
            assert_eq!(timeout(read).await.unwrap(), Some(7));
            assert_eq!(controller.desired_size(), Some(0));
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

    async fn assert_lazy<Source>(
        taken: Arc<AtomicUsize>,
        stream: ReadableStream<u32, Source, whatwg_streams::DefaultStream>,
    ) {
        settle().await;
        assert_eq!(taken.load(SeqCst), 0, "taken before any read");
        let (_locked, reader) = stream.get_reader().unwrap();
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
            let (_locked, reader) = stream.get_reader().unwrap();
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
            let (_locked, reader) = stream.get_reader().unwrap();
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
            let (_locked, reader) = stream.get_reader().unwrap();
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
                .spawn(spawn)
                .unwrap();
            for branch in [first, second] {
                let (_locked, reader) = branch.get_reader().unwrap();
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
    async fn read_when_ready<T, Source, Kind>(stream: ReadableStream<T, Source, Kind>) -> Vec<T>
    where
        T: Send + 'static,
        Kind: StreamTypeMarker,
    {
        let (_locked, reader) = stream.get_reader().unwrap();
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
            let (_locked, reader) = stream.get_reader().unwrap();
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
            let (_locked, reader) = idle.get_reader().unwrap();
            let (_locked, byte_reader) = idle_bytes.get_reader().unwrap();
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
            let (_locked, reader) = stream.get_reader().unwrap();
            let (_locked, byte_reader) = bytes.get_reader().unwrap();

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
    use std::{
        future::Future,
        pin::Pin,
        task::{Context, Wake, Waker},
    };

    type Cancel = Pin<Box<dyn Future<Output = StreamResult<()>> + Send>>;

    /// Runs `call` and then starts the cancel, from inside the task's poll that wakes it.
    struct CallThenCancel {
        controller: Controller,
        call: fn(&Controller),
        cancel: Mutex<Cancel>,
    }

    impl Wake for CallThenCancel {
        fn wake(self: Arc<Self>) {
            (self.call)(&self.controller);
            let mut cancel = self.cancel.lock().unwrap();
            let mut cx = Context::from_waker(Waker::noop());
            assert!(cancel.as_mut().poll(&mut cx).is_pending());
        }
    }

    /// Returns the outcome of the cancel, and how often the source was cancelled. `queued` chunks
    /// are left in the queue when `call` runs.
    async fn cancel_after(queued: u32, call: fn(&Controller)) -> (StreamResult<()>, usize) {
        let source = Push::default();
        let stream = ReadableStream::builder(source.clone()).spawn(spawn);
        settle().await;
        for chunk in 0..=queued {
            source.controller().enqueue(chunk).unwrap();
        }
        settle().await;
        let (_locked, reader) = stream.get_reader().unwrap();
        let reader = Arc::new(reader);
        let canceller = reader.clone();
        let waker = Arc::new(CallThenCancel {
            controller: source.controller(),
            call,
            cancel: Mutex::new(Box::pin(async move { canceller.cancel(None).await })),
        });
        {
            let task_waker = Waker::from(waker.clone());
            let mut cx = Context::from_waker(&task_waker);
            let mut read = Box::pin(reader.read());
            assert!(read.as_mut().poll(&mut cx).is_pending());
            settle().await;
            assert_eq!(timeout(read).await.unwrap(), Some(0));
        }
        let outcome = timeout(std::future::poll_fn(|cx| {
            waker.cancel.lock().unwrap().as_mut().poll(cx)
        }))
        .await;
        (outcome, source.cancels.load(SeqCst))
    }

    #[test]
    fn an_error_wins_over_a_later_cancel() {
        run(|| async {
            for queued in [0, 1] {
                let error = |controller: &Controller| controller.error("boom".into()).unwrap();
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
    use bytes::BytesMut;

    /// The divergence recorded in `spec-divergences.md`: the spec lends the branch's buffer.
    #[test]
    fn a_byte_tee_lends_its_source_no_buffer() {
        struct Source(Arc<Mutex<Vec<bool>>>);
        impl ReadableByteSource for Source {
            async fn pull(
                &mut self,
                controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                let lent = controller.byob_request().is_some();
                self.0.lock().unwrap().push(lent);
                controller.enqueue(&b"ab"[..])
            }
        }
        run(|| async {
            let lent = Arc::new(Mutex::new(Vec::new()));
            let (branch, _other) = ReadableStream::builder_bytes(Source(lent.clone()))
                .spawn(spawn)
                .tee()
                .spawn(spawn)
                .unwrap();
            let (_locked, reader) = branch.get_byob_reader().unwrap();
            let (_, len) = timeout(reader.read_owned(BytesMut::zeroed(4)))
                .await
                .unwrap();
            assert_eq!(len, 2);
            let lent = lent.lock().unwrap();
            assert!(!lent.is_empty() && !lent.contains(&true));
        });
    }
}
