//! The `Send` types at the root and the `Rc` types in `local`, in one program.

mod support;

use std::{
    error::Error,
    fmt, io,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use support::{run, timeout};
use tokio::task::spawn_local;
use whatwg_streams::{
    AbortController, AbortSignal, BackpressureMode, ByobRequest, ByteLengthQueuingStrategy,
    ByteStream, Bytes, BytesMut, CountQueuingStrategy, FromByteSlice, IdentityTransformer,
    OtherError, PipeBuilder, QueuingStrategy, ReadableByteStreamController, ReadableStream,
    ReadableStreamBYOBReader, ReadableStreamBuilder, ReadableStreamDefaultController,
    ReadableStreamDefaultReader, StreamError, StreamPipeOptions, TeeBuilder, TransformStream,
    TransformStreamBuilder, TransformStreamDefaultController, WritableSink, WritableStream,
    WritableStreamBuilder, WritableStreamDefaultController, WritableStreamDefaultWriter,
    impl_stream_error_from, local,
};

#[derive(Debug, PartialEq)]
struct BadRecord(u32);

impl fmt::Display for BadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bad record {}", self.0)
    }
}

impl Error for BadRecord {}

impl_stream_error_from!(BadRecord);
impl_stream_error_from!(local: BadRecord);

/// Passes the chunks of a `Send` stream on into a stream of `Rc`s.
struct Shared(ReadableStreamDefaultReader<u32>);

impl local::ReadableSource<Rc<u32>> for Shared {
    async fn pull(
        &mut self,
        controller: &mut local::ReadableStreamDefaultController<Rc<u32>>,
    ) -> local::StreamResult<()> {
        match self.0.read().await? {
            Some(chunk) => controller.enqueue(Rc::new(chunk)),
            None => controller.close(),
        }
    }
}

#[test]
fn a_send_stream_feeds_a_stream_of_rcs() {
    run(|| async {
        let worker = tokio::runtime::Runtime::new().unwrap();
        let numbers = ReadableStream::from_iterator(0..100).spawn(|task| worker.spawn(task));

        let shared = local::ReadableStream::builder(Shared(numbers.get_reader()));
        let reader = shared.spawn(spawn_local).get_reader();

        for expected in 0..100 {
            assert_eq!(timeout(reader.read()).await, Ok(Some(Rc::new(expected))));
        }
        assert_eq!(timeout(reader.read()).await, Ok(None));
        worker.shutdown_background();
    });
}

#[test]
fn a_send_stream_passes_its_typed_error_to_a_local_one() {
    run(|| async {
        let records = futures::stream::iter([Ok(1), Err(BadRecord(2))]);
        let records = ReadableStream::try_from_stream(records).spawn(tokio::spawn);

        let shared = local::ReadableStream::builder(Shared(records.get_reader()));
        let reader = shared.spawn(spawn_local).get_reader();

        assert_eq!(timeout(reader.read()).await, Ok(Some(Rc::new(1))));
        let error = timeout(reader.read()).await.unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&BadRecord(2)));
    });
}

#[test]
fn a_state_converts_to_the_state_of_the_same_name() {
    use local::StreamError as Local;

    for (error, expected) in [
        (StreamError::Canceled, Local::Canceled),
        (StreamError::Aborted, Local::Aborted),
        (StreamError::Closing, Local::Closing),
        (StreamError::Closed, Local::Closed),
        (StreamError::DestinationClosed, Local::DestinationClosed),
        (StreamError::Errored, Local::Errored),
        (StreamError::Terminated, Local::Terminated),
        (StreamError::WritableDropped, Local::WritableDropped),
        (StreamError::ReaderReleased, Local::ReaderReleased),
        (StreamError::WriterReleased, Local::WriterReleased),
        (
            StreamError::InvalidArgument("empty"),
            Local::InvalidArgument("empty"),
        ),
        (StreamError::TaskDropped, Local::TaskDropped),
    ] {
        assert_eq!(Local::from(error), expected);
    }
}

#[test]
fn a_converted_error_reads_like_the_original() {
    let timed_out = io::Error::from(io::ErrorKind::TimedOut);
    let error = StreamError::from(timed_out);

    let converted = local::StreamError::from(error.clone());

    assert_eq!(converted.to_string(), error.to_string());
    assert_eq!(converted, local::StreamError::from(error));
    assert_ne!(
        converted,
        local::StreamError::from(StreamError::from("other"))
    );
    assert_eq!(io::Error::from(converted).kind(), io::ErrorKind::TimedOut);
}

#[test]
fn a_local_stream_error_does_not_hide_a_boxed_one() {
    let error = || StreamError::from(BadRecord(2));

    let through_io = local::StreamError::from(io::Error::from(error()));
    let through_box = local::StreamError::from(Box::<dyn Error>::from(error()));
    let through_other = local::StreamError::other(error());

    for converted in [through_io, through_box, through_other] {
        assert_eq!(converted.downcast_ref(), Some(&BadRecord(2)));
    }
    assert_eq!(
        local::StreamError::from(io::Error::from(StreamError::Closed)),
        local::StreamError::Closed
    );
    assert_eq!(
        local::StreamError::from(io::Error::from(local::StreamError::Closed)),
        local::StreamError::Closed
    );
}

#[test]
fn the_macro_covers_both_errors() {
    fn parse() -> Result<(), BadRecord> {
        Err(BadRecord(2))
    }

    let shared = (|| -> Result<(), StreamError> { Ok(parse()?) })().unwrap_err();
    let local = (|| -> Result<(), local::StreamError> { Ok(parse()?) })().unwrap_err();

    assert_eq!(shared.downcast_ref(), Some(&BadRecord(2)));
    assert_eq!(local.downcast_ref(), Some(&BadRecord(2)));
}

/// Two bytes to a unit.
#[derive(Clone)]
struct Pairs;

impl QueuingStrategy<Frame> for Pairs {
    fn size(&self, chunk: &Frame) -> usize {
        chunk.0.len() / 2
    }

    fn high_water_mark(&self) -> usize {
        4
    }
}

struct Frame(Bytes);

impl FromByteSlice for Frame {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        Self(Bytes::from_byte_slice(bytes))
    }
}

struct Stuck;

impl WritableSink<Frame> for Stuck {
    async fn write(
        &mut self,
        _chunk: Frame,
        _controller: &mut WritableStreamDefaultController,
    ) -> whatwg_streams::StreamResult<()> {
        std::future::pending().await
    }
}

impl local::WritableSink<Frame> for Stuck {
    async fn write(
        &mut self,
        _chunk: Frame,
        _controller: &mut local::WritableStreamDefaultController,
    ) -> local::StreamResult<()> {
        std::future::pending().await
    }
}

#[test]
fn one_strategy_and_one_chunk_type_serve_both() {
    use futures::AsyncWriteExt;

    run(|| async {
        let mut shared = WritableStream::builder(Stuck)
            .strategy(Pairs)
            .spawn(tokio::spawn);
        let mut local = local::WritableStream::builder(Stuck)
            .strategy(Pairs)
            .spawn(spawn_local);

        assert_eq!(timeout(shared.write(&[0; 6])).await.unwrap(), 6);
        assert_eq!(timeout(local.write(&[0; 6])).await.unwrap(), 6);

        assert_eq!(shared.get_writer().desired_size(), Some(1));
        assert_eq!(local.get_writer().desired_size(), Some(1));
    });
}

#[test]
fn byte_length_measures_every_chunk_that_is_bytes() {
    fn size<T: AsRef<[u8]>>(chunk: T) -> usize {
        ByteLengthQueuingStrategy::new(8).size(&chunk)
    }

    run(|| async {
        let shared = ReadableStream::from_vec(vec![BytesMut::from("abc")])
            .strategy(ByteLengthQueuingStrategy::new(8))
            .spawn(tokio::spawn);
        let local = local::ReadableStream::from_vec(vec![Rc::<[u8]>::from(*b"abc")])
            .strategy(ByteLengthQueuingStrategy::new(8))
            .spawn(spawn_local);
        assert_eq!(
            timeout(shared.get_reader().read()).await.unwrap().unwrap(),
            "abc"
        );
        let chunk = timeout(local.get_reader().read()).await.unwrap();
        assert_eq!(chunk.as_deref(), Some(&b"abc"[..]));
    });

    assert_eq!(size("\u{e9}t\u{e9}"), 5);
    assert_eq!(size(Box::<[u8]>::from([0; 3])), 3);
    assert_eq!(size([0; 4]), 4);
}

#[test]
fn a_strategy_is_chosen_at_run_time() {
    type Boxed = Box<dyn QueuingStrategy<Frame> + Send + Sync>;
    fn choose(pairs: bool) -> Boxed {
        if pairs {
            Box::new(Pairs)
        } else {
            Box::new(CountQueuingStrategy::new(3))
        }
    }

    run(|| async {
        for (pairs, left) in [(true, 1), (false, 2)] {
            let shared = WritableStream::builder(Stuck)
                .strategy(choose(pairs))
                .spawn(tokio::spawn);
            let local = local::WritableStream::builder(Stuck)
                .strategy(choose(pairs) as Box<dyn QueuingStrategy<Frame>>)
                .spawn(spawn_local);
            let (shared, local) = (shared.get_writer(), local.get_writer());

            shared.enqueue(Frame("abcdef".into())).unwrap();
            local.enqueue(Frame("abcdef".into())).unwrap();

            assert_eq!(shared.desired_size(), Some(left), "pairs: {pairs}");
            assert_eq!(local.desired_size(), Some(left), "pairs: {pairs}");
        }
    });
}

/// Counts the chunks it has measured.
struct Measured(AtomicUsize);

impl<T> QueuingStrategy<T> for Measured {
    fn size(&self, _chunk: &T) -> usize {
        self.0.fetch_add(1, Relaxed);
        1
    }

    fn high_water_mark(&self) -> usize {
        4
    }
}

#[test]
fn two_branches_share_one_strategy() {
    run(|| async {
        let measured = Arc::new(Measured(AtomicUsize::new(0)));
        let (one, two) = ReadableStream::from_vec(vec![1])
            .spawn(tokio::spawn)
            .tee()
            .strategy(measured.clone())
            .spawn(tokio::spawn);
        let one = one.get_reader();
        // Queued, and so measured, before either branch is read.
        assert_eq!(timeout(one.ready()).await, Ok(()));
        assert_eq!(timeout(one.read()).await, Ok(Some(1)));
        assert_eq!(timeout(two.get_reader().read()).await, Ok(Some(1)));
        assert_eq!(measured.0.load(Relaxed), 2);

        let measured = Rc::new(Measured(AtomicUsize::new(0)));
        let (one, two) = local::ReadableStream::from_vec(vec![1])
            .spawn(spawn_local)
            .tee()
            .strategy(measured.clone())
            .spawn(spawn_local);
        let one = one.get_reader();
        assert_eq!(timeout(one.ready()).await, Ok(()));
        assert_eq!(timeout(one.read()).await, Ok(Some(1)));
        assert_eq!(timeout(two.get_reader().read()).await, Ok(Some(1)));
        assert_eq!(measured.0.load(Relaxed), 2);
    });
}

#[test]
fn one_backpressure_mode_and_one_stream_kind_serve_both() {
    fn kinds<K: whatwg_streams::StreamTypeMarker + local::StreamTypeMarker>() {}
    kinds::<ByteStream>();
    kinds::<whatwg_streams::DefaultStream>();

    let mode = BackpressureMode::SlowestConsumer;
    run(move || async move {
        let shared = ReadableStream::from_vec(vec![1])
            .spawn(tokio::spawn)
            .tee()
            .backpressure_mode(mode)
            .spawn(tokio::spawn);
        let local = local::ReadableStream::from_vec(vec![1])
            .spawn(spawn_local)
            .tee()
            .backpressure_mode(mode)
            .spawn(spawn_local);
        assert_eq!(mode, BackpressureMode::SlowestConsumer);
        assert_ne!(mode, BackpressureMode::Aggregate);

        let (one, two) = (shared.0.get_reader(), shared.1.get_reader());
        let reads = futures::future::join(one.read(), two.read());
        assert_eq!(timeout(reads).await, (Ok(Some(1)), Ok(Some(1))));

        let (one, two) = (local.0.get_reader(), local.1.get_reader());
        let reads = futures::future::join(one.read(), two.read());
        assert_eq!(timeout(reads).await, (Ok(Some(1)), Ok(Some(1))));
    });
}

#[test]
fn root_types_are_send_and_sync() {
    fn shared<T: Send + Sync>() {}
    fn sends<T: Send>() {}

    shared::<ReadableStream<u32>>();
    shared::<ReadableStream<Bytes, ByteStream>>();
    shared::<ReadableStreamDefaultController<u32>>();
    shared::<ReadableByteStreamController>();
    shared::<ReadableStreamDefaultReader<u32>>();
    shared::<ReadableStreamBYOBReader>();
    shared::<WritableStream<u32>>();
    shared::<WritableStreamDefaultController>();
    shared::<WritableStreamDefaultWriter<u32>>();
    shared::<TransformStream<u32, u32>>();
    shared::<TransformStreamDefaultController<u32>>();
    shared::<AbortController>();
    shared::<AbortSignal>();
    shared::<StreamError>();
    shared::<OtherError>();
    shared::<StreamPipeOptions>();

    sends::<ByobRequest>();
    sends::<ReadableStreamBuilder<u32, Vec<u32>>>();
    sends::<WritableStreamBuilder<Frame, Stuck>>();
    sends::<TransformStreamBuilder<u32, u32, IdentityTransformer<u32>>>();
    sends::<PipeBuilder<u32, u32>>();
    sends::<TeeBuilder<u32>>();
}
