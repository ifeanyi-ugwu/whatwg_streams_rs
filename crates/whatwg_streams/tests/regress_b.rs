//! Byte streams: when the source is pulled, what a dropped read, request or handle leaves behind,
//! and how a stream closes, errors and cancels.

mod support;

use futures::{AsyncReadExt, FutureExt, StreamExt, future::LocalBoxFuture, poll};
use std::{
    future::{Future, pending},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Wake, Waker},
};
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    ByobRequest, ByteLengthQueuingStrategy, ByteStream, Bytes, BytesMut, CountQueuingStrategy,
    Locked, ReadableByteSource, ReadableByteStreamController, ReadableSource, ReadableStream,
    ReadableStreamBYOBReader, ReadableStreamDefaultController, StreamError, StreamResult,
};

type Controller = ReadableByteStreamController;

/// A source that is pulled this often is spinning. It then blocks, so that the test can fail.
const SPINNING: usize = 1_000;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

fn message<T: std::fmt::Debug>(result: StreamResult<T>) -> String {
    result.expect_err("expected an error").to_string()
}

/// Counts a pull, and blocks once there have been too many.
async fn count_pull(pulls: &AtomicUsize) {
    if pulls.fetch_add(1, SeqCst) >= SPINNING {
        pending::<()>().await;
    }
}

#[derive(Default)]
struct CountWakes(AtomicUsize);

impl Wake for CountWakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, SeqCst);
    }
}

/// Produces nothing by itself. The test drives it through the controller it captures.
#[derive(Clone, Default)]
struct Push {
    controller: Arc<Mutex<Option<Controller>>>,
    pulls: Arc<AtomicUsize>,
    cancels: Arc<Mutex<Vec<Option<String>>>>,
    /// Counts the clones, so a test can tell when the stream has dropped its own.
    alive: Arc<()>,
}

impl Push {
    fn controller(&self) -> Controller {
        let controller = self.controller.lock().unwrap();
        controller.clone().expect("start() has run")
    }

    fn pulls(&self) -> usize {
        self.pulls.load(SeqCst)
    }
}

impl ReadableByteSource for Push {
    async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
        *self.controller.lock().unwrap() = Some(controller.clone());
        Ok(())
    }

    async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
        count_pull(&self.pulls).await;
        Ok(())
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.cancels
            .lock()
            .unwrap()
            .push(reason.map(|reason| reason.to_string()));
        Ok(())
    }
}

/// Runs a closure for each pull, numbered from 1.
struct OnPull<F> {
    pulls: Arc<AtomicUsize>,
    pull: F,
}

impl<F> OnPull<F>
where
    F: FnMut(usize, &mut Controller) -> StreamResult<()>,
{
    fn new(pull: F) -> Self {
        Self {
            pulls: Arc::default(),
            pull,
        }
    }
}

impl<F> ReadableByteSource for OnPull<F>
where
    F: FnMut(usize, &mut Controller) -> StreamResult<()> + Send + 'static,
{
    async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
        count_pull(&self.pulls).await;
        (self.pull)(self.pulls.load(SeqCst), controller)
    }
}

async fn push_stream(hwm: usize) -> (ReadableStream<Bytes, Push, ByteStream>, Push) {
    let source = Push::default();
    let stream = ReadableStream::builder_bytes(source.clone())
        .strategy(ByteLengthQueuingStrategy::new(hwm))
        .spawn(spawn);
    settle().await;
    (stream, source)
}

mod demand {
    use super::*;

    #[test]
    fn read_owned_on_idle_source_pulls_once() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder_bytes(source.clone()).spawn(spawn);
            let (_locked, reader) = stream.get_byob_reader().unwrap();

            let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
            assert!(poll!(&mut read).is_pending());
            settle().await;
            assert_eq!(source.pulls(), 1);

            source.controller().enqueue(&b"late"[..]).unwrap();
            let (buf, n) = timeout(read).await.unwrap();
            assert_eq!(&buf[..n], b"late");
        });
    }

    #[test]
    fn byte_tee_branch_does_not_spin() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder_bytes(source.clone())
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn);
            let (branch, _other) = stream.tee().spawn(spawn).unwrap();
            let (_locked, reader) = branch.get_byob_reader().unwrap();

            let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
            assert!(poll!(&mut read).is_pending());
            settle().await;
            assert_eq!(source.pulls(), 1);

            source.controller().enqueue(&b"late"[..]).unwrap();
            let (buf, n) = timeout(read).await.unwrap();
            assert_eq!(&buf[..n], b"late");
        });
    }

    #[test]
    fn dropped_byob_request_does_not_spin() {
        run(|| async {
            let source = OnPull::new(|_, controller| {
                drop(controller.byob_request());
                Ok(())
            });
            let pulls = source.pulls.clone();
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            let (_locked, reader) = stream.get_byob_reader().unwrap();

            let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
            assert!(poll!(&mut read).is_pending());
            settle().await;
            assert_eq!(pulls.load(SeqCst), 1);

            // The buffer went back to the read, and a second read is new demand.
            let mut second = pin!(reader.read_owned(BytesMut::zeroed(8)));
            assert!(poll!(&mut second).is_pending());
            settle().await;
            assert_eq!(pulls.load(SeqCst), 2);
        });
    }

    #[test]
    fn polling_a_waiting_read_again_is_not_new_demand() {
        run(|| async {
            let (mut stream, source) = push_stream(0).await;
            let mut buf = [0; 8];
            let mut read = pin!(stream.read(&mut buf));
            for _ in 0..5 {
                assert!(poll!(&mut read).is_pending());
                settle().await;
            }
            assert_eq!(source.pulls(), 1);
        });
    }

    #[test]
    fn byte_read_at_hwm_zero() {
        fn stream() -> ReadableStream<Bytes, impl ReadableByteSource, ByteStream> {
            ReadableStream::builder_bytes(OnPull::new(|_, controller| controller.enqueue("ab")))
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn)
        }

        run(|| async {
            let (_locked, reader) = stream().get_reader().unwrap();
            assert_eq!(timeout(reader.read()).await.unwrap().unwrap(), "ab");

            let (_locked, reader) = stream().get_byob_reader().unwrap();
            assert_eq!(timeout(reader.read(&mut [0; 8])).await, Ok(2));
            let (_, n) = timeout(reader.read_owned(BytesMut::zeroed(8)))
                .await
                .unwrap();
            assert_eq!(n, 2);

            let n = timeout(stream().read(&mut [0; 8])).await.unwrap();
            assert_eq!(n, 2);
        });
    }

    #[test]
    fn async_read_drain_mid_pull_then_read() {
        struct Gated(Arc<Notify>, usize);
        impl ReadableByteSource for Gated {
            async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
                self.1 += 1;
                controller.enqueue(vec![self.1 as u8])?;
                self.0.notified().await;
                Ok(())
            }
        }

        run(|| async {
            let gate = Arc::new(Notify::new());
            let mut stream = ReadableStream::builder_bytes(Gated(gate.clone(), 0))
                .strategy(CountQueuingStrategy::new(1))
                .spawn(spawn);
            let mut buf = [0; 8];
            assert_eq!(timeout(stream.read(&mut buf)).await.unwrap(), 1);
            assert_eq!(buf[0], 1);

            // The first pull is still running, and has nothing more to give.
            let mut read = pin!(stream.read(&mut buf));
            assert!(poll!(&mut read).is_pending());
            gate.notify_one();
            assert_eq!(timeout(read).await.unwrap(), 1);
            assert_eq!(buf[0], 2);
        });
    }

    #[test]
    fn byte_prefills_to_hwm_after_start() {
        run(|| async {
            let source = OnPull::new(|_, controller| controller.enqueue("a"));
            let pulls = source.pulls.clone();
            let _stream = ReadableStream::builder_bytes(source)
                .strategy(ByteLengthQueuingStrategy::new(4))
                .spawn(spawn);
            settle().await;
            assert_eq!(pulls.load(SeqCst), 4);
        });
    }

    #[test]
    fn default_byte_stream_does_not_prefill() {
        run(|| async {
            let source = Push::default();
            let _stream = ReadableStream::builder_bytes(source.clone()).spawn(spawn);
            settle().await;
            assert_eq!(source.pulls(), 0);
            assert_eq!(source.controller().desired_size(), Some(0));
        });
    }

    #[test]
    fn byte_hwm_above_isize_max_still_prefills() {
        run(|| async {
            let (_stream, source) = push_stream(usize::MAX).await;
            assert_eq!(source.controller().desired_size(), Some(isize::MAX));
            assert_eq!(source.pulls(), 1);
        });
    }

    #[test]
    fn hwm_above_isize_max_still_prefills() {
        struct One(Arc<AtomicUsize>);
        impl ReadableSource<u32> for One {
            async fn pull(
                &mut self,
                controller: &mut ReadableStreamDefaultController<u32>,
            ) -> StreamResult<()> {
                self.0.fetch_add(1, SeqCst);
                assert_eq!(controller.desired_size(), Some(isize::MAX));
                Ok(())
            }
        }

        run(|| async {
            let pulls = Arc::new(AtomicUsize::new(0));
            let _stream = ReadableStream::builder(One(pulls.clone()))
                .strategy(CountQueuingStrategy::new(usize::MAX))
                .spawn(spawn);
            settle().await;
            assert_eq!(pulls.load(SeqCst), 1);
        });
    }

    // A read joining the line races the task going to sleep, so this needs separate threads.
    #[cfg(feature = "send")]
    #[test]
    fn racing_reads_never_miss_a_pull() {
        const CHUNKS: usize = 20_000;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let read = runtime.block_on(async {
            struct Counted(AtomicUsize);
            impl ReadableByteSource for Counted {
                async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
                    match self.0.fetch_add(1, SeqCst) {
                        CHUNKS => controller.close(),
                        _ => controller.enqueue("a"),
                    }
                }
            }
            let stream = ReadableStream::builder_bytes(Counted(AtomicUsize::new(0)))
                .strategy(CountQueuingStrategy::new(0))
                .spawn(tokio::spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let consumer = tokio::spawn(async move {
                let mut read = 0;
                loop {
                    let mut abandoned = Box::pin(reader.read());
                    if let std::task::Poll::Ready(chunk) = poll!(&mut abandoned) {
                        read += chunk.unwrap().map_or(0, |chunk| chunk.len());
                    }
                    drop(abandoned);
                    match reader.read().await.unwrap() {
                        Some(chunk) => read += chunk.len(),
                        None => return read,
                    }
                }
            });
            tokio::time::timeout(std::time::Duration::from_secs(20), consumer)
                .await
                .expect("the consumer finishes")
                .unwrap()
        });
        assert_eq!(read, CHUNKS);
    }
}

mod pull_in_progress {
    use super::*;

    #[derive(Default)]
    struct StuckPull {
        chunk: Option<&'static str>,
        cancels: Arc<Mutex<Vec<Option<String>>>>,
    }

    impl ReadableByteSource for StuckPull {
        async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
            if let Some(chunk) = self.chunk.take() {
                controller.enqueue(chunk)?;
            }
            pending().await
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            self.cancels
                .lock()
                .unwrap()
                .push(reason.map(|reason| reason.to_string()));
            Err("cleanup".into())
        }
    }

    #[test]
    fn byte_cancel_during_pull() {
        run(|| async {
            let source = StuckPull::default();
            let cancels = source.cancels.clone();
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let mut read = pin!(reader.read());
            assert!(poll!(&mut read).is_pending());
            settle().await;

            let cancelled = timeout(reader.cancel(Some("stop".into()))).await;
            assert_eq!(message(cancelled), "cleanup");
            assert_eq!(*cancels.lock().unwrap(), [Some("stop".to_string())]);
            assert_eq!(timeout(read).await, Ok(None));
            assert_eq!(timeout(reader.closed()).await, Ok(()));
        });
    }

    #[test]
    fn chunk_enqueued_mid_pull_is_delivered() {
        run(|| async {
            let source = StuckPull {
                chunk: Some("ab"),
                ..Default::default()
            };
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.read()).await.unwrap().unwrap(), "ab");
        });
    }

    #[test]
    fn cancel_returns_the_buffer_a_pull_was_filling() {
        struct HoldsRequest;
        impl ReadableByteSource for HoldsRequest {
            async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
                let _request = controller.byob_request();
                pending().await
            }
        }

        run(|| async {
            let stream = ReadableStream::builder_bytes(HoldsRequest).spawn(spawn);
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
            assert!(poll!(&mut read).is_pending());
            settle().await;

            assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
            let (buf, n) = timeout(read).await.unwrap();
            assert_eq!((buf.len(), n), (8, 0));
        });
    }

    #[test]
    fn cancel_does_not_wait_for_a_request_kept_outside_the_pull() {
        run(|| async {
            let (stream, source) = push_stream(0).await;
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
            assert!(poll!(&mut read).is_pending());
            let request = source.controller().byob_request().unwrap();

            assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
            let (_, n) = timeout(read).await.unwrap();
            assert_eq!(n, 0);
            assert!(request.respond(1).is_err());
        });
    }
}

mod ending {
    use super::*;

    #[test]
    fn byte_closed_waits_for_drain() {
        run(|| async {
            let (stream, source) = push_stream(8).await;
            let controller = source.controller();
            controller.enqueue("ab").unwrap();
            controller.close().unwrap();
            assert_eq!(controller.desired_size(), Some(6));
            assert!(controller.enqueue("c").is_err());
            assert!(controller.close().is_err());

            let (_locked, reader) = stream.get_reader().unwrap();
            let mut closed = pin!(reader.closed());
            assert!(poll!(&mut closed).is_pending());
            assert_eq!(timeout(reader.read()).await.unwrap().unwrap(), "ab");
            assert_eq!(timeout(closed).await, Ok(()));
            assert_eq!(controller.desired_size(), Some(0));
            assert_eq!(timeout(reader.read()).await, Ok(None));
        });
    }

    #[test]
    fn byte_first_error_wins() {
        run(|| async {
            let source = OnPull::new(|_, controller| {
                controller.error("first".into())?;
                controller.error("second".into())?;
                Err("third".into())
            });
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(message(timeout(reader.read()).await), "first");
            settle().await;
            assert_eq!(message(timeout(reader.closed()).await), "first");

            // Data still queued at close() leaves the stream open to an error.
            let (stream, source) = push_stream(8).await;
            let (_locked, reader) = stream.get_reader().unwrap();
            source.controller().enqueue("ab").unwrap();
            source.controller().close().unwrap();
            source.controller().error("late".into()).unwrap();
            assert_eq!(message(timeout(reader.read()).await), "late");
        });
    }

    #[test]
    fn byte_error_after_close_is_ignored() {
        run(|| async {
            let source = OnPull::new(|_, controller| {
                controller.close()?;
                controller.error("late".into())?;
                Err("later".into())
            });
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.read()).await, Ok(None));
            settle().await;
            assert_eq!(timeout(reader.closed()).await, Ok(()));
        });
    }

    #[test]
    fn byte_enqueue_then_pull_err_delivers_chunk() {
        run(|| async {
            let source = OnPull::new(|_, controller| {
                controller.enqueue("ab")?;
                Err("after".into())
            });
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.read()).await.unwrap().unwrap(), "ab");
            assert_eq!(message(timeout(reader.read()).await), "after");
        });
    }

    #[test]
    fn byte_cancel_while_closing_calls_source_cancel() {
        run(|| async {
            let (stream, source) = push_stream(8).await;
            source.controller().enqueue("ab").unwrap();
            source.controller().close().unwrap();
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.cancel(Some("stop".into()))).await, Ok(()));
            assert_eq!(*source.cancels.lock().unwrap(), [Some("stop".to_string())]);
            assert_eq!(timeout(reader.read()).await, Ok(None));

            // Closed for good this time, which leaves nothing to cancel.
            assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
            assert_eq!(source.cancels.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn respond_zero_is_an_error() {
        run(|| async {
            let refused = Arc::new(Mutex::new(None));
            let result = refused.clone();
            let source = OnPull::new(move |_, controller| {
                let request = controller.byob_request().expect("a read is waiting");
                *result.lock().unwrap() = Some(request.respond(0).is_err());
                let mut request = controller.byob_request().expect("the read still waits");
                request[..2].copy_from_slice(b"ok");
                request.respond(2)
            });
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            let (_locked, reader) = stream.get_byob_reader().unwrap();

            let (buf, n) = timeout(reader.read_owned(BytesMut::zeroed(8)))
                .await
                .unwrap();
            assert_eq!(&buf[..n], b"ok");
            assert_eq!(buf.len(), 8);
            assert_eq!(*refused.lock().unwrap(), Some(true));
        });
    }

    #[test]
    fn respond_zero_after_close_is_eof() {
        run(|| async {
            for (written, accepted) in [(0, true), (1, false)] {
                let responses = Arc::new(Mutex::new(Vec::new()));
                let log = responses.clone();
                let source = OnPull::new(move |_, controller| {
                    let request = controller.byob_request().expect("a read is waiting");
                    controller.close()?;
                    log.lock().unwrap().push(request.respond(written).is_ok());
                    Ok(())
                });
                let stream = ReadableStream::builder_bytes(source).spawn(spawn);
                let (_locked, reader) = stream.get_byob_reader().unwrap();

                let (buf, n) = timeout(reader.read_owned(BytesMut::zeroed(8)))
                    .await
                    .unwrap();
                assert_eq!((buf.len(), n), (8, 0));
                assert_eq!(*responses.lock().unwrap(), [accepted], "respond({written})");
            }
        });
    }
}

mod abandoned_reads {
    use super::*;

    #[test]
    fn cancelled_read_owned_keeps_bytes() {
        run(|| async {
            let (stream, source) = push_stream(0).await;
            let controller = source.controller();
            let (_locked, reader) = stream.get_byob_reader().unwrap();

            // Dropped before the bytes came.
            {
                let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
                assert!(poll!(&mut read).is_pending());
            }
            controller.enqueue("ab").unwrap();
            let (buf, n) = timeout(reader.read_owned(BytesMut::zeroed(8)))
                .await
                .unwrap();
            assert_eq!(&buf[..n], b"ab");

            // Dropped after the bytes came.
            {
                let mut read = pin!(reader.read_owned(BytesMut::zeroed(3)));
                assert!(poll!(&mut read).is_pending());
                controller.enqueue("cdefg").unwrap();
            }
            let (buf, n) = timeout(reader.read_owned(BytesMut::zeroed(8)))
                .await
                .unwrap();
            assert_eq!(&buf[..n], b"cdefg");

            // Dropped after the source filled the buffer.
            {
                let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
                assert!(poll!(&mut read).is_pending());
                let mut request = controller.clone().byob_request().unwrap();
                request[..2].copy_from_slice(b"hi");
                request.respond(2).unwrap();
            }
            let (buf, n) = timeout(reader.read_owned(BytesMut::zeroed(8)))
                .await
                .unwrap();
            assert_eq!(&buf[..n], b"hi");

            // Dropped while the source was filling the buffer.
            let mut request = {
                let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
                assert!(poll!(&mut read).is_pending());
                controller.clone().byob_request().unwrap()
            };
            request[..2].copy_from_slice(b"yo");
            request.respond(2).unwrap();
            let (buf, n) = timeout(reader.read_owned(BytesMut::zeroed(8)))
                .await
                .unwrap();
            assert_eq!(&buf[..n], b"yo");
        });
    }

    #[test]
    fn cancelled_byte_read_keeps_chunk() {
        run(|| async {
            let (stream, source) = push_stream(0).await;
            let (_locked, reader) = stream.get_reader().unwrap();
            {
                let mut read = pin!(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
            }
            source.controller().enqueue("ab").unwrap();
            settle().await;
            assert_eq!(timeout(reader.read()).await.unwrap().unwrap(), "ab");
        });
    }

    #[test]
    fn abandoned_read_keeps_order_for_the_next_reader() {
        run(|| async {
            let (stream, source) = push_stream(0).await;
            let (_locked, reader) = stream.get_reader().unwrap();
            {
                let mut read = pin!(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
                source.controller().enqueue("ab").unwrap();
                settle().await;
                source.controller().enqueue("cd").unwrap();
            }
            let (_locked, reader) = reader.release_lock().get_byob_reader().unwrap();
            let mut buf = [0; 4];
            assert_eq!(timeout(reader.read(&mut buf)).await, Ok(4));
            assert_eq!(&buf, b"abcd");
        });
    }

    #[test]
    fn abandoned_next_does_not_steal_from_other_readers() {
        run(|| async {
            let (mut stream, source) = push_stream(0).await;
            assert!(poll!(stream.next()).is_pending());
            settle().await;
            {
                let (_locked, reader) = stream.get_byob_reader().unwrap();
                settle().await;
                source.controller().enqueue("ab").unwrap();
                settle().await;
                assert_eq!(timeout(reader.read(&mut [0; 8])).await, Ok(2));
            }

            assert!(poll!(stream.next()).is_pending());
            settle().await;
            source.controller().enqueue("cd").unwrap();
            settle().await;
            assert_eq!(timeout(stream.read(&mut [0; 8])).await.unwrap(), 2);
        });
    }

    #[test]
    fn abandoned_async_read_hands_its_bytes_on() {
        run(|| async {
            let (mut stream, source) = push_stream(0).await;
            assert!(poll!(stream.read(&mut [0; 4])).is_pending());
            source.controller().enqueue("abcdef").unwrap();
            // The next buffer has less room than the one the bytes were meant for.
            let mut buf = [0; 3];
            assert_eq!(timeout(stream.read(&mut buf)).await.unwrap(), 3);
            assert_eq!(&buf, b"abc");
            source.controller().close().unwrap();
            let mut rest = Vec::new();
            timeout(stream.read_to_end(&mut rest)).await.unwrap();
            assert_eq!(rest, b"def");
        });
    }

    #[test]
    fn reads_dropped_oldest_first_keep_the_byte_order() {
        run(|| async {
            let (stream, source) = push_stream(0).await;
            let controller = source.controller();
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let read = |max| reader.read_owned(BytesMut::zeroed(max)).boxed_local();
            let mut reads = [read(2), read(2), read(8), read(8)];
            for read in &mut reads {
                assert!(poll!(read).is_pending());
            }
            controller.enqueue("abcde").unwrap();
            let mut request = controller.clone().byob_request().unwrap();
            request[..2].copy_from_slice(b"fg");
            request.respond(2).unwrap();
            controller.enqueue("hi").unwrap();
            for read in reads {
                drop(read);
            }

            // Part of what came back is handed out and comes back again.
            let mut first = read(1);
            let mut buf = [0; 16];
            assert_eq!(timeout(&mut first).await.unwrap().0, "a");
            assert_eq!(timeout(reader.read(&mut buf)).await, Ok(8));
            assert_eq!(&buf[..8], b"bcdefghi");
        });
    }

    #[test]
    fn bytes_that_come_back_twice_keep_their_place() {
        run(|| async {
            let (stream, source) = push_stream(0).await;
            let controller = source.controller();
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let read = |max| reader.read_owned(BytesMut::zeroed(max)).boxed_local();
            // It holds up the reads behind it, until it is dropped.
            let mut lent = read(8);
            let mut whole = read(8);
            assert!(poll!(&mut lent).is_pending());
            assert!(poll!(&mut whole).is_pending());
            let request = controller.clone().byob_request().unwrap();
            controller.enqueue("abcd").unwrap();
            controller.enqueue("ef").unwrap();
            drop(lent);
            let mut blocker = read(8);
            let mut parts = [read(1), read(1), read(8)];
            // "ef" went to nobody yet, so this read takes it at once.
            assert_eq!(timeout(&mut blocker).await.unwrap().1, 2);
            for part in &mut parts {
                assert!(poll!(part).is_pending());
            }
            // "abcd" comes back, and goes out again in three parts.
            drop(whole);
            for part in parts {
                drop(part);
            }
            controller.enqueue("gh").unwrap();
            let mut buf = [0; 16];
            assert_eq!(timeout(reader.read(&mut buf)).await, Ok(6));
            assert_eq!(&buf[..6], b"abcdgh");
            drop(request);
        });
    }

    // Enqueues, reads and abandoned reads race here, so this needs tasks on separate threads.
    #[cfg(feature = "send")]
    #[test]
    fn racing_abandoned_byte_reads_lose_and_reorder_nothing() {
        const CHUNKS: u32 = 20_000;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let received = runtime.block_on(async {
            let source = Push::default();
            let stream = ReadableStream::builder_bytes(source.clone()).spawn(tokio::spawn);
            while source.controller.lock().unwrap().is_none() {
                yield_now().await;
            }
            let controller = source.controller();
            tokio::spawn(async move {
                for i in 0..CHUNKS {
                    controller.enqueue(i.to_be_bytes().to_vec()).unwrap();
                    if i % 16 == 0 {
                        yield_now().await;
                    }
                }
                controller.close().unwrap();
            });

            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let consumer = tokio::spawn(async move {
                let mut received = Vec::new();
                for round in 0u32.. {
                    {
                        let mut read = Box::pin(reader.read_owned(BytesMut::zeroed(3)));
                        if let std::task::Poll::Ready(done) = poll!(&mut read) {
                            let (buf, n) = done.unwrap();
                            received.extend_from_slice(&buf[..n]);
                        }
                        for _ in 0..round % 64 {
                            std::hint::spin_loop();
                        }
                    }
                    let mut buf = [0; 7];
                    match reader.read(&mut buf).await.unwrap() {
                        0 => return received,
                        n => received.extend_from_slice(&buf[..n]),
                    }
                }
                unreachable!()
            });
            tokio::time::timeout(std::time::Duration::from_secs(20), consumer)
                .await
                .expect("the consumer finishes")
                .unwrap()
        });
        let expected: Vec<u8> = (0..CHUNKS).flat_map(u32::to_be_bytes).collect();
        assert!(received == expected, "bytes were lost or reordered");
    }
}

/// A `ByobRequest` that is still out while other calls reach the stream.
mod outstanding_request {
    use super::*;

    #[test]
    fn enqueued_bytes_wait_behind_the_read_that_lent_its_buffer() {
        run(|| async {
            for respond in [true, false] {
                let (stream, source) = push_stream(0).await;
                let (_locked, reader) = stream.get_byob_reader().unwrap();
                let mut first = pin!(reader.read_owned(BytesMut::zeroed(8)));
                let mut second = pin!(reader.read_owned(BytesMut::zeroed(8)));
                assert!(poll!(&mut first).is_pending());
                assert!(poll!(&mut second).is_pending());

                let mut request = source.controller().byob_request().unwrap();
                source.controller().enqueue("queued").unwrap();
                assert!(poll!(&mut second).is_pending());
                if respond {
                    request[..6].copy_from_slice(b"filled");
                    request.respond(6).unwrap();
                    let (buf, n) = timeout(first).await.unwrap();
                    assert_eq!(&buf[..n], b"filled");
                    let (buf, n) = timeout(second).await.unwrap();
                    assert_eq!(&buf[..n], b"queued");
                } else {
                    drop(request);
                    let (buf, n) = timeout(first).await.unwrap();
                    assert_eq!(&buf[..n], b"queued");
                    assert!(poll!(&mut second).is_pending());
                }
            }
        });
    }

    #[test]
    fn returning_the_buffer_refills_the_queue() {
        run(|| async {
            let (stream, source) = push_stream(4).await;
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
            assert!(poll!(&mut read).is_pending());
            let request = source.controller().byob_request().unwrap();
            source.controller().enqueue("full").unwrap();
            settle().await;
            let pulls = source.pulls();

            drop(request);
            assert_eq!(timeout(read).await.unwrap().1, 4);
            settle().await;
            assert_eq!(source.pulls(), pulls + 1);
        });
    }

    #[test]
    fn a_closed_stream_ends_the_read_when_its_task_is_gone() {
        run(|| async {
            let source = Push::default();
            let mut task = None;
            let stream = ReadableStream::builder_bytes(source.clone()).spawn(|future| {
                task = Some(spawn(future));
            });
            settle().await;
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let mut read = pin!(reader.read_owned(BytesMut::zeroed(8)));
            assert!(poll!(&mut read).is_pending());
            let _request = source.controller().byob_request().unwrap();
            source.controller().close().unwrap();
            assert!(poll!(&mut read).is_pending());

            task.unwrap().abort();
            assert_eq!(timeout(read).await.unwrap().1, 0);
        });
    }

    type ReadOwned<'a> = LocalBoxFuture<'a, StreamResult<(BytesMut, usize)>>;

    fn read_owned<'a>(
        reader: &'a ReadableStreamBYOBReader<Push, Locked>,
        fill: &'static [u8],
    ) -> ReadOwned<'a> {
        reader.read_owned(BytesMut::from(fill)).boxed_local()
    }

    /// Closes the stream with "a" delivered to the first read, and the second read's buffer lent.
    /// Dropping the first read then queues "a" behind the second.
    async fn close_behind_a_lent_buffer<'a>(
        reader: &'a ReadableStreamBYOBReader<Push, Locked>,
        source: &Push,
    ) -> (ReadOwned<'a>, ReadOwned<'a>, ByobRequest) {
        let mut delivered = read_owned(reader, b"....");
        let mut lent = read_owned(reader, b"....");
        assert!(poll!(&mut delivered).is_pending());
        assert!(poll!(&mut lent).is_pending());
        source.controller().enqueue("a").unwrap();
        let request = source.controller().byob_request().unwrap();
        source.controller().close().unwrap();
        (delivered, lent, request)
    }

    /// Keeps the first request it gets outside `pull()`, and enqueues from then on.
    #[derive(Default)]
    struct Offload {
        pulls: Arc<AtomicUsize>,
        lent: Arc<Mutex<Option<ByobRequest>>>,
    }

    impl ReadableByteSource for Offload {
        async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
            count_pull(&self.pulls).await;
            let mut lent = self.lent.lock().unwrap();
            if lent.is_none() {
                *lent = controller.byob_request();
                return Ok(());
            }
            controller.enqueue("ab")
        }
    }

    #[test]
    fn queued_bytes_behind_a_lent_buffer_are_not_demand() {
        run(|| async {
            let source = Offload::default();
            let (pulls, lent) = (source.pulls.clone(), source.lent.clone());
            let stream = ReadableStream::builder_bytes(source).spawn(spawn);
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let mut first = pin!(reader.read_owned(BytesMut::zeroed(4)));
            assert!(poll!(&mut first).is_pending());
            settle().await;
            let mut second = pin!(reader.read_owned(BytesMut::zeroed(4)));
            assert!(poll!(&mut second).is_pending());
            // Long enough for a source that is always ready to reach the limit.
            for _ in 0..2 * SPINNING {
                yield_now().await;
            }
            assert_eq!(pulls.load(SeqCst), 2);

            // The buffer comes back, so the first read takes the queued bytes and the second is
            // demand again.
            drop(lent.lock().unwrap().take());
            let (buf, n) = timeout(first).await.unwrap();
            assert_eq!(&buf[..n], b"ab");
            settle().await;
            assert_eq!(pulls.load(SeqCst), 3);
        });
    }

    /// Its `pull()` never ends. The request goes in `kept` if there is one, else the pull holds it.
    struct Stuck {
        controller: Arc<Mutex<Option<Controller>>>,
        kept: Option<Arc<Mutex<Option<ByobRequest>>>>,
        _alive: Arc<()>,
    }

    impl ReadableByteSource for Stuck {
        async fn pull(&mut self, controller: &mut Controller) -> StreamResult<()> {
            *self.controller.lock().unwrap() = Some(controller.clone());
            let mut request = controller.byob_request();
            if let Some(kept) = &self.kept {
                *kept.lock().unwrap() = request.take();
            }
            pending().await
        }
    }

    #[test]
    fn cancel_after_close_stops_the_pull_and_ends_the_read() {
        run(|| async {
            // A buffer held by the pull comes back. One kept outside it is given up.
            for (kept, expected) in [(None, &b"mine"[..]), (Some(Arc::default()), b"")] {
                let controller: Arc<Mutex<Option<Controller>>> = Arc::default();
                let alive = Arc::new(());
                let stream = ReadableStream::builder_bytes(Stuck {
                    controller: controller.clone(),
                    kept: kept.clone(),
                    _alive: alive.clone(),
                })
                .spawn(spawn);
                let (_locked, reader) = stream.get_byob_reader().unwrap();
                let mut read = pin!(reader.read_owned(BytesMut::from(&b"mine"[..])));
                assert!(poll!(&mut read).is_pending());
                settle().await;
                let controller: Controller = controller.lock().unwrap().take().unwrap();
                controller.close().unwrap();
                settle().await;
                assert!(poll!(&mut read).is_pending());

                assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
                assert_eq!(timeout(read).await, Ok((BytesMut::from(expected), 0)));
                settle().await;
                assert_eq!(Arc::strong_count(&alive), 1, "the source is still alive");
            }
        });
    }

    #[test]
    fn reads_left_at_end_of_stream_are_woken() {
        run(|| async {
            for cancel in [false, true] {
                let (stream, source) = push_stream(0).await;
                let (_locked, reader) = stream.get_byob_reader().unwrap();
                let (delivered, lent, _request) =
                    close_behind_a_lent_buffer(&reader, &source).await;
                drop(delivered);
                let mut next = read_owned(&reader, b"....");
                let mut last = read_owned(&reader, b"....");
                let wakes = Arc::new(CountWakes::default());
                let waker = Waker::from(wakes.clone());
                assert!(poll!(&mut next).is_pending());
                assert!(
                    last.poll_unpin(&mut Context::from_waker(&waker))
                        .is_pending()
                );

                if cancel {
                    assert_eq!(timeout(reader.cancel(None)).await, Ok(()));
                } else {
                    drop(lent);
                    assert_eq!(timeout(next).await.unwrap().1, 1);
                }
                settle().await;
                assert_eq!(wakes.0.load(SeqCst), 1, "after cancel: {cancel}");
                assert_eq!(timeout(last).await.unwrap().1, 0);
            }
        });
    }

    #[test]
    fn task_death_serves_queued_bytes_to_the_read_that_lent_its_buffer() {
        run(|| async {
            let source = Push::default();
            let mut task = None;
            let stream = ReadableStream::builder_bytes(source.clone()).spawn(|future| {
                task = Some(spawn(future));
            });
            settle().await;
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let (delivered, lent, _request) = close_behind_a_lent_buffer(&reader, &source).await;
            drop(delivered);

            task.unwrap().abort();
            let (buf, n) = timeout(lent).await.unwrap();
            assert_eq!(&buf[..n], b"a");
            assert_eq!(timeout(read_owned(&reader, b"....")).await.unwrap().1, 0);
        });
    }

    #[test]
    fn bytes_put_back_after_task_death_reach_the_read_that_lent_its_buffer() {
        run(|| async {
            let source = Push::default();
            let mut task = None;
            let stream = ReadableStream::builder_bytes(source.clone()).spawn(|future| {
                task = Some(spawn(future));
            });
            settle().await;
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let (delivered, lent, _request) = close_behind_a_lent_buffer(&reader, &source).await;

            task.unwrap().abort();
            settle().await;
            drop(delivered);
            let (buf, n) = timeout(lent).await.unwrap();
            assert_eq!(&buf[..n], b"a");
        });
    }
}

mod waiters {
    use super::*;

    #[test]
    fn byte_reader_ready_resolves() {
        run(|| async {
            let (stream, source) = push_stream(8).await;
            let (_locked, reader) = stream.get_reader().unwrap();
            {
                let mut ready = pin!(reader.ready());
                assert!(poll!(&mut ready).is_pending());
                source.controller().enqueue("ab").unwrap();
                assert_eq!(timeout(ready).await, Ok(()));
            }
            assert_eq!(timeout(reader.read()).await.unwrap().unwrap(), "ab");
            let mut ready = pin!(reader.ready());
            assert!(poll!(&mut ready).is_pending());
            source.controller().close().unwrap();
            assert_eq!(timeout(ready).await, Ok(()));

            let (stream, source) = push_stream(8).await;
            let (_locked, reader) = stream.get_reader().unwrap();
            let mut ready = pin!(reader.ready());
            assert!(poll!(&mut ready).is_pending());
            source.controller().error("boom".into()).unwrap();
            assert_eq!(message(timeout(ready).await), "boom");
        });
    }

    struct PanicsOnPull;

    impl ReadableByteSource for PanicsOnPull {
        async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
            panic!("the source panics, as this test wants");
        }
    }

    #[test]
    fn byte_waiters_get_task_dropped() {
        run(|| async {
            let stream = ReadableStream::builder_bytes(PanicsOnPull).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            let (read, ready, closed) =
                timeout(async { futures::join!(reader.read(), reader.ready(), reader.closed()) })
                    .await;
            assert_eq!(read, Err(StreamError::TaskDropped));
            assert_eq!(ready, Err(StreamError::TaskDropped));
            assert_eq!(closed, Err(StreamError::TaskDropped));

            // The same for a task that never ran at all.
            let (stream, task) = ReadableStream::builder_bytes(PanicsOnPull).prepare();
            let (_locked, reader) = stream.get_byob_reader().unwrap();
            let mut buf = [0; 8];
            let mut read = pin!(reader.read(&mut buf));
            let mut read_owned = pin!(reader.read_owned(BytesMut::zeroed(8)));
            let mut closed = pin!(reader.closed());
            assert!(poll!(&mut read).is_pending());
            assert!(poll!(&mut read_owned).is_pending());
            assert!(poll!(&mut closed).is_pending());
            drop(task);
            assert_eq!(timeout(read).await, Err(StreamError::TaskDropped));
            let read_owned = timeout(read_owned).await;
            assert_eq!(read_owned.unwrap_err(), StreamError::TaskDropped);
            assert_eq!(timeout(closed).await, Err(StreamError::TaskDropped));
        });
    }

    /// How many references to its waker a future leaves behind when it is dropped unfinished.
    fn wakers_left_by(future: impl Future) -> usize {
        let waker = Arc::new(CountWakes::default());
        {
            let mut future = pin!(future);
            let task_waker = Waker::from(waker.clone());
            let mut cx = Context::from_waker(&task_waker);
            assert!(future.as_mut().poll(&mut cx).is_pending());
        }
        Arc::strong_count(&waker) - 1
    }

    #[test]
    fn dropped_waiters_leave_no_waker() {
        struct Idle;
        impl ReadableSource<u32> for Idle {}

        run(|| async {
            let stream = ReadableStream::builder(Idle).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(wakers_left_by(reader.closed()), 0, "default closed()");
            assert_eq!(wakers_left_by(reader.ready()), 0, "default ready()");
        });
    }

    #[test]
    fn dropped_byte_waiters_leave_no_waker() {
        run(|| async {
            let (stream, _source) = push_stream(0).await;
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(wakers_left_by(reader.closed()), 0, "byte closed()");
            assert_eq!(wakers_left_by(reader.ready()), 0, "byte ready()");
            assert_eq!(wakers_left_by(reader.read()), 0, "byte read()");

            let (_locked, reader) = reader.release_lock().get_byob_reader().unwrap();
            assert_eq!(wakers_left_by(reader.closed()), 0, "BYOB closed()");
            assert_eq!(wakers_left_by(reader.read(&mut [0; 4])), 0, "BYOB read()");
            let read = reader.read_owned(BytesMut::zeroed(4));
            assert_eq!(wakers_left_by(read), 0, "read_owned()");
        });
    }
}

mod dropped_handles {
    use super::*;

    #[test]
    fn byte_task_ends_after_abandoned_read() {
        run(|| async {
            let source = Push::default();
            let mut task = None;
            let stream = ReadableStream::builder_bytes(source.clone()).spawn(|future| {
                task = Some(spawn(future));
            });
            let (locked, reader) = stream.get_reader().unwrap();
            {
                let mut read = pin!(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
            }
            drop((stream, locked, reader));
            timeout(task.unwrap()).await.unwrap();
            assert_eq!(Arc::strong_count(&source.alive), 1, "the source is dropped");
            assert!(source.cancels.lock().unwrap().is_empty());
            assert!(source.controller().enqueue("ab").is_err());
        });
    }

    #[test]
    fn dropping_byte_handles_mid_pull_drops_source() {
        struct Stuck(#[allow(dead_code)] Arc<()>);
        impl ReadableByteSource for Stuck {
            async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
                pending().await
            }
        }

        run(|| async {
            let alive = Arc::new(());
            let stream = ReadableStream::builder_bytes(Stuck(alive.clone()))
                .strategy(CountQueuingStrategy::new(1))
                .spawn(spawn);
            let (locked, reader) = stream.get_reader().unwrap();
            {
                let mut read = pin!(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
            }
            drop((stream, locked, reader));
            settle().await;
            assert_eq!(Arc::strong_count(&alive), 1);
        });
    }
}
