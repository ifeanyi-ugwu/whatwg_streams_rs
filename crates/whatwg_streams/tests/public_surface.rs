//! How the public types behave where their signatures alone do not tell.

mod support;

use support::{run, spawn, timeout};
use whatwg_streams::{
    ReadableByteStreamController, ReadableStream, ReadableStreamDefaultController, StreamError,
    StreamResult, TransformStreamDefaultController, WritableStreamDefaultController,
};

async fn read_all<T: Send + 'static>(stream: ReadableStream<T>) -> StreamResult<Vec<T>> {
    let reader = stream.get_reader();
    let mut chunks = Vec::new();
    while let Some(chunk) = timeout(reader.read()).await? {
        chunks.push(chunk);
    }
    Ok(chunks)
}

/// Lets every task run until none has anything left to do.
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

mod ready_made_sources {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn from_iterator_accepts_a_collection() {
        run(|| async {
            let set = BTreeSet::from([3, 1, 2]);

            let stream = ReadableStream::from_iterator(set).spawn(spawn);

            assert_eq!(read_all(stream).await, Ok(vec![1, 2, 3]));
        });
    }

    #[test]
    fn from_stream_accepts_unfold() {
        run(|| async {
            let numbers =
                futures::stream::unfold(0, |n| async move { (n < 3).then_some((n, n + 1)) });

            let stream = ReadableStream::from_stream(numbers).spawn(spawn);

            assert_eq!(read_all(stream).await, Ok(vec![0, 1, 2]));
        });
    }

    #[test]
    fn try_from_stream_accepts_try_unfold() {
        run(|| async {
            let numbers = futures::stream::try_unfold(0, |n| async move {
                if n == 2 {
                    return Err(StreamError::from("no more"));
                }
                Ok(Some((n, n + 1)))
            });
            let reader = ReadableStream::try_from_stream(numbers)
                .spawn(spawn)
                .get_reader();

            assert_eq!(timeout(reader.read()).await, Ok(Some(0)));
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            let error = timeout(reader.read()).await.unwrap_err();
            assert_eq!(error.to_string(), "no more");
        });
    }
}

#[cfg(feature = "send")]
mod strategies {
    use super::*;
    use futures::channel::oneshot;
    use std::{
        sync::{Arc, Barrier, Mutex, OnceLock},
        thread,
    };
    use whatwg_streams::{
        QueuingStrategy, ReadableSource, ReadableStreamDefaultController, WritableSink,
        WritableStream, WritableStreamDefaultController,
    };

    type Enqueue = Arc<dyn Fn(u32) + Send + Sync>;

    /// Chunk 1 is measured by two strategies at the same time, and each then enqueues a 0 on the
    /// other's stream.
    #[derive(Clone)]
    struct Crossing {
        both_measure: Arc<Barrier>,
        other: Arc<OnceLock<Enqueue>>,
    }

    impl Crossing {
        fn pair() -> [Self; 2] {
            let both_measure = Arc::new(Barrier::new(2));
            [(); 2].map(|()| Self {
                both_measure: both_measure.clone(),
                other: Arc::default(),
            })
        }
    }

    impl QueuingStrategy<u32> for Crossing {
        fn size(&self, chunk: &u32) -> usize {
            if *chunk == 1 {
                self.both_measure.wait();
                self.other.get().unwrap()(0);
            }
            1
        }

        fn high_water_mark(&self) -> usize {
            10
        }
    }

    async fn enqueue_on_both([first, second]: [Crossing; 2], enqueue: [Enqueue; 2]) {
        let _ = first.other.set(enqueue[1].clone());
        let _ = second.other.set(enqueue[0].clone());
        let finished = enqueue.map(|enqueue| {
            let (done, finished) = oneshot::channel();
            thread::spawn(move || {
                enqueue(1);
                let _ = done.send(());
            });
            finished
        });
        for finished in finished {
            timeout(finished).await.unwrap();
        }
    }

    #[derive(Clone, Default)]
    struct Push(Arc<Mutex<Option<ReadableStreamDefaultController<u32>>>>);

    impl ReadableSource<u32> for Push {
        async fn start(
            &mut self,
            controller: &mut ReadableStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            *self.0.lock().unwrap() = Some(controller.clone());
            Ok(())
        }
    }

    #[test]
    fn strategies_on_two_threads_do_not_deadlock() {
        run(|| async {
            let strategies = Crossing::pair();
            let push = [Push::default(), Push::default()];
            let _streams = [0, 1].map(|i| {
                ReadableStream::builder(push[i].clone())
                    .strategy(strategies[i].clone())
                    .spawn(spawn)
            });
            tokio::task::yield_now().await;

            let enqueue = push.map(|push| {
                let controller = push.0.lock().unwrap().clone().unwrap();
                Arc::new(move |chunk| controller.enqueue(chunk).unwrap()) as Enqueue
            });
            enqueue_on_both(strategies, enqueue).await;
        });
    }

    struct Discard;

    impl WritableSink<u32> for Discard {
        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    #[test]
    fn writers_on_two_threads_do_not_deadlock() {
        run(|| async {
            let strategies = Crossing::pair();

            let enqueue = strategies.clone().map(|strategy| {
                let stream = WritableStream::builder(Discard)
                    .strategy(strategy)
                    .spawn(spawn);
                let writer = stream.get_writer();
                Arc::new(move |chunk| writer.enqueue(chunk).unwrap()) as Enqueue
            });
            enqueue_on_both(strategies, enqueue).await;
        });
    }
}

mod abort_signal {
    use super::*;
    use whatwg_streams::{
        AbortController, ReadableSource, StreamPipeOptions, WritableSink, WritableStream,
    };

    struct Idle;

    impl ReadableSource<u32> for Idle {}

    /// Discards its chunks. For each one it first runs a pipe that ends only with the sink's signal.
    struct Nested;

    impl WritableSink<u32> for Nested {
        async fn write(
            &mut self,
            _chunk: u32,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            let mut source = ReadableStream::builder(Idle).spawn(spawn);
            let mut destination = WritableStream::builder(Unused).spawn(spawn);
            let options = StreamPipeOptions::new().signal(controller.signal());
            source.pipe_to(&mut destination, Some(options)).await
        }
    }

    struct Unused;

    impl WritableSink<u32> for Unused {
        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    #[test]
    fn a_sink_passes_its_signal_to_a_pipe() {
        run(|| async {
            let reason = StreamError::from("stop");
            let writer = WritableStream::builder(Nested).spawn(spawn).get_writer();
            let write = writer.write(1);

            timeout(writer.abort(Some(reason.clone()))).await.unwrap();

            assert_eq!(timeout(write).await, Err(reason));
        });
    }

    #[test]
    fn a_clone_of_the_options_shares_the_signal() {
        run(|| async {
            let controller = AbortController::new();
            let options = StreamPipeOptions::new().signal(controller.signal());
            let pipe = async |options| {
                let mut source = ReadableStream::builder(Idle).spawn(spawn);
                let mut destination = WritableStream::builder(Unused).spawn(spawn);
                source.pipe_to(&mut destination, Some(options)).await
            };
            let stop = async {
                settle().await;
                controller.abort(Some(StreamError::Closed));
            };

            let pipes = futures::future::join3(pipe(options.clone()), pipe(options), stop);

            let (one, two, ()) = timeout(pipes).await;
            assert_eq!(
                (one, two),
                (Err(StreamError::Closed), Err(StreamError::Closed))
            );
        });
    }

    #[test]
    fn debug_shows_whether_it_fired_and_why() {
        let controller = AbortController::new();
        assert_eq!(
            format!("{:?}", controller.signal()),
            "AbortSignal { aborted: false, reason: None }"
        );
        controller.abort(Some(StreamError::Closed));
        assert_eq!(
            format!("{:?}", controller.signal()),
            "AbortSignal { aborted: true, reason: Some(Closed) }"
        );
    }

    #[test]
    fn with_abort_returns_the_reason_or_the_result() {
        run(|| async {
            let controller = AbortController::new();
            let signal = controller.signal();
            assert_eq!(timeout(signal.with_abort(async { 1 })).await, Ok(1));

            let reason = StreamError::from("stop");
            let stopped = signal.with_abort(std::future::pending::<()>());
            controller.abort(Some(reason.clone()));

            assert_eq!(timeout(stopped).await, Err(reason));
            // Whatever is ready wins over a signal that has fired.
            assert_eq!(timeout(signal.with_abort(async { 2 })).await, Ok(2));
        });
    }
}

mod transforms_from_parts {
    use super::*;
    use std::sync::{Arc, Mutex};
    use whatwg_streams::{TransformStream, Transformer};

    type Reasons = Arc<Mutex<Vec<Option<StreamError>>>>;

    struct Add {
        amount: u32,
        cancelled_with: Reasons,
    }

    impl Transformer<u32, u32> for Add {
        async fn transform(
            &mut self,
            chunk: u32,
            controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            controller.enqueue(chunk + self.amount)
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            self.cancelled_with.lock().unwrap().push(reason);
            Ok(())
        }
    }

    /// Two transforms in a row, and what their `cancel()`s were given.
    fn two_stages() -> (TransformStream<u32, u32>, Reasons) {
        let cancelled_with = Reasons::default();
        let stage = |amount| {
            let cancelled_with = cancelled_with.clone();
            TransformStream::builder(Add {
                amount,
                cancelled_with,
            })
            .spawn(spawn)
        };
        let (between, writable) = stage(1).split();
        let readable = between.pipe_through(stage(10), None).spawn(spawn);
        (
            TransformStream::from_parts(readable, writable),
            cancelled_with,
        )
    }

    #[test]
    fn two_stages_are_one_transform_in_a_pipe() {
        run(|| async {
            let (transform, cancelled_with) = two_stages();

            let output = ReadableStream::from_vec(vec![1, 2, 3])
                .spawn(spawn)
                .pipe_through(transform, None)
                .spawn(spawn);

            assert_eq!(read_all(output).await, Ok(vec![12, 13, 14]));
            assert!(cancelled_with.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn a_dropped_side_reaches_the_other_through_the_stages() {
        run(|| async {
            let (readable, writable) = two_stages().0.split();
            let writer = writable.get_writer();
            drop(readable);
            assert_eq!(timeout(writer.closed()).await, Err(StreamError::Canceled));

            let (readable, writable) = two_stages().0.split();
            drop(writable);
            assert_eq!(
                timeout(readable.get_reader().read()).await,
                Err(StreamError::WritableDropped)
            );
        });
    }

    #[test]
    fn a_cancel_reaches_the_first_stage() {
        run(|| async {
            let (transform, cancelled_with) = two_stages();
            let (readable, _writable) = transform.split();

            assert_eq!(
                timeout(readable.cancel(Some(StreamError::from("enough")))).await,
                Ok(())
            );
            settle().await;

            let reasons = cancelled_with.lock().unwrap();
            let reasons: Vec<_> = reasons.iter().flatten().map(|r| r.to_string()).collect();
            assert_eq!(reasons, ["enough", "enough"]);
        });
    }

    #[test]
    fn sides_that_nothing_connects_do_not_affect_each_other() {
        run(|| async {
            let (_, unused) = two_stages().0.split();
            let readable = ReadableStream::from_vec(vec![1]).spawn(spawn);

            let (readable, writable) = TransformStream::from_parts(readable, unused).split();
            drop(writable);
            settle().await;

            assert_eq!(read_all(readable).await, Ok(vec![1]));
        });
    }
}

mod controllers_know_the_end {
    use super::*;
    use std::sync::mpsc;
    use whatwg_streams::{ByteStream, Bytes, ReadableByteSource, TransformStream, Transformer};

    /// Hands its controller out and gives nothing.
    struct Bytewise(mpsc::Sender<ReadableByteStreamController>);

    impl ReadableByteSource for Bytewise {
        async fn start(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            self.0.send(controller.clone()).unwrap();
            Ok(())
        }

        async fn pull(&mut self, _: &mut ReadableByteStreamController) -> StreamResult<()> {
            std::future::pending().await
        }
    }

    async fn byte_stream() -> (
        ReadableStream<Bytes, ByteStream>,
        ReadableByteStreamController,
    ) {
        let (tx, rx) = mpsc::channel();
        let stream = ReadableStream::builder_bytes(Bytewise(tx)).spawn(spawn);
        settle().await;
        (stream, rx.recv().unwrap())
    }

    #[test]
    fn a_byte_controller() {
        run(|| async {
            let (stream, controller) = byte_stream().await;
            assert!(!controller.is_closed_or_errored());
            controller.enqueue("ab").unwrap();
            controller.close().unwrap();
            assert!(controller.is_closed_or_errored(), "closing");
            timeout(stream.cancel(None)).await.unwrap();
            assert!(controller.is_closed_or_errored(), "closed");

            let (stream, controller) = byte_stream().await;
            let cancel = stream.cancel(None);
            assert!(controller.is_closed_or_errored(), "cancelled");
            timeout(cancel).await.unwrap();

            let (_stream, controller) = byte_stream().await;
            controller.error("broken".into());
            assert!(controller.is_closed_or_errored(), "errored");

            let (stream, controller) = byte_stream().await;
            drop(stream);
            settle().await;
            assert!(controller.is_closed_or_errored(), "dropped");
        });
    }

    struct Tell(mpsc::Sender<TransformStreamDefaultController<u32>>);

    impl Transformer<u32, u32> for Tell {
        async fn start(
            &mut self,
            controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            self.0.send(controller.clone()).unwrap();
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

    async fn transform() -> (
        TransformStream<u32, u32>,
        TransformStreamDefaultController<u32>,
    ) {
        let (tx, rx) = mpsc::channel();
        let stream = TransformStream::builder(Tell(tx)).spawn(spawn);
        settle().await;
        (stream, rx.recv().unwrap())
    }

    #[test]
    fn a_transform_controller() {
        run(|| async {
            let (_stream, controller) = transform().await;
            assert!(!controller.is_closed_or_errored());
            controller.terminate();
            assert!(controller.is_closed_or_errored(), "terminated");

            let (_stream, controller) = transform().await;
            controller.error("broken".into());
            assert!(controller.is_closed_or_errored(), "errored");

            let (stream, controller) = transform().await;
            let (readable, _writable) = stream.split();
            let cancel = readable.cancel(None);
            assert!(controller.is_closed_or_errored(), "cancelled");
            timeout(cancel).await.unwrap();

            let (stream, controller) = transform().await;
            let (readable, _writable) = stream.split();
            drop(readable);
            settle().await;
            assert!(controller.is_closed_or_errored(), "dropped");
        });
    }
}

/// None of them can fail, so none has a result to handle.
#[test]
fn error_and_terminate_return_nothing() {
    let _: fn(&ReadableStreamDefaultController<u32>, StreamError) =
        ReadableStreamDefaultController::error;
    let _: fn(&ReadableByteStreamController, StreamError) = ReadableByteStreamController::error;
    let _: fn(&WritableStreamDefaultController, StreamError) =
        WritableStreamDefaultController::error;
    let _: fn(&TransformStreamDefaultController<u32>, StreamError) =
        TransformStreamDefaultController::error;
    let _: fn(&TransformStreamDefaultController<u32>) = TransformStreamDefaultController::terminate;
}

mod bytes {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};
    use whatwg_streams::{BackpressureMode, BytesMut, ReadableByteSource};

    /// Enqueues three bytes for each pull.
    #[derive(Clone, Default)]
    struct Threes {
        pulls: Arc<AtomicUsize>,
    }

    impl ReadableByteSource for Threes {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            self.pulls.fetch_add(1, SeqCst);
            controller.enqueue("abc")
        }
    }

    /// `BytesMut::with_capacity` has a length of 0. Read as the end of the stream, it would stop a read
    /// loop before the first chunk.
    #[test]
    fn empty_read_owned_is_an_error() {
        run(|| async {
            for closed in [false, true] {
                let stream = ReadableStream::builder_bytes(Threes::default()).spawn(spawn);
                if closed {
                    stream.cancel(None).await.unwrap();
                }
                let reader = stream.get_byob_reader();

                let empty = timeout(reader.read_owned(BytesMut::with_capacity(8))).await;
                assert!(
                    matches!(empty, Err(StreamError::InvalidArgument(_))),
                    "closed: {closed}, {empty:?}"
                );

                let buffer = timeout(reader.read_owned(BytesMut::zeroed(8)))
                    .await
                    .unwrap();
                assert_eq!(&buffer[..], if closed { "" } else { "abc" }.as_bytes());
                assert_eq!(timeout(reader.read(&mut [])).await, Ok(0));
            }
        });
    }

    /// A buffer longer than the read would pass on the zeros behind the bytes, from the queue or from a
    /// source that fills the buffer.
    #[test]
    fn read_owned_returns_only_the_bytes_read() {
        run(|| async {
            for fills_buffer in [false, true] {
                let stream = ReadableStream::builder_bytes(Once { fills_buffer }).spawn(spawn);
                let reader = stream.get_byob_reader();

                let read = timeout(reader.read_owned(BytesMut::zeroed(8))).await;
                let buffer = read.unwrap();
                assert_eq!(buffer, "abc", "fills_buffer: {fills_buffer}");
                assert!(buffer.capacity() >= 8, "fills_buffer: {fills_buffer}");
                let chunk = buffer.clone().freeze();
                assert_eq!(chunk, "abc");

                let mut again = buffer;
                let allocation = again.as_ptr();
                again.resize(8, 0);
                let end = timeout(reader.read_owned(again)).await.unwrap();
                assert!(end.is_empty(), "fills_buffer: {fills_buffer}, {end:?}");
                assert_eq!(end.as_ptr(), allocation);
            }
        });
    }

    /// Gives three bytes and closes.
    struct Once {
        fills_buffer: bool,
    }

    impl ReadableByteSource for Once {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            if self.fills_buffer {
                let mut request = controller.byob_request().unwrap();
                request[..3].copy_from_slice(b"abc");
                request.respond(3)?;
            } else {
                controller.enqueue("abc")?;
            }
            controller.close()
        }
    }

    /// Passes on what a file or a socket gave it, which is nothing at the end.
    #[derive(Clone, Default)]
    struct ForgetsToClose {
        enqueued: Arc<Mutex<Option<StreamResult<()>>>>,
    }

    impl ReadableByteSource for ForgetsToClose {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            let enqueued = controller.enqueue(Vec::new());
            *self.enqueued.lock().unwrap() = Some(enqueued.clone());
            enqueued
        }
    }

    #[test]
    fn empty_enqueue_is_an_error() {
        run(|| async {
            let source = ForgetsToClose::default();
            let stream = ReadableStream::builder_bytes(source.clone()).spawn(spawn);

            let read = timeout(stream.get_reader().read()).await;

            assert!(
                matches!(read, Err(StreamError::InvalidArgument(_))),
                "{read:?}"
            );
            assert_eq!(source.enqueued.lock().unwrap().take(), Some(read.map(drop)));
        });
    }

    #[test]
    fn byte_hwm_is_bytes() {
        run(|| async {
            for (high_water_mark, pulls) in [(0, 0), (3, 1), (4, 2), (7, 3)] {
                let source = Threes::default();
                let _stream = ReadableStream::builder_bytes(source.clone())
                    .high_water_mark(high_water_mark)
                    .spawn(spawn);
                settle().await;
                assert_eq!(source.pulls.load(SeqCst), pulls, "mark: {high_water_mark}");
            }
        });
    }

    /// Only the second branch is left unread, so its mark alone bounds what is pulled.
    #[test]
    fn a_byte_tee_gives_each_branch_its_own_mark() {
        run(|| async {
            for (marks, pulls) in [([4, 7], 3), ([7, 4], 2)] {
                let source = Threes::default();
                let (first, _second) = ReadableStream::builder_bytes(source.clone())
                    .spawn(spawn)
                    .tee()
                    .backpressure_mode(BackpressureMode::SlowestConsumer)
                    .high_water_mark(100)
                    .branch1_high_water_mark(marks[0])
                    .branch2_high_water_mark(marks[1])
                    .spawn(spawn);
                let reader = first.get_reader();
                spawn(Box::pin(async move {
                    while let Ok(Some(_)) = reader.read().await {}
                }));
                settle().await;
                assert_eq!(source.pulls.load(SeqCst), pulls, "marks: {marks:?}");
            }
        });
    }

    #[test]
    fn a_byte_tee_takes_a_mark_for_each_branch() {
        run(|| async {
            for (marks, pulls) in [([0, 0], 0), ([4, 7], 2), ([7, 4], 2), ([7, 7], 3)] {
                let source = Threes::default();
                let _branches = ReadableStream::builder_bytes(source.clone())
                    .spawn(spawn)
                    .tee()
                    .backpressure_mode(BackpressureMode::SlowestConsumer)
                    .high_water_mark(100)
                    .branch1_high_water_mark(marks[0])
                    .branch2_high_water_mark(marks[1])
                    .spawn(spawn);
                settle().await;
                assert_eq!(source.pulls.load(SeqCst), pulls, "marks: {marks:?}");
            }
        });
    }
}

mod flush {
    use super::*;
    use futures::{AsyncWriteExt, SinkExt};
    use std::sync::{Arc, Mutex};
    use whatwg_streams::{WritableSink, WritableStream};

    struct Slow(Arc<Mutex<Vec<Vec<u8>>>>);

    impl WritableSink<Vec<u8>> for Slow {
        async fn write(
            &mut self,
            chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            settle().await;
            self.0.lock().unwrap().push(chunk);
            Ok(())
        }
    }

    #[test]
    fn a_stream_flushes_with_both_extension_traits_in_scope() {
        run(|| async {
            let written = Arc::new(Mutex::new(Vec::new()));
            let mut stream = WritableStream::builder(Slow(written.clone())).spawn(spawn);
            timeout(stream.feed(b"ab".to_vec())).await.unwrap();
            timeout(stream.write_all(b"cd")).await.unwrap();

            timeout(stream.flush()).await.unwrap();

            assert_eq!(*written.lock().unwrap(), [b"ab", b"cd"]);
            assert_eq!(timeout(stream.close()).await, Ok(()));
        });
    }
}

mod async_write {
    use super::*;
    use futures::AsyncWriteExt;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use whatwg_streams::{Bytes, BytesMut, FromByteSlice, WritableSink, WritableStream};

    #[derive(Clone)]
    struct Collect(Arc<Mutex<Vec<u8>>>);

    impl<T: AsRef<[u8]> + Send + 'static> WritableSink<T> for Collect {
        async fn write(
            &mut self,
            chunk: T,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.0.lock().unwrap().extend_from_slice(chunk.as_ref());
            Ok(())
        }
    }

    async fn written_as<T: FromByteSlice + AsRef<[u8]> + Send + 'static>() -> Vec<u8> {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut stream = WritableStream::<T>::builder(Collect(written.clone())).spawn(spawn);
        timeout(stream.write_all(b"ab")).await.unwrap();
        timeout(stream.write_all(b"cd")).await.unwrap();
        timeout(stream.close()).await.unwrap();
        written.lock().unwrap().clone()
    }

    #[test]
    fn bytes_stream_is_async_write() {
        run(|| async {
            assert_eq!(written_as::<Bytes>().await, b"abcd");
            assert_eq!(written_as::<BytesMut>().await, b"abcd");
            assert_eq!(written_as::<Vec<u8>>().await, b"abcd");
            assert_eq!(written_as::<Box<[u8]>>().await, b"abcd");
            assert_eq!(written_as::<Arc<[u8]>>().await, b"abcd");
        });
    }

    #[test]
    fn a_reference_counted_slice_is_made_from_bytes() {
        assert_eq!(*Rc::<[u8]>::from_byte_slice(b"ab"), *b"ab");
    }
}

/// Each `expect` fails to compile if the line below it gives no warning.
#[test]
#[deny(unfulfilled_lint_expectations)]
fn a_builder_dropped_unused_is_a_warning() {
    use whatwg_streams::{IdentityTransformer, StreamPipeOptions, TransformStream, WritableStream};

    struct Discard;

    impl whatwg_streams::WritableSink<u32> for Discard {
        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    run(|| async {
        let stream = || ReadableStream::from_vec(vec![1]).spawn(spawn);
        let transform = TransformStream::builder(IdentityTransformer::new()).spawn(spawn);

        #[expect(unused_must_use)]
        ReadableStream::from_vec(vec![1]);
        #[expect(unused_must_use)]
        WritableStream::builder(Discard);
        #[expect(unused_must_use)]
        TransformStream::builder(IdentityTransformer::<u32>::new());
        #[expect(unused_must_use)]
        stream().pipe_through(transform, None);
        #[expect(unused_must_use)]
        stream().tee();
        #[expect(unused_must_use)]
        StreamPipeOptions::new().prevent_close(true);
    });
}
