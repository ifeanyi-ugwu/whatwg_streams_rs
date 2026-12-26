//! Calls take effect in the order they were made, whenever the stream's task gets to run, and that task
//! shares its thread however much it is given to do.

mod support;

use futures::{FutureExt, StreamExt};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
};
#[cfg(feature = "send")]
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use support::{run, spawn, timeout};
use tokio::sync::Notify;
use whatwg_streams::{
    ByteStream, Bytes, BytesMut, CountQueuingStrategy, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamResult, TransformStream, TransformStreamDefaultController, Transformer,
    WritableSink, WritableStream, WritableStreamDefaultController, WritableStreamDefaultWriter,
};

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

/// Gives its controller away, and counts how often it is cancelled.
struct Outside<C> {
    controller: Arc<Mutex<Option<C>>>,
    cancels: Arc<AtomicUsize>,
}

impl<C: Clone> Outside<C> {
    fn new() -> (Self, Arc<Mutex<Option<C>>>, Arc<AtomicUsize>) {
        let (controller, cancels) = (Arc::default(), Arc::default());
        let source = Self {
            controller: Arc::clone(&controller),
            cancels: Arc::clone(&cancels),
        };
        (source, controller, cancels)
    }

    async fn on_start(&mut self, controller: &C) -> StreamResult<()> {
        *self.controller.lock().unwrap() = Some(controller.clone());
        Ok(())
    }

    async fn on_cancel(&mut self) -> StreamResult<()> {
        self.cancels.fetch_add(1, SeqCst);
        Ok(())
    }
}

type Controller = ReadableStreamDefaultController<u32>;

impl ReadableSource<u32> for Outside<Controller> {
    async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
        self.on_start(controller).await
    }

    async fn cancel(&mut self, _: Option<StreamError>) -> StreamResult<()> {
        self.on_cancel().await
    }
}

impl ReadableByteSource for Outside<ReadableByteStreamController> {
    async fn start(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        self.on_start(controller).await
    }

    async fn cancel(&mut self, _: Option<StreamError>) -> StreamResult<()> {
        self.on_cancel().await
    }
}

mod readers_and_controllers {
    use super::*;

    /// Cancels the stream, runs `$after` on the controller before the stream's task can, and checks
    /// that the cancel is unaffected.
    macro_rules! cancel_then {
        ($build:ident, $after:expr) => {
            run(|| async {
                let (source, controller, cancels) = Outside::new();
                let stream = ReadableStream::$build(source).spawn(spawn);
                settle().await;
                let controller = controller.lock().unwrap().clone().unwrap();

                let mut cancel = Box::pin(stream.cancel(None));
                assert!(cancel.as_mut().now_or_never().is_none());
                $after(&controller);

                assert_eq!(timeout(cancel).await, Ok(()));
                assert_eq!(cancels.load(SeqCst), 1, "calls to source.cancel()");
            })
        };
    }

    #[test]
    fn an_error_after_a_cancel_does_not_affect_it() {
        cancel_then!(builder, |c: &Controller| c.error("late".into()));
    }

    #[test]
    fn a_close_after_a_cancel_does_not_affect_it() {
        cancel_then!(builder, |c: &Controller| {
            let _ = c.close();
        });
    }

    #[test]
    fn an_error_after_a_byte_stream_cancel_does_not_affect_it() {
        cancel_then!(builder_bytes, |c: &ReadableByteStreamController| c
            .error("late".into()));
    }

    #[test]
    fn a_close_after_a_byte_stream_cancel_does_not_affect_it() {
        cancel_then!(builder_bytes, |c: &ReadableByteStreamController| {
            assert_eq!(c.close(), Err(StreamError::Closed));
        });
    }

    async fn outside_stream() -> (ReadableStream<u32>, Controller, Arc<AtomicUsize>) {
        let (source, controller, cancels) = Outside::new();
        let stream = ReadableStream::builder(source).spawn(spawn);
        settle().await;
        let controller = controller.lock().unwrap().clone().unwrap();
        (stream, controller, cancels)
    }

    #[test]
    fn a_read_gets_the_chunk_that_was_queued_before_an_error() {
        run(|| async {
            let (stream, controller, _) = outside_stream().await;
            let reader = stream.get_reader();
            controller.enqueue(7).unwrap();
            settle().await;

            let mut read = Box::pin(reader.read());
            assert!(read.as_mut().now_or_never().is_none());
            controller.error("late".into());

            assert_eq!(timeout(read).await, Ok(Some(7)));
            assert!(timeout(reader.read()).await.is_err());
        });
    }

    #[test]
    fn a_waiting_read_gets_the_chunk_enqueued_before_an_error() {
        run(|| async {
            let (stream, controller, _) = outside_stream().await;
            let reader = stream.get_reader();

            let mut read = Box::pin(reader.read());
            assert!(read.as_mut().now_or_never().is_none());
            controller.enqueue(7).unwrap();
            controller.error("late".into());

            assert_eq!(timeout(read).await, Ok(Some(7)));
        });
    }

    #[test]
    fn a_cancel_after_an_error_reports_it() {
        run(|| async {
            let (stream, controller, cancels) = outside_stream().await;
            controller.enqueue(1).unwrap();
            controller.error("first".into());

            let error = timeout(stream.cancel(None)).await.unwrap_err();

            assert_eq!(error.to_string(), "first");
            assert_eq!(cancels.load(SeqCst), 0, "calls to source.cancel()");
        });
    }

    /// A waiting read, a chunk for it and a cancel, all before the task runs.
    #[test]
    fn a_cancel_leaves_a_waiting_read_the_chunk_enqueued_before_it() {
        run(|| async {
            let (stream, controller, cancels) = outside_stream().await;
            let reader = stream.get_reader();

            let mut read = Box::pin(reader.read());
            assert!(read.as_mut().now_or_never().is_none());
            controller.enqueue(7).unwrap();

            assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
            assert_eq!(timeout(read).await, Ok(Some(7)));
            assert_eq!(cancels.load(SeqCst), 1, "calls to source.cancel()");
        });
    }

    /// Cancels while another thread errors the stream. Whichever call wins, the result has to say
    /// whether the source was told.
    #[cfg(feature = "send")]
    macro_rules! cancel_against_error {
        ($build:ident) => {{
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                for round in 0..2_000 {
                    let (source, controller, cancels) = Outside::new();
                    let stream = ReadableStream::$build(source).spawn(spawn);
                    while controller.lock().unwrap().is_none() {
                        tokio::task::yield_now().await;
                    }
                    let controller = controller.lock().unwrap().clone().unwrap();
                    let error = spawn(async move { controller.error("boom".into()) });
                    if round % 2 == 0 {
                        tokio::task::yield_now().await;
                    }

                    let cancelled = timeout(stream.cancel(None)).await;

                    error.await.unwrap();
                    let told = cancels.load(SeqCst);
                    assert_eq!(told, usize::from(cancelled.is_ok()), "{cancelled:?}");
                }
            });
        }};
    }

    #[cfg(feature = "send")]
    #[test]
    fn a_cancel_that_beats_an_error_reaches_the_source() {
        cancel_against_error!(builder);
        cancel_against_error!(builder_bytes);
    }
}

mod fairness {
    use super::*;
    use tokio::task::spawn_local;

    /// More than a task takes on in one poll.
    const BACKLOG: u32 = 10_000;

    type Task = Pin<Box<dyn Future<Output = ()>>>;

    fn poll_once(task: &mut Task) {
        assert!(task.as_mut().now_or_never().is_none(), "the task ended");
    }

    /// A stream whose task runs only when it is polled, and which has started.
    fn started_stream() -> (ReadableStream<u32>, Controller, Arc<AtomicUsize>, Task) {
        let (source, controller, cancels) = Outside::new();
        let (stream, task) = ReadableStream::builder(source).prepare();
        let mut task: Task = Box::pin(task);
        poll_once(&mut task);
        let controller = controller.lock().unwrap().clone().unwrap();
        (stream, controller, cancels, task)
    }

    #[test]
    fn a_readable_task_yields_within_a_backlog() {
        run(|| async {
            let (stream, controller, _, mut task) = started_stream();
            let reader = stream.get_reader();
            for chunk in 0..BACKLOG {
                controller.enqueue(chunk).unwrap();
            }
            controller.error("boom".into());

            let mut closed = Box::pin(reader.closed());
            poll_once(&mut task);
            assert!(
                closed.as_mut().now_or_never().is_none(),
                "one poll went through {BACKLOG} chunks"
            );

            spawn_local(task);
            assert_eq!(timeout(closed).await.unwrap_err().to_string(), "boom");
        });
    }

    #[test]
    fn a_read_does_not_wait_for_a_backlog() {
        run(|| async {
            let (stream, controller, _, mut task) = started_stream();
            let reader = stream.get_reader();
            for chunk in 0..BACKLOG {
                controller.enqueue(chunk).unwrap();
            }

            let mut read = Box::pin(reader.read());
            assert!(read.as_mut().now_or_never().is_none());
            poll_once(&mut task);
            assert_eq!(read.now_or_never(), Some(Ok(Some(0))));

            spawn_local(task);
            controller.close().unwrap();
            for chunk in 1..BACKLOG {
                assert_eq!(timeout(reader.read()).await, Ok(Some(chunk)));
            }
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    #[test]
    fn a_cancel_behind_a_backlog_sees_the_error_in_it() {
        run(|| async {
            let (stream, controller, cancels, task) = started_stream();
            for chunk in 0..BACKLOG {
                controller.enqueue(chunk).unwrap();
            }
            controller.error("boom".into());
            spawn_local(task);

            let error = timeout(stream.cancel(None)).await.unwrap_err();

            assert_eq!(error.to_string(), "boom");
            assert_eq!(cancels.load(SeqCst), 0, "calls to source.cancel()");
        });
    }

    /// The error that the source returns comes after everything it had enqueued.
    #[test]
    fn a_failed_pull_does_not_overtake_its_chunks() {
        struct EnqueuesAndFails;
        impl ReadableSource<u32> for EnqueuesAndFails {
            async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
                for chunk in 0..BACKLOG {
                    controller.enqueue(chunk)?;
                }
                Err("boom".into())
            }
        }

        run(|| async {
            let reader = ReadableStream::builder(EnqueuesAndFails)
                .spawn(spawn)
                .get_reader();
            assert_eq!(timeout(reader.read()).await, Ok(Some(0)));
            assert!(timeout(reader.closed()).await.is_err());
        });
    }

    /// The end that the source asked for comes after more than a task takes on in one poll, and the
    /// source is not called again before it is seen.
    #[test]
    fn a_pull_that_ends_a_long_batch_is_the_last() {
        struct Batch(Arc<AtomicUsize>);
        impl ReadableSource<u32> for Batch {
            async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
                self.0.fetch_add(1, SeqCst);
                for chunk in 0..300 {
                    controller.enqueue(chunk)?;
                }
                controller.close()
            }
        }

        run(|| async {
            let pulls = Arc::default();
            let stream = ReadableStream::builder(Batch(Arc::clone(&pulls)))
                .strategy(CountQueuingStrategy::new(2_000))
                .spawn(spawn);
            let chunks: Vec<_> = timeout(stream.collect()).await;
            assert_eq!(chunks.last(), Some(&Ok(299)));
            assert_eq!(chunks.len(), 300);
            assert_eq!(pulls.load(SeqCst), 1);
        });
    }

    /// The queue has room throughout, so only the end that was asked for keeps `pull()` from running.
    #[test]
    fn a_source_is_not_pulled_while_the_end_waits_behind_a_backlog() {
        struct Idle(Arc<Mutex<Option<Controller>>>, Arc<AtomicUsize>);
        impl ReadableSource<u32> for Idle {
            async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
                *self.0.lock().unwrap() = Some(controller.clone());
                Ok(())
            }

            async fn pull(&mut self, _: &mut Controller) -> StreamResult<()> {
                self.1.fetch_add(1, SeqCst);
                Ok(())
            }
        }

        run(|| async {
            for end in ["close", "error", "cancel", "drop"] {
                let (controller, pulls) = (Arc::default(), Arc::default());
                let source = Idle(Arc::clone(&controller), Arc::clone(&pulls));
                let stream = ReadableStream::builder(source)
                    .strategy(CountQueuingStrategy::new(5_000))
                    .spawn(spawn);
                settle().await;
                let controller = controller.lock().unwrap().clone().unwrap();
                let before = pulls.load(SeqCst);
                for chunk in 0..1_000 {
                    controller.enqueue(chunk).unwrap();
                }

                let mut stream = Some(stream);
                match end {
                    "close" => controller.close().unwrap(),
                    "error" => controller.error("boom".into()),
                    "cancel" => {
                        let cancel = stream.as_ref().unwrap().cancel(None);
                        assert!(cancel.now_or_never().is_none());
                    }
                    _ => drop(stream.take()),
                }

                settle().await;
                assert_eq!(pulls.load(SeqCst), before, "pulls after the {end}");
            }
        });
    }

    #[test]
    fn a_read_after_an_error_does_not_get_a_queued_chunk() {
        run(|| async {
            let (stream, controller, _, mut task) = started_stream();
            let reader = stream.get_reader();
            controller.enqueue(1).unwrap();
            poll_once(&mut task);

            controller.error("boom".into());
            let mut read = Box::pin(reader.read());
            assert!(read.as_mut().now_or_never().is_none());

            spawn_local(task);
            assert_eq!(timeout(read).await.unwrap_err().to_string(), "boom");
        });
    }

    #[derive(Clone, Default)]
    struct FailsWhenTold {
        controller: Arc<Mutex<Option<Controller>>>,
        fail: Arc<Notify>,
        cancels: Arc<AtomicUsize>,
    }

    impl ReadableSource<u32> for FailsWhenTold {
        async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
            *self.controller.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn pull(&mut self, _: &mut Controller) -> StreamResult<()> {
            self.fail.notified().await;
            Err("boom".into())
        }

        async fn cancel(&mut self, _: Option<StreamError>) -> StreamResult<()> {
            self.cancels.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    /// The pull fails while the cancel still waits behind the backlog.
    #[test]
    fn a_cancel_that_beats_a_failing_pull_reaches_the_source() {
        run(|| async {
            let source = FailsWhenTold::default();
            let (stream, task) = ReadableStream::builder(source.clone()).prepare();
            let mut task: Task = Box::pin(task);
            poll_once(&mut task);
            let controller = source.controller.lock().unwrap().clone().unwrap();
            for chunk in 0..BACKLOG {
                controller.enqueue(chunk).unwrap();
            }
            let mut cancel = Box::pin(stream.cancel(None));
            assert!(cancel.as_mut().now_or_never().is_none());
            source.fail.notify_one();

            spawn_local(task);
            assert_eq!(timeout(cancel).await, Ok(()));
            assert_eq!(source.cancels.load(SeqCst), 1, "calls to source.cancel()");
        });
    }

    /// Nothing can call the source any more, and it may hold a file or a socket.
    #[test]
    fn a_source_that_failed_is_dropped_while_the_stream_is_held() {
        run(|| async {
            let source = FailsWhenTold::default();
            let cancels = Arc::clone(&source.cancels);
            source.fail.notify_one();
            let stream = ReadableStream::builder(source).spawn(spawn);
            settle().await;
            assert_eq!(Arc::strong_count(&cancels), 1);
            drop(stream);
        });
    }

    /// The readable side is dropped while the error is still behind the chunks. The error came first,
    /// and is what the writer gets.
    #[test]
    fn a_reader_dropped_after_a_transform_failed_does_not_hide_the_error() {
        struct EnqueuesAndFails(Arc<Notify>);
        impl Transformer<u32, u32> for EnqueuesAndFails {
            async fn transform(
                &mut self,
                _: u32,
                controller: &mut TransformStreamDefaultController<u32>,
            ) -> StreamResult<()> {
                for chunk in 0..BACKLOG {
                    controller.enqueue(chunk)?;
                }
                self.0.notify_one();
                Err("boom".into())
            }
        }

        run(|| async {
            let failed = Arc::new(Notify::new());
            let transform = TransformStream::builder(EnqueuesAndFails(Arc::clone(&failed)))
                .readable_strategy(CountQueuingStrategy::new(1));
            let (readable, writable) = transform.spawn(spawn).split();
            // A task of its own gets its turn after one poll of the readable side's.
            spawn(async move {
                failed.notified().await;
                drop(readable);
            });
            let writer = writable.get_writer();
            writer.enqueue(1).unwrap();

            let error = timeout(writer.closed()).await.unwrap_err();
            assert_eq!(error.to_string(), "boom");
        });
    }

    #[test]
    fn dropping_a_stream_with_a_backlog_closes_it() {
        run(|| async {
            let (stream, controller, _, task) = started_stream();
            for chunk in 0..BACKLOG {
                controller.enqueue(chunk).unwrap();
            }
            drop(stream);
            timeout(task).await;
            assert_eq!(controller.enqueue(1), Err(StreamError::Closed));
        });
    }

    #[derive(Clone, Default)]
    struct Collect {
        controller: Arc<Mutex<Option<WritableStreamDefaultController>>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Collect {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl WritableSink<u32> for Collect {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.controller.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn write(
            &mut self,
            chunk: u32,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.calls.lock().unwrap().push(format!("write {chunk}"));
            Ok(())
        }

        async fn abort(&mut self, _: Option<StreamError>) -> StreamResult<()> {
            self.calls.lock().unwrap().push("abort".into());
            Ok(())
        }
    }

    fn started_writer() -> (WritableStreamDefaultWriter<u32>, Collect, Task) {
        let sink = Collect::default();
        let (stream, task) = WritableStream::builder(sink.clone()).prepare();
        let mut task: Task = Box::pin(task);
        poll_once(&mut task);
        (stream.get_writer(), sink, task)
    }

    /// The abort comes after every write, and the sink still sees only the one that was in progress.
    #[test]
    fn a_writable_task_yields_within_a_backlog() {
        run(|| async {
            let (writer, sink, mut task) = started_writer();
            for chunk in 0..BACKLOG {
                writer.enqueue(chunk).unwrap();
            }
            let last = writer.write(BACKLOG);
            let mut abort = Box::pin(writer.abort(Some("stop".into())));
            assert!(abort.as_mut().now_or_never().is_none());

            poll_once(&mut task);
            let controller = sink.controller.lock().unwrap().clone().unwrap();
            assert!(
                !controller.signal().aborted(),
                "one poll went through {BACKLOG} writes"
            );

            spawn_local(task);
            assert_eq!(timeout(abort).await, Ok(()));
            assert_eq!(timeout(last).await.unwrap_err().to_string(), "stop");
            assert_eq!(sink.calls(), ["write 0", "abort"]);
        });
    }

    #[test]
    fn an_abort_behind_a_backlog_is_seen_after_the_writer_is_dropped() {
        run(|| async {
            let (writer, sink, task) = started_writer();
            for chunk in 0..BACKLOG {
                writer.enqueue(chunk).unwrap();
            }
            assert!(writer.abort(None).now_or_never().is_none());
            drop(writer);
            timeout(task).await;
            assert_eq!(sink.calls(), ["write 0", "abort"]);
        });
    }

    /// The stream has failed by the time of the write, so the write has nothing to wait for.
    #[test]
    fn a_write_after_an_abort_does_not_wait_for_the_sink() {
        struct NeverAborted;

        impl WritableSink<u32> for NeverAborted {
            async fn write(
                &mut self,
                _: u32,
                _: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Ok(())
            }

            async fn abort(&mut self, _: Option<StreamError>) -> StreamResult<()> {
                std::future::pending().await
            }
        }

        run(|| async {
            let stream = WritableStream::builder(NeverAborted).spawn(spawn);
            let writer = stream.get_writer();
            settle().await;
            let mut abort = Box::pin(writer.abort(Some("stop".into())));
            assert!(abort.as_mut().now_or_never().is_none());
            let write = writer.write(1);
            assert_eq!(timeout(write).await.unwrap_err().to_string(), "stop");
            assert!(abort.now_or_never().is_none());
        });
    }

    /// The sink raised its first error during the write, before the write returned the second.
    #[test]
    fn an_error_raised_during_a_write_is_the_first_whatever_the_backlog() {
        struct FailsTwice;
        impl WritableSink<u32> for FailsTwice {
            async fn write(
                &mut self,
                _: u32,
                controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                controller.error("raised".into());
                Err("returned".into())
            }
        }

        run(|| async {
            let writer = WritableStream::builder(FailsTwice)
                .spawn(spawn)
                .get_writer();
            for chunk in 0..BACKLOG {
                writer.enqueue(chunk).unwrap();
            }
            let error = timeout(writer.closed()).await.unwrap_err();
            assert_eq!(error.to_string(), "raised");
        });
    }

    /// The write in progress is the only call that could wake the task, and it waits for the abort.
    #[test]
    fn an_abort_behind_a_backlog_reaches_a_write_that_waits_for_it() {
        struct WaitsForAbort;
        impl WritableSink<u32> for WaitsForAbort {
            async fn write(
                &mut self,
                _: u32,
                controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                controller.signal().aborted_future().await;
                Err("gave up".into())
            }
        }

        run(|| async {
            let writer = WritableStream::builder(WaitsForAbort)
                .spawn(spawn)
                .get_writer();
            writer.enqueue(0).unwrap();
            settle().await;
            for chunk in 1..BACKLOG {
                writer.enqueue(chunk).unwrap();
            }
            assert_eq!(timeout(writer.abort(None)).await, Ok(()));
        });
    }

    #[test]
    fn a_flush_with_nothing_to_wait_for_beats_a_later_error() {
        run(|| async {
            let (writer, sink, task) = started_writer();
            let mut flush = Box::pin(writer.flush());
            assert!(flush.as_mut().now_or_never().is_none());
            let controller = sink.controller.lock().unwrap().clone().unwrap();
            controller.error("late".into());
            spawn_local(task);
            assert_eq!(timeout(flush).await, Ok(()));
        });
    }

    async fn byte_stream(
        chunks: impl IntoIterator<Item = Vec<u8>>,
    ) -> ReadableStream<Bytes, ByteStream> {
        let (source, controller, _) = Outside::new();
        let stream = ReadableStream::builder_bytes(source).spawn(spawn);
        settle().await;
        let controller = controller.lock().unwrap().clone().unwrap();
        for chunk in chunks {
            controller.enqueue(chunk).unwrap();
        }
        controller.close().unwrap();
        stream
    }

    #[test]
    fn a_loop_of_byte_reads_yields() {
        run(|| async {
            let mut stream = byte_stream((0..BACKLOG).map(|_| vec![0])).await;
            let mut chunks = 0;
            let mut drain = Box::pin(async {
                while let Some(chunk) = stream.next().await {
                    chunks += chunk.unwrap().len();
                }
            });
            assert!(
                drain.as_mut().now_or_never().is_none(),
                "one poll read {BACKLOG} chunks"
            );
            timeout(drain).await;
            assert_eq!(chunks, BACKLOG as usize);
        });
    }

    /// A read that has yielded can be dropped like any other.
    #[test]
    fn byte_reads_dropped_after_one_poll_lose_nothing() {
        run(|| async {
            let chunks = || (0..1000u32).map(|chunk| chunk.to_be_bytes().to_vec());
            let expected: Vec<u8> = chunks().flatten().collect();

            let reader = byte_stream(chunks()).await.get_reader();
            let mut got = Vec::new();
            let mut dropped = 0;
            loop {
                match reader.read().now_or_never() {
                    Some(Ok(Some(chunk))) => got.extend_from_slice(&chunk),
                    Some(end) => break assert_eq!(end, Ok(None)),
                    None => dropped += 1,
                }
            }
            assert!(dropped > 0, "no read yielded");
            assert_eq!(got, expected);

            let reader = byte_stream(chunks()).await.get_byob_reader();
            let mut got = Vec::new();
            let mut dropped = 0;
            loop {
                match reader.read_owned(BytesMut::zeroed(3)).now_or_never() {
                    Some(Ok(buffer)) if buffer.is_empty() => break,
                    Some(Ok(buffer)) => got.extend_from_slice(&buffer),
                    Some(Err(error)) => panic!("{error}"),
                    None => dropped += 1,
                }
            }
            assert!(dropped > 0, "no read yielded");
            assert_eq!(got, expected);
        });
    }

    /// Bytes come back to the queue from two dropped reads, then from a pipe that has nowhere to put
    /// them, and then from a read that waits only to let other tasks run.
    #[test]
    fn bytes_that_come_back_twice_keep_their_order() {
        /// After this many reads that found bytes at once, the next one yields.
        const READS: usize = 128;

        struct Stuck;
        impl WritableSink<Bytes> for Stuck {
            async fn write(
                &mut self,
                _: Bytes,
                _: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                std::future::pending().await
            }
        }

        async fn returned_by_a_pipe() -> ReadableStream<Bytes, ByteStream> {
            let (source, controller, _) = Outside::new();
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            settle().await;
            let controller = controller.lock().unwrap().clone().unwrap();
            let reader = stream.get_reader();
            {
                let mut first = Box::pin(reader.read());
                let mut second = Box::pin(reader.read());
                assert!(first.as_mut().now_or_never().is_none());
                assert!(second.as_mut().now_or_never().is_none());
                controller.enqueue(&b"aA"[..]).unwrap();
                controller.enqueue(&b"bB"[..]).unwrap();
                for _ in 1..READS {
                    controller.enqueue(&b"-"[..]).unwrap();
                    assert!(reader.read().now_or_never().is_some());
                }
                controller.close().unwrap();
            }

            let mut stream = reader.release_lock();
            let mut destination = WritableStream::builder(Stuck)
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            let mut pipe = Box::pin(stream.pipe_to(&mut destination, None));
            for _ in 0..4 {
                assert!(pipe.as_mut().now_or_never().is_none());
                settle().await;
            }
            drop(pipe);
            stream
        }

        run(|| async {
            let reader = returned_by_a_pipe().await.get_reader();
            assert!(reader.read().now_or_never().is_none(), "no read yielded");
            assert_eq!(timeout(reader.read()).await, Ok(Some("aA".into())));
            assert_eq!(timeout(reader.read()).await, Ok(Some("bB".into())));

            let reader = returned_by_a_pipe().await.get_byob_reader();
            let mut got = Vec::new();
            let mut dropped = 0;
            loop {
                match reader.read_owned(BytesMut::zeroed(1)).now_or_never() {
                    Some(Ok(buffer)) if buffer.is_empty() => break,
                    Some(Ok(buffer)) => got.extend_from_slice(&buffer),
                    Some(Err(error)) => panic!("{error}"),
                    None => dropped += 1,
                }
            }
            assert!(dropped > 0, "no read yielded");
            assert_eq!(got, b"aAbB");
        });
    }

    #[cfg(feature = "send")]
    #[test]
    fn a_timer_fires_beside_a_producer_that_does_not_stop() {
        run(|| async {
            let (stream, controller, _, task) = started_stream();
            spawn_local(task);
            let reader = stream.get_reader();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let producer = std::thread::spawn(move || {
                let started = Instant::now();
                while !stopped.load(SeqCst) && started.elapsed() < Duration::from_secs(3) {
                    controller.enqueue(1).unwrap();
                }
            });

            let started = Instant::now();
            let drain = async { while reader.read().await.unwrap().is_some() {} };
            let drained = tokio::time::timeout(Duration::from_millis(50), drain).await;
            let elapsed = started.elapsed();

            stop.store(true, SeqCst);
            producer.join().unwrap();
            assert!(drained.is_err(), "the stream ended");
            assert!(elapsed < Duration::from_secs(1), "fired after {elapsed:?}");
        });
    }
}
