//! Lifecycle of the default readable stream: what a controller call, a dropped future, a
//! dropped handle or a dead task leaves behind.

mod support;

use futures::{StreamExt, poll};
use std::{
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
};
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    BackpressureMode, ByteStream, CountQueuingStrategy, DefaultStream, QueuingStrategy,
    ReadableByteSource, ReadableByteStreamController, ReadableSource, ReadableStream,
    ReadableStreamDefaultController, StreamError, StreamResult, TransformStream,
    TransformStreamDefaultController, Transformer,
};

type Controller = ReadableStreamDefaultController<u32>;
type Captured = Arc<Mutex<Option<Controller>>>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

fn message<T: std::fmt::Debug>(result: StreamResult<T>) -> String {
    result.expect_err("expected an error").to_string()
}

/// Enqueues nothing by itself. The test drives it through the controller it captures.
#[derive(Clone, Default)]
struct Push {
    controller: Captured,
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

mod sizes {
    use super::*;

    struct Fill {
        enqueued: Arc<AtomicUsize>,
        in_start: bool,
    }

    impl Fill {
        fn fill(&self, controller: &Controller) -> StreamResult<()> {
            // The cap stops a stale size from exhausting memory.
            while controller.desired_size().unwrap_or(0) > 0 && self.enqueued.load(SeqCst) < 10_000
            {
                controller.enqueue(0)?;
                self.enqueued.fetch_add(1, SeqCst);
            }
            Ok(())
        }
    }

    impl ReadableSource<u32> for Fill {
        async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
            if self.in_start {
                self.fill(controller)?;
            }
            Ok(())
        }

        async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
            self.fill(controller)
        }
    }

    #[test]
    fn fill_to_desired_size_terminates() {
        run(|| async {
            for in_start in [false, true] {
                let enqueued = Arc::new(AtomicUsize::new(0));
                let _stream = ReadableStream::builder(Fill {
                    enqueued: enqueued.clone(),
                    in_start,
                })
                .strategy(CountQueuingStrategy::new(3))
                .spawn(spawn);
                settle().await;
                assert_eq!(enqueued.load(SeqCst), 3, "in_start: {in_start}");
            }
        });
    }

    #[test]
    fn desired_size_drops_with_each_enqueue() {
        run(|| async {
            let source = Push::default();
            let _stream = ReadableStream::builder(source.clone()).spawn(spawn);
            settle().await;
            let controller = source.controller();
            let mut sizes = vec![controller.desired_size()];
            for chunk in 0..3 {
                controller.enqueue(chunk).unwrap();
                sizes.push(controller.desired_size());
            }
            assert_eq!(sizes, [Some(1), Some(0), Some(-1), Some(-2)]);
        });
    }

    #[test]
    fn growing_size_does_not_underflow() {
        struct Growing(AtomicUsize);
        impl QueuingStrategy<u32> for Growing {
            fn size(&self, _chunk: &u32) -> usize {
                self.0.fetch_add(1, SeqCst) * 5 + 1
            }
            fn high_water_mark(&self) -> usize {
                1
            }
        }

        run(|| async {
            let stream = ReadableStream::from_vec(vec![1u32, 2, 3])
                .strategy(Growing(AtomicUsize::new(0)))
                .spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            settle().await;
            for expected in [Some(1), Some(2), Some(3), None] {
                assert_eq!(timeout(reader.read()).await, Ok(expected));
            }
        });
    }

    #[test]
    fn size_can_enqueue_on_its_own_stream() {
        struct Reentrant {
            controller: Captured,
            entered: AtomicUsize,
        }
        impl QueuingStrategy<u32> for Reentrant {
            fn size(&self, _chunk: &u32) -> usize {
                if self.entered.fetch_add(1, SeqCst) == 0 {
                    let controller = self.controller.lock().unwrap().clone().unwrap();
                    controller.enqueue(99).unwrap();
                }
                1
            }
            fn high_water_mark(&self) -> usize {
                5
            }
        }

        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(Reentrant {
                    controller: source.controller.clone(),
                    entered: AtomicUsize::new(0),
                })
                .spawn(spawn);
            settle().await;
            source.controller().enqueue(1).unwrap();
            assert_eq!(source.controller().desired_size(), Some(3));

            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.read()).await, Ok(Some(99)));
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
        });
    }

    #[test]
    fn desired_size_counts_the_queue_while_closing() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(CountQueuingStrategy::new(4))
                .spawn(spawn);
            settle().await;
            let controller = source.controller();
            controller.enqueue(1).unwrap();
            controller.close().unwrap();
            assert_eq!(controller.desired_size(), Some(3));
            settle().await;
            assert_eq!(controller.desired_size(), Some(3));

            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            assert_eq!(controller.desired_size(), Some(0));
        });
    }

    #[test]
    fn ready_resolves_for_a_chunk_of_size_zero() {
        struct Weightless;
        impl QueuingStrategy<u32> for Weightless {
            fn size(&self, _chunk: &u32) -> usize {
                0
            }
            fn high_water_mark(&self) -> usize {
                0
            }
        }

        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(Weightless)
                .spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            settle().await;
            source.controller().enqueue(1).unwrap();
            assert_eq!(timeout(reader.ready()).await, Ok(()));
        });
    }
}

mod controller_order {
    use super::*;

    /// Makes its controller calls and settles once the test has parked a read.
    struct Scripted {
        go: Arc<Notify>,
        in_start: bool,
        script: fn(&Controller) -> StreamResult<()>,
    }

    impl ReadableSource<u32> for Scripted {
        async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
            if self.in_start {
                self.go.notified().await;
                (self.script)(controller)?;
            }
            Ok(())
        }

        async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
            self.go.notified().await;
            (self.script)(controller)
        }
    }

    /// Returns the outcome of a read parked before the script ran, and of `closed()`.
    async fn run_script(
        in_start: bool,
        script: fn(&Controller) -> StreamResult<()>,
    ) -> (StreamResult<Option<u32>>, StreamResult<()>) {
        let go = Arc::new(Notify::new());
        let stream = ReadableStream::builder(Scripted {
            go: go.clone(),
            in_start,
            script,
        })
        .spawn(spawn);
        let (_locked, reader) = stream.get_reader().unwrap();
        let mut read = Box::pin(reader.read());
        assert!(poll!(&mut read).is_pending());
        settle().await;
        go.notify_one();
        let read = timeout(read).await;
        (read, timeout(reader.closed()).await)
    }

    #[test]
    fn enqueue_then_pull_err_delivers_chunk() {
        run(|| async {
            for in_start in [false, true] {
                let (read, closed) = run_script(in_start, |controller| {
                    controller.enqueue(7)?;
                    Err("late".into())
                })
                .await;
                assert_eq!(read, Ok(Some(7)), "in_start: {in_start}");
                assert_eq!(message(closed), "late");
            }
        });
    }

    #[test]
    fn first_controller_error_wins_over_pull_err() {
        run(|| async {
            for in_start in [false, true] {
                let (read, closed) = run_script(in_start, |controller| {
                    controller.error("first".into())?;
                    Err("second".into())
                })
                .await;
                assert_eq!(message(read), "first", "in_start: {in_start}");
                assert_eq!(message(closed), "first");
            }
        });
    }

    #[test]
    fn pull_err_after_close_is_ignored() {
        run(|| async {
            for in_start in [false, true] {
                let (read, closed) = run_script(in_start, |controller| {
                    controller.close()?;
                    Err("late".into())
                })
                .await;
                assert_eq!(read, Ok(None), "in_start: {in_start}");
                assert_eq!(closed, Ok(()));
            }
        });
    }
}

mod cancel {
    use super::*;

    #[test]
    fn cancel_resolves_pending_reads_as_done() {
        run(|| async {
            let stream = ReadableStream::builder(Push::default()).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let (first, second, cancelled) = timeout(async {
                futures::join!(reader.read(), reader.read(), reader.cancel(None))
            })
            .await;
            assert_eq!(first, Ok(None));
            assert_eq!(second, Ok(None));
            assert_eq!(cancelled, Ok(()));
        });
    }

    #[derive(Clone, Default)]
    struct Stuck {
        in_start: bool,
        fail: Arc<Notify>,
        cancels: Arc<AtomicUsize>,
    }

    impl ReadableSource<u32> for Stuck {
        async fn start(&mut self, _controller: &mut Controller) -> StreamResult<()> {
            if self.in_start {
                pending::<()>().await;
            }
            Ok(())
        }

        async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
            self.fail.notified().await;
            Err("pull failed".into())
        }

        async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
            self.cancels.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    #[test]
    fn cancel_does_not_wait_for_start() {
        run(|| async {
            let source = Stuck {
                in_start: true,
                ..Stuck::default()
            };
            let stream = ReadableStream::builder(source.clone()).spawn(spawn);
            settle().await;
            assert_eq!(timeout(stream.cancel(None)).await, Ok(()));
            assert_eq!(source.cancels.load(SeqCst), 1);
        });
    }

    #[test]
    fn cancel_wins_over_a_pull_failing_at_the_same_time() {
        run(|| async {
            for _ in 0..50 {
                let source = Stuck::default();
                let stream = ReadableStream::builder(source.clone()).spawn(spawn);
                let (_locked, reader) = stream.get_reader().unwrap();
                settle().await;
                source.fail.notify_one();
                assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
                assert_eq!(source.cancels.load(SeqCst), 1);
                assert_eq!(timeout(reader.closed()).await, Ok(()));
                assert_eq!(timeout(reader.read()).await, Ok(None));
            }
        });
    }
}

mod dead_task {
    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum Death {
        Panic,
        Aborted,
        NeverPolled,
    }

    struct Dying {
        panic: bool,
        go: Arc<Notify>,
    }

    impl ReadableSource<u32> for Dying {
        async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
            self.go.notified().await;
            assert!(!self.panic, "expected by the test");
            Ok(())
        }
    }

    #[test]
    fn readable_waiters_get_task_dropped() {
        run(|| async {
            for death in [Death::Panic, Death::Aborted, Death::NeverPolled] {
                let go = Arc::new(Notify::new());
                let (stream, task) = ReadableStream::builder(Dying {
                    panic: matches!(death, Death::Panic),
                    go: go.clone(),
                })
                .prepare();
                let (_locked, reader) = stream.get_reader().unwrap();

                let mut closed = Box::pin(reader.closed());
                let mut ready = Box::pin(reader.ready());
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut closed).is_pending());
                assert!(poll!(&mut ready).is_pending());
                assert!(poll!(&mut read).is_pending());

                match death {
                    Death::NeverPolled => drop(task),
                    Death::Panic => {
                        let handle = spawn(task);
                        settle().await;
                        go.notify_one();
                        assert!(timeout(handle).await.unwrap_err().is_panic());
                    }
                    Death::Aborted => {
                        let handle = spawn(task);
                        settle().await;
                        handle.abort();
                    }
                }

                let dropped = StreamError::TaskDropped;
                assert_eq!(timeout(closed).await, Err(dropped.clone()), "{death:?}");
                assert_eq!(timeout(ready).await, Err(dropped.clone()), "{death:?}");
                assert_eq!(timeout(read).await, Err(dropped.clone()), "{death:?}");

                assert_eq!(timeout(reader.closed()).await, Err(dropped.clone()));
                assert_eq!(timeout(reader.ready()).await, Err(dropped.clone()));
                assert_eq!(timeout(reader.read()).await, Err(dropped.clone()));
                assert_eq!(timeout(reader.cancel(None)).await, Err(dropped));
            }
        });
    }

    #[test]
    fn a_closed_stream_stays_closed_after_its_task_ends() {
        run(|| async {
            let mut handle = None;
            let stream = ReadableStream::from_vec(Vec::<u32>::new())
                .strategy(CountQueuingStrategy::new(1))
                .spawn(|task| handle = Some(spawn(task)));
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.closed()).await, Ok(()));
            let handle = handle.unwrap();
            handle.abort();
            let _ = timeout(handle).await;
            assert_eq!(timeout(reader.closed()).await, Ok(()));
        });
    }
}

mod dropped_handles {
    use super::*;
    use std::future::Future;
    use whatwg_streams::streams::readable::TeeSource;

    type TeeBranch = ReadableStream<u32, TeeSource<u32>, DefaultStream>;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Stage {
        Start,
        Pull,
        Idle,
    }

    #[derive(Clone, Default)]
    struct Observed {
        controller: Captured,
        dropped: Arc<Notify>,
        cancels: Arc<AtomicUsize>,
    }

    struct Watched {
        stuck_in: Stage,
        observed: Observed,
    }

    impl Drop for Watched {
        fn drop(&mut self) {
            self.observed.dropped.notify_one();
        }
    }

    impl ReadableSource<u32> for Watched {
        async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
            *self.observed.controller.lock().unwrap() = Some(controller.clone());
            if self.stuck_in == Stage::Start {
                pending::<()>().await;
            }
            Ok(())
        }

        async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
            if self.stuck_in == Stage::Pull {
                pending::<()>().await;
            }
            Ok(())
        }

        async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
            yield_now().await;
            self.observed.cancels.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    /// Drops every handle while the source is in `stage`, and waits for the task to end.
    async fn drop_handles_in(stage: Stage) -> Observed {
        let observed = Observed::default();
        let mut task = None;
        let stream = ReadableStream::builder(Watched {
            stuck_in: stage,
            observed: observed.clone(),
        })
        .spawn(|future| task = Some(spawn(future)));
        let (locked, reader) = stream.get_reader().unwrap();
        settle().await;

        drop(stream);
        drop(locked);
        settle().await;
        let controller = observed.controller.lock().unwrap().clone().unwrap();
        assert!(!controller.is_closed_or_errored(), "a reader is a handle");

        drop(reader);
        timeout(observed.dropped.notified()).await;
        timeout(task.unwrap()).await.unwrap();
        assert_eq!(
            observed.cancels.load(SeqCst),
            0,
            "dropping is not cancelling"
        );
        observed
    }

    #[test]
    fn dropping_handles_drops_source() {
        run(|| async {
            drop_handles_in(Stage::Idle).await;
        });
    }

    #[test]
    fn dropping_handles_mid_pull_drops_source() {
        run(|| async {
            drop_handles_in(Stage::Pull).await;
        });
    }

    #[test]
    fn dropping_handles_mid_start_drops_source() {
        run(|| async {
            drop_handles_in(Stage::Start).await;
        });
    }

    #[test]
    fn captured_controller_errors_after_drop() {
        run(|| async {
            let observed = drop_handles_in(Stage::Idle).await;
            let controller = observed.controller.lock().unwrap().clone().unwrap();
            assert!(controller.enqueue(1).is_err());
            assert!(controller.is_closed_or_errored());
            assert_eq!(controller.desired_size(), Some(0));
        });
    }

    #[test]
    fn dropping_handles_finishes_a_requested_cancel() {
        run(|| async {
            let observed = Observed::default();
            let stream = ReadableStream::builder(Watched {
                stuck_in: Stage::Pull,
                observed: observed.clone(),
            })
            .spawn(spawn);
            settle().await;
            {
                let mut cancel = Box::pin(stream.cancel(None));
                assert!(poll!(&mut cancel).is_pending());
            }
            drop(stream);
            timeout(observed.dropped.notified()).await;
            assert_eq!(observed.cancels.load(SeqCst), 1);
        });
    }

    // The dropped branch never reads, so SlowestConsumer stalls on it until it detaches.
    #[test]
    fn a_dropped_tee_branch_detaches() {
        run(|| async {
            let (kept, dropped) = ReadableStream::from_vec(vec![1u32, 2, 3])
                .spawn(spawn)
                .tee()
                .backpressure_mode(BackpressureMode::SlowestConsumer)
                .spawn(spawn)
                .unwrap();
            drop(dropped);
            let (_locked, reader) = kept.get_reader().unwrap();
            for expected in [Some(1), Some(2), Some(3), None] {
                assert_eq!(timeout(reader.read()).await, Ok(expected));
            }
        });
    }

    /// Tees a watched source, ends both branches with `end`, and returns how many times the
    /// source was cancelled by the time it was dropped.
    async fn cancels_after_ending_branches<Fut: Future<Output = ()>>(
        end: impl FnOnce(TeeBranch, TeeBranch) -> Fut,
    ) -> usize {
        let observed = Observed::default();
        let (first, second) = ReadableStream::builder(Watched {
            stuck_in: Stage::Idle,
            observed: observed.clone(),
        })
        .spawn(spawn)
        .tee()
        .strategy(CountQueuingStrategy::new(0))
        .spawn(spawn)
        .unwrap();
        settle().await;
        end(first, second).await;
        timeout(observed.dropped.notified()).await;
        observed.cancels.load(SeqCst)
    }

    #[test]
    fn dropping_both_tee_branches_does_not_cancel_the_source() {
        run(|| async {
            let cancels = cancels_after_ending_branches(|first, second| async {
                drop(first);
                drop(second);
            })
            .await;
            assert_eq!(cancels, 0);
        });
    }

    #[test]
    fn cancelling_one_tee_branch_and_dropping_the_other_cancels_the_source() {
        run(|| async {
            let cancels = cancels_after_ending_branches(|first, second| async move {
                timeout(first.cancel(None)).await.unwrap();
                drop(second);
            })
            .await;
            assert_eq!(cancels, 1, "cancelled, then dropped");

            let cancels = cancels_after_ending_branches(|first, second| async move {
                drop(first);
                settle().await;
                timeout(second.cancel(None)).await.unwrap();
            })
            .await;
            assert_eq!(cancels, 1, "dropped, then cancelled");
        });
    }

    #[test]
    fn a_dropped_transform_readable_rejects_a_parked_write() {
        struct Identity;
        impl Transformer<u32, u32> for Identity {
            async fn transform(
                &mut self,
                chunk: u32,
                controller: &mut TransformStreamDefaultController<u32>,
            ) -> StreamResult<()> {
                controller.enqueue(chunk)
            }
        }

        run(|| async {
            let (readable, writable) = TransformStream::builder(Identity).spawn(spawn).split();
            let (_locked, writer) = writable.get_writer().unwrap();
            let mut write = Box::pin(writer.write(1));
            assert!(poll!(&mut write).is_pending());
            settle().await;
            assert!(poll!(&mut write).is_pending(), "nothing reads the output");

            drop(readable);
            assert!(timeout(write).await.is_err());
            assert!(timeout(writer.closed()).await.is_err());
        });
    }
}

mod cancelled_reads {
    use super::*;

    #[test]
    fn cancelled_read_keeps_chunk() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone()).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            {
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
            }
            source.controller().enqueue(1).unwrap();
            source.controller().enqueue(2).unwrap();
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
        });
    }

    #[test]
    fn read_dropped_after_delivery_keeps_chunk() {
        run(|| async {
            let stream = ReadableStream::from_vec(vec![1u32, 2, 3]).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            {
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
            }
            for expected in [Some(1), Some(2), Some(3), None] {
                assert_eq!(timeout(reader.read()).await, Ok(expected));
            }
        });
    }

    #[test]
    fn an_unread_chunk_goes_to_a_read_already_waiting() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone()).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let mut first = Box::pin(reader.read());
            let mut second = Box::pin(reader.read());
            assert!(poll!(&mut first).is_pending());
            assert!(poll!(&mut second).is_pending());
            settle().await;
            source.controller().enqueue(1).unwrap();
            settle().await;
            drop(first);
            assert_eq!(timeout(second).await, Ok(Some(1)));
        });
    }

    #[test]
    fn an_unread_chunk_is_served_after_the_stream_closed() {
        run(|| async {
            let stream = ReadableStream::from_vec(vec![1u32])
                .strategy(CountQueuingStrategy::new(1))
                .spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let mut read = Box::pin(reader.read());
            assert!(poll!(&mut read).is_pending());
            assert_eq!(timeout(reader.closed()).await, Ok(()));
            drop(read);
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    #[test]
    fn an_unread_chunk_is_discarded_by_cancel() {
        run(|| async {
            let stream = ReadableStream::from_vec(vec![1u32, 2]).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let mut read = Box::pin(reader.read());
            assert!(poll!(&mut read).is_pending());
            settle().await;
            assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
            drop(read);
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    #[test]
    fn cancel_discards_an_unread_chunk_of_a_closed_stream() {
        run(|| async {
            for unread_first in [true, false] {
                let stream = ReadableStream::from_vec(vec![1u32])
                    .strategy(CountQueuingStrategy::new(1))
                    .spawn(spawn);
                let (_locked, reader) = stream.get_reader().unwrap();
                let mut read = Some(Box::pin(reader.read()));
                assert!(poll!(read.as_mut().unwrap()).is_pending());
                assert_eq!(timeout(reader.closed()).await, Ok(()));
                if unread_first {
                    read = None;
                }
                assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
                drop(read);
                assert_eq!(timeout(reader.read()).await, Ok(None), "{unread_first}");
            }
        });
    }

    #[test]
    fn an_abandoned_read_is_not_demand() {
        #[derive(Clone, Default)]
        struct Slow {
            pulls: Arc<AtomicUsize>,
            finish: Arc<Notify>,
        }
        impl ReadableSource<u32> for Slow {
            async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
                self.pulls.fetch_add(1, SeqCst);
                self.finish.notified().await;
                Ok(())
            }
        }

        run(|| async {
            let source = Slow::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            {
                // The second read arrives during the pull, which arms the next one.
                let mut first = Box::pin(reader.read());
                assert!(poll!(&mut first).is_pending());
                settle().await;
                let mut second = Box::pin(reader.read());
                assert!(poll!(&mut second).is_pending());
                settle().await;
            }
            source.finish.notify_one();
            settle().await;
            assert_eq!(source.pulls.load(SeqCst), 1);
        });
    }

    #[test]
    fn abandoned_next_does_not_steal() {
        run(|| async {
            let mut stream = ReadableStream::from_vec(vec![1u32, 2, 3]).spawn(spawn);
            assert!(poll!(stream.next()).is_pending());
            {
                let (_locked, reader) = stream.get_reader().unwrap();
                assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
                assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
            }
            assert_eq!(timeout(stream.next()).await, Some(Ok(3)));
            assert_eq!(timeout(stream.next()).await, None);
        });
    }

    struct Chunks(std::vec::IntoIter<&'static [u8]>);

    impl ReadableByteSource for Chunks {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            match self.0.next() {
                Some(chunk) => controller.enqueue(chunk),
                None => controller.close(),
            }
        }
    }

    fn byte_stream(
        chunks: Vec<&'static [u8]>,
    ) -> ReadableStream<whatwg_streams::Bytes, Chunks, ByteStream> {
        ReadableStream::builder_bytes(Chunks(chunks.into_iter()))
            .strategy(CountQueuingStrategy::new(4))
            .spawn(spawn)
    }

    #[test]
    fn byte_read_dropped_after_delivery_keeps_chunk() {
        run(|| async {
            let stream = byte_stream(vec![b"ab", b"cd", b"ef"]);
            let (_locked, reader) = stream.get_reader().unwrap();
            {
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
            }
            let mut received = Vec::new();
            while let Some(chunk) = timeout(reader.read()).await.unwrap() {
                received.extend_from_slice(&chunk);
            }
            assert_eq!(received, b"abcdef");
        });
    }

    #[test]
    fn byte_unread_chunk_is_served_after_the_stream_closed() {
        run(|| async {
            let stream = byte_stream(vec![b"ab"]);
            let (_locked, reader) = stream.get_reader().unwrap();
            let mut read = Box::pin(reader.read());
            assert!(poll!(&mut read).is_pending());
            assert_eq!(timeout(reader.closed()).await, Ok(()));
            drop(read);
            assert_eq!(timeout(reader.read()).await.unwrap().unwrap(), "ab");
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    #[test]
    fn byte_unread_chunk_is_discarded_by_cancel() {
        run(|| async {
            // One chunk leaves the stream closed when it is cancelled, three leave it open.
            for chunks in [vec![&b"ab"[..]], vec![b"ab", b"cd", b"ef"]] {
                for unread_first in [true, false] {
                    let stream = byte_stream(chunks.clone());
                    let (_locked, reader) = stream.get_reader().unwrap();
                    let mut read = Some(Box::pin(reader.read()));
                    assert!(poll!(read.as_mut().unwrap()).is_pending());
                    settle().await;
                    if unread_first {
                        read = None;
                    }
                    assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
                    drop(read);
                    assert_eq!(timeout(reader.read()).await, Ok(None), "{unread_first}");
                }
            }
        });
    }

    #[test]
    fn byte_cancel_returns_when_the_stream_closed_and_then_failed() {
        struct CloseThenFail;
        impl ReadableByteSource for CloseThenFail {
            async fn pull(
                &mut self,
                controller: &mut ReadableByteStreamController,
            ) -> StreamResult<()> {
                controller.enqueue(&b"ab"[..])?;
                controller.close()?;
                Err("late".into())
            }
        }

        run(|| async {
            let stream = ReadableStream::builder_bytes(CloseThenFail)
                .strategy(CountQueuingStrategy::new(8))
                .spawn(spawn);
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            // Too small for the chunk, so the queue still holds a byte.
            let _ = timeout(reader.read(&mut [0u8; 1])).await;
            settle().await;
            let _ = timeout(reader.cancel(None)).await;
        });
    }

    // Delivery and abandonment race here, so this needs tasks on separate threads.
    #[cfg(feature = "send")]
    #[test]
    fn racing_abandoned_reads_lose_and_reorder_nothing() {
        const CHUNKS: u32 = 20_000;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let received = runtime.block_on(async {
            let stream = ReadableStream::from_iterator(0..CHUNKS).spawn(tokio::spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let consumer = tokio::spawn(async move {
                let mut received = Vec::new();
                for round in 0u32.. {
                    {
                        let mut read = Box::pin(reader.read());
                        let _ = poll!(&mut read).map(|chunk| received.extend(chunk.unwrap()));
                        for _ in 0..round % 64 {
                            std::hint::spin_loop();
                        }
                    }
                    match reader.read().await.unwrap() {
                        Some(chunk) => received.push(chunk),
                        None => return received,
                    }
                }
                unreachable!()
            });
            tokio::time::timeout(std::time::Duration::from_secs(20), consumer)
                .await
                .expect("the consumer finishes")
                .unwrap()
        });
        assert_eq!(received, (0..CHUNKS).collect::<Vec<_>>());
    }
}

#[test]
fn async_read_keeps_error_kind() {
    struct Truncated;
    impl ReadableByteSource for Truncated {
        async fn pull(&mut self, _: &mut ReadableByteStreamController) -> StreamResult<()> {
            Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into())
        }
    }

    run(|| async {
        let mut stream = ReadableStream::builder_bytes(Truncated).spawn(spawn);

        let result = timeout(futures::AsyncReadExt::read(&mut stream, &mut [0u8; 4])).await;

        let error = result.expect_err("the source errored");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    });
}
