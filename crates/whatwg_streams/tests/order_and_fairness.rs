//! Calls take effect in the order they were made, whenever the stream's task gets to run, and that task
//! shares its thread however much it is given to do.

mod support;

use futures::FutureExt;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use support::{run, spawn, timeout};
use whatwg_streams::{
    ReadableByteSource, ReadableByteStreamController, ReadableSource, ReadableStream,
    ReadableStreamDefaultController, StreamError, StreamResult,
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
