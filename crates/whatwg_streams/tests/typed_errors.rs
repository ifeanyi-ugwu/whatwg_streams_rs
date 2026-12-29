//! Which error a caller gets back, and whether it still has its type.

mod support;

use bytes::BytesMut;
use std::{
    error::Error,
    fmt,
    sync::{Arc, Mutex},
};
use support::{run, spawn, timeout};
use whatwg_streams::{
    AbortController, IdentityTransformer, QueuingStrategy, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamPipeOptions, StreamResult, TeeCancelReasons, TransformStream,
    TransformStreamDefaultController, Transformer, WritableSink, WritableStream,
    WritableStreamDefaultController, impl_stream_error_from,
};

#[derive(Debug)]
struct Timeout;

impl fmt::Display for Timeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("timed out")
    }
}

impl Error for Timeout {}

#[derive(Debug, PartialEq)]
struct BadRecord(u32);

impl fmt::Display for BadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bad record {}", self.0)
    }
}

impl Error for BadRecord {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&Timeout)
    }
}

impl_stream_error_from!(BadRecord);

/// The error and its sources, as error reporters print them.
fn chain(error: &dyn Error) -> Vec<String> {
    std::iter::successors(Some(error), |&error| error.source())
        .map(ToString::to_string)
        .collect()
}

#[test]
fn error_chain_prints_once() {
    let error = StreamError::from(BadRecord(2));

    assert_eq!(chain(&error), ["bad record 2", "timed out"]);
    let StreamError::Other(wrapped) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(chain(wrapped), ["bad record 2", "timed out"]);
}

#[test]
fn downcast_finds_the_wrapped_error_only() {
    let boxed = StreamError::other_boxed(Box::new(BadRecord(2)));

    assert_eq!(boxed.downcast_ref(), Some(&BadRecord(2)));
    assert!(boxed.downcast_ref::<Timeout>().is_none());
    assert!(StreamError::Closed.downcast_ref::<BadRecord>().is_none());

    let StreamError::Other(wrapped) = boxed else {
        panic!("{boxed:?}");
    };
    assert_eq!(wrapped.downcast_ref(), Some(&BadRecord(2)));
    assert!(wrapped.downcast_ref::<Timeout>().is_none());
}

#[test]
fn boxing_a_stream_error_does_not_hide_it() {
    fn boxed(error: StreamError) -> StreamError {
        #[cfg(feature = "send")]
        let result: Result<(), Box<dyn Error + Send + Sync>> = Err(error.into());
        #[cfg(not(feature = "send"))]
        let result: Result<(), Box<dyn Error>> = Err(error.into());
        (|| -> StreamResult<()> { Ok(result?) })().unwrap_err()
    }

    let wrapped = StreamError::from(BadRecord(2));
    let StreamError::Other(opaque) = wrapped.clone() else {
        panic!("{wrapped:?}");
    };

    assert_eq!(StreamError::other_boxed(Box::new(opaque)), wrapped);
    for error in [wrapped, StreamError::Closing] {
        assert_eq!(boxed(error.clone()), error);
        assert_eq!(StreamError::other(error.clone()), error);
    }
}

#[test]
fn an_io_error_gives_back_the_stream_error_it_holds() {
    run(|| async {
        // An `io::Error` cannot hold a wrapped error under `local`.
        let wrapped = cfg!(feature = "send").then(|| StreamError::from(BadRecord(2)));
        for error in std::iter::once(StreamError::Terminated).chain(wrapped) {
            let source = Push::<ReadableByteStreamController>::new();
            let mut stream = ReadableStream::builder_bytes(source.clone()).spawn(spawn);
            let mut buf = [0; 8];
            let read = timeout(futures::AsyncReadExt::read(&mut stream, &mut buf)).await;
            assert_eq!(read.unwrap(), 1);
            source.controller().error(error.clone());
            let read = timeout(futures::AsyncReadExt::read(&mut stream, &mut buf)).await;
            assert_eq!(StreamError::from(read.unwrap_err()), error);

            let boxed: Box<dyn Error + Send + Sync> = std::io::Error::from(error.clone()).into();
            assert_eq!(StreamError::other_boxed(boxed), error);
        }
    });
}

#[test]
fn an_async_read_of_a_stream_whose_task_was_dropped_is_a_broken_pipe() {
    run(|| async {
        let source = Push::<ReadableByteStreamController>::new();
        let mut stream = ReadableStream::builder_bytes(source).spawn(drop);
        let mut buf = [0; 8];

        let read = timeout(futures::AsyncReadExt::read(&mut stream, &mut buf)).await;

        let failed = read.unwrap_err();
        assert_eq!(failed.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(StreamError::from(failed), StreamError::TaskDropped);
    });
}

#[test]
fn a_state_comes_back_from_an_io_error() {
    for state in [
        StreamError::Canceled,
        StreamError::Aborted,
        StreamError::Closing,
        StreamError::Closed,
        StreamError::DestinationClosed,
        StreamError::Errored,
        StreamError::Terminated,
        StreamError::WritableDropped,
        StreamError::ReaderReleased,
        StreamError::WriterReleased,
        StreamError::InvalidArgument("too large"),
        StreamError::TaskDropped,
    ] {
        let io = std::io::Error::from(state.clone());
        assert_eq!(io.to_string(), state.to_string());
        assert_eq!(StreamError::from(io), state);

        let boxed: Box<dyn Error + Send + Sync> = std::io::Error::from(state.clone()).into();
        assert_eq!(StreamError::other_boxed(boxed), state);
    }
}

/// `io::Error` requires `Send`, which the error inside a `StreamError` need not be under `local`.
#[cfg(not(feature = "send"))]
#[test]
fn an_io_error_keeps_only_the_message_of_a_wrapped_error() {
    let error = StreamError::from(std::io::Error::from(StreamError::from(BadRecord(2))));

    assert!(error.downcast_ref::<BadRecord>().is_none());
    assert_eq!(error.to_string(), "bad record 2");
}

/// A source that does nothing, and hands its controller to the test.
#[derive(Clone)]
struct Push<C>(Arc<Mutex<Option<C>>>);

impl<C: Clone> Push<C> {
    fn new() -> Self {
        Self(Arc::default())
    }

    fn controller(&self) -> C {
        self.0.lock().unwrap().clone().expect("start() has run")
    }
}

impl ReadableSource<u32> for Push<ReadableStreamDefaultController<u32>> {
    async fn start(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        *self.0.lock().unwrap() = Some(controller.clone());
        controller.enqueue(1)
    }
}

impl ReadableByteSource for Push<ReadableByteStreamController> {
    async fn start(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        *self.0.lock().unwrap() = Some(controller.clone());
        controller.enqueue("1")
    }
}

/// Closes a stream that has one chunk queued, reads the chunk, and then errors another one.
macro_rules! assert_refusals_name_the_state {
    ($build:expr, $chunk:expr) => {
        run(|| async {
            let source = Push::new();
            let stream = $build(source.clone()).spawn(spawn);
            let reader = stream.get_reader();
            timeout(reader.ready()).await.unwrap();
            let controller = source.controller();
            controller.close().unwrap();
            assert_eq!(controller.enqueue($chunk), Err(StreamError::Closing));
            assert_eq!(controller.close(), Err(StreamError::Closing));

            timeout(reader.read()).await.unwrap();
            assert_eq!(controller.enqueue($chunk), Err(StreamError::Closed));
            assert_eq!(controller.close(), Err(StreamError::Closed));

            let source = Push::new();
            let stream = $build(source.clone()).spawn(spawn);
            let reader = stream.get_reader();
            timeout(reader.ready()).await.unwrap();
            let controller = source.controller();
            controller.error(BadRecord(2).into());
            assert_eq!(controller.enqueue($chunk), Err(StreamError::Errored));
            assert_eq!(controller.close(), Err(StreamError::Errored));
        })
    };
}

#[test]
fn a_controller_call_names_the_state_that_refused_it() {
    assert_refusals_name_the_state!(ReadableStream::builder, 2);
}

#[test]
fn a_byte_controller_call_names_the_state_that_refused_it() {
    assert_refusals_name_the_state!(ReadableStream::builder_bytes, "2");
}

#[test]
fn a_closing_stream_with_only_weightless_chunks_is_not_closed() {
    struct Weightless;
    impl QueuingStrategy<u32> for Weightless {
        fn size(&self, _chunk: &u32) -> usize {
            0
        }

        fn high_water_mark(&self) -> usize {
            3
        }
    }

    run(|| async {
        let source = Push::new();
        let stream = ReadableStream::builder(source.clone())
            .strategy(Weightless)
            .spawn(spawn);
        let reader = stream.get_reader();
        timeout(reader.ready()).await.unwrap();
        let controller = source.controller();
        controller.close().unwrap();
        assert_eq!(controller.enqueue(2), Err(StreamError::Closing));
        assert_eq!(controller.desired_size(), Some(3));

        assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
        assert_eq!(controller.enqueue(2), Err(StreamError::Closed));
        assert_eq!(controller.desired_size(), Some(0));
    });
}

#[test]
fn a_byte_count_that_does_not_fit_is_an_invalid_argument() {
    run(|| async {
        let source = Push::<ReadableByteStreamController>::new();
        let stream = ReadableStream::builder_bytes(source.clone()).spawn(spawn);
        let reader = stream.get_byob_reader();
        // Takes the chunk that `start()` queued.
        let first = timeout(reader.read_owned(BytesMut::zeroed(4))).await;
        assert_eq!(first.unwrap().len(), 1);
        let mut read = Box::pin(reader.read_owned(BytesMut::zeroed(4)));
        assert!(futures::poll!(&mut read).is_pending());
        let controller = source.controller();

        for count in [0, 5] {
            let request = controller.byob_request().expect("the read still waits");
            let refused = request.respond(count).unwrap_err();
            assert!(
                matches!(refused, StreamError::InvalidArgument(_)),
                "respond({count}): {refused:?}"
            );
        }

        let mut request = controller.byob_request().expect("the read still waits");
        request[..2].copy_from_slice(b"ok");
        request.respond(2).unwrap();
        let buf = timeout(read).await.unwrap();
        assert_eq!(&buf[..], b"ok");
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
fn a_second_close_names_the_state_that_refused_it() {
    run(|| async {
        let stream = WritableStream::builder(Discard).spawn(spawn);
        let writer = stream.get_writer();
        let mut close = Box::pin(writer.close());
        assert!(futures::poll!(&mut close).is_pending());
        assert_eq!(timeout(writer.close()).await, Err(StreamError::Closing));
        assert_eq!(timeout(close).await, Ok(()));
        assert_eq!(timeout(writer.close()).await, Err(StreamError::Closed));
    });
}

#[test]
fn a_refused_async_write_close_is_a_broken_pipe() {
    struct DiscardBytes;
    impl WritableSink<Vec<u8>> for DiscardBytes {
        async fn write(
            &mut self,
            _chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    run(|| async {
        let mut stream = WritableStream::builder(DiscardBytes).spawn(spawn);
        {
            let mut close = Box::pin(stream.close());
            assert!(futures::poll!(&mut close).is_pending());
        }

        let refused = timeout(futures::AsyncWriteExt::close(&mut stream)).await;

        let refused = refused.unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::BrokenPipe);
        let state = StreamError::from(refused);
        assert_eq!(state, StreamError::Closing);
        let again = std::io::Error::from(state);
        assert_eq!(again.kind(), std::io::ErrorKind::BrokenPipe);
    });
}

type Reasons = Arc<Mutex<Vec<Option<StreamError>>>>;

/// Produces and discards nothing. Records the reasons it is cancelled or aborted with.
#[derive(Clone, Default)]
struct Recorder {
    reasons: Reasons,
}

impl Recorder {
    fn only_reason(&self) -> Option<StreamError> {
        let reasons = self.reasons.lock().unwrap();
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        reasons[0].clone()
    }
}

impl ReadableSource<u32> for Recorder {
    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.reasons.lock().unwrap().push(reason);
        Ok(())
    }
}

impl WritableSink<u32> for Recorder {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Ok(())
    }

    async fn abort(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.reasons.lock().unwrap().push(reason);
        Ok(())
    }
}

impl Transformer<u32, u32> for Recorder {
    async fn transform(
        &mut self,
        chunk: u32,
        controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.enqueue(chunk)
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.reasons.lock().unwrap().push(reason);
        Ok(())
    }
}

#[test]
fn typed_error_survives_two_pipes() {
    run(|| async {
        let items = futures::stream::iter([Ok(1), Err(BadRecord(2))]);
        let transformers = [Recorder::default(), Recorder::default()];
        let [first, second] = transformers
            .clone()
            .map(|transformer| TransformStream::builder(transformer).spawn(spawn));
        let output = ReadableStream::try_from_stream(items)
            .spawn(spawn)
            .pipe_through(first, None)
            .spawn(spawn)
            .pipe_through(second, None)
            .spawn(spawn);
        let reader = output.get_reader();

        let error = timeout(async {
            loop {
                match reader.read().await {
                    Ok(chunk) => assert!(chunk.is_some(), "a clean end"),
                    Err(error) => break error,
                }
            }
        })
        .await;

        assert_eq!(error.downcast_ref(), Some(&BadRecord(2)));
        for transformer in transformers {
            assert_eq!(transformer.only_reason(), Some(error.clone()));
        }
    });
}

#[test]
fn a_destination_error_reaches_the_source_with_its_type() {
    struct Failing;
    impl WritableSink<u32> for Failing {
        async fn start(
            &mut self,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Err(BadRecord(3).into())
        }

        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    run(|| async {
        let source = Recorder::default();
        let mut destination = WritableStream::builder(Failing).spawn(spawn);
        let transformer = Recorder::default();
        let transform = TransformStream::builder(transformer.clone()).spawn(spawn);
        let mut output = ReadableStream::builder(source.clone())
            .spawn(spawn)
            .pipe_through(transform, None)
            .spawn(spawn);

        let error = timeout(output.pipe_to(&mut destination, None)).await;
        let error = error.unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&BadRecord(3)));
        assert_eq!(transformer.only_reason(), Some(error.clone()));
        timeout(async {
            while source.reasons.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(source.only_reason(), Some(error));
    });
}

/// `Closed` would tell the writer that its own stream has closed.
#[test]
fn a_closed_destination_is_named_upstream() {
    run(|| async {
        let mut destination = WritableStream::builder(Discard).spawn(spawn);
        timeout(destination.close()).await.unwrap();
        let (mut readable, upstream) = TransformStream::builder(Recorder::default())
            .spawn(spawn)
            .split();

        let pipe = timeout(readable.pipe_to(&mut destination, None)).await;

        assert_eq!(pipe, Err(StreamError::DestinationClosed));
        let writer = upstream.get_writer();
        assert_eq!(
            timeout(writer.closed()).await,
            Err(StreamError::DestinationClosed)
        );
    });
}

#[test]
fn an_async_write_into_a_cancelled_transform_is_a_broken_pipe() {
    run(|| async {
        let transform = TransformStream::builder(IdentityTransformer::<Vec<u8>>::new());
        let (readable, mut upstream) = transform.spawn(spawn).split();
        timeout(readable.cancel(None)).await.unwrap();

        let refused = timeout(futures::AsyncWriteExt::write(&mut upstream, b"late")).await;

        let refused = refused.unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(StreamError::from(refused), StreamError::Canceled);
    });
}

#[test]
fn an_async_write_into_a_closed_destination_is_a_broken_pipe() {
    run(|| async {
        let transform = TransformStream::builder(IdentityTransformer::<Vec<u8>>::new());
        let (readable, mut upstream) = transform.spawn(spawn).split();
        let reason = StreamError::DestinationClosed;
        timeout(readable.cancel(Some(reason.clone())))
            .await
            .unwrap();

        let refused = timeout(futures::AsyncWriteExt::write(&mut upstream, b"late")).await;

        let refused = refused.unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(refused.to_string(), reason.to_string());
    });
}

#[test]
fn prevent_abort_hides_the_source_error_from_the_reader() {
    run(|| async {
        let items = futures::stream::iter([Err::<u32, _>(BadRecord(2))]);
        let transform = TransformStream::builder(Recorder::default()).spawn(spawn);
        let options = StreamPipeOptions::new().prevent_abort(true);
        let output = ReadableStream::try_from_stream(items)
            .spawn(spawn)
            .pipe_through(transform, Some(options))
            .spawn(spawn);
        let reader = output.get_reader();

        let read = timeout(reader.read()).await;

        assert_eq!(read, Err(StreamError::WritableDropped));
    });
}

#[test]
fn abort_reason_is_the_stream_error() {
    run(|| async {
        for reason in [Some(StreamError::from(BadRecord(4))), None] {
            let sink = Recorder::default();
            let stream = WritableStream::builder(sink.clone()).spawn(spawn);
            let writer = stream.get_writer();

            let queued = writer.write(1);
            let abort = timeout(writer.abort(reason.clone())).await;
            assert_eq!(abort, Ok(()));

            let expected = reason.clone().unwrap_or(StreamError::Aborted);
            assert_eq!(sink.only_reason(), reason);
            assert_eq!(timeout(queued).await, Err(expected.clone()));
            assert_eq!(timeout(writer.write(2)).await, Err(expected.clone()));
            assert_eq!(timeout(writer.closed()).await, Err(expected));
        }
    });
}

#[test]
fn signal_reason_is_the_pipe_error() {
    run(|| async {
        for reason in [Some(StreamError::from(BadRecord(5))), None] {
            let controller = AbortController::new();
            let options = StreamPipeOptions::new().signal(controller.signal());
            let (source, sink) = (Recorder::default(), Recorder::default());
            let mut readable = ReadableStream::builder(source.clone()).spawn(spawn);
            let mut writable = WritableStream::builder(sink.clone()).spawn(spawn);
            let mut pipe = Box::pin(readable.pipe_to(&mut writable, Some(options)));
            assert!(futures::poll!(&mut pipe).is_pending());

            controller.abort(reason.clone());

            let expected = reason.clone().unwrap_or(StreamError::Aborted);
            assert_eq!(timeout(pipe).await, Err(expected));
            assert_eq!(controller.signal().reason(), reason);
            assert_eq!(source.only_reason(), reason);
            assert_eq!(sink.only_reason(), reason);
        }
    });
}

#[test]
fn tee_joins_two_typed_reasons() {
    run(|| async {
        let source = Recorder::default();
        let stream = ReadableStream::builder(source.clone()).spawn(spawn);
        let (first, second) = stream.tee().spawn(spawn);
        let first_reason = StreamError::from(BadRecord(6));
        let second_reason = StreamError::from(BadRecord(7));

        // The order in which the branches leave does not change the order of their reasons.
        timeout(second.cancel(Some(second_reason.clone())))
            .await
            .unwrap();
        timeout(first.cancel(Some(first_reason.clone())))
            .await
            .unwrap();

        let joined = source.only_reason().expect("both branches gave a reason");
        let reasons: &TeeCancelReasons = joined.downcast_ref().unwrap();
        assert_eq!(reasons.first(), &first_reason);
        assert_eq!(reasons.second(), &second_reason);
        assert_eq!(chain(&joined), ["bad record 6; bad record 7", "timed out"]);
    });
}

#[test]
fn tee_forwards_a_single_reason_unchanged() {
    run(|| async {
        let source = Recorder::default();
        let stream = ReadableStream::builder(source.clone()).spawn(spawn);
        let (first, second) = stream.tee().spawn(spawn);
        let reason = StreamError::from(BadRecord(7));

        timeout(first.cancel(None)).await.unwrap();
        timeout(second.cancel(Some(reason.clone()))).await.unwrap();

        assert_eq!(source.only_reason(), Some(reason));
    });
}

#[test]
fn tee_forwards_a_reason_shared_by_both_branches_unchanged() {
    run(|| async {
        let source = Recorder::default();
        let stream = ReadableStream::builder(source.clone()).spawn(spawn);
        let (mut first, mut second) = stream.tee().spawn(spawn);
        let mut sinks = [Discard, Discard].map(|sink| WritableStream::builder(sink).spawn(spawn));
        let controller = AbortController::new();
        let options = || StreamPipeOptions::new().signal(controller.signal());
        let [left, right] = &mut sinks;
        let mut pipes = Box::pin(futures::future::join(
            first.pipe_to(left, Some(options())),
            second.pipe_to(right, Some(options())),
        ));
        assert!(futures::poll!(&mut pipes).is_pending());
        let reason = StreamError::from(BadRecord(8));

        controller.abort(Some(reason.clone()));

        let failed = Err(reason.clone());
        assert_eq!(timeout(pipes).await, (failed.clone(), failed));
        assert_eq!(source.only_reason(), Some(reason));
    });
}
