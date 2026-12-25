//! Which error a caller gets back, and whether it still has its type.

mod support;

use std::{
    error::Error,
    fmt,
    sync::{Arc, Mutex},
};
use support::{run, spawn, timeout};
use whatwg_streams::{
    ReadableByteSource, ReadableByteStreamController, ReadableSource, ReadableStream,
    ReadableStreamDefaultController, StreamError, StreamResult, WritableSink, WritableStream,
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
            let (_lock, reader) = stream.get_reader().unwrap();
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
            let (_lock, reader) = stream.get_reader().unwrap();
            timeout(reader.ready()).await.unwrap();
            let controller = source.controller();
            controller.error(BadRecord(2).into()).unwrap();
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
        let (_lock, writer) = stream.get_writer().unwrap();
        let mut close = Box::pin(writer.close());
        assert!(futures::poll!(&mut close).is_pending());
        assert_eq!(timeout(writer.close()).await, Err(StreamError::Closing));
        assert_eq!(timeout(close).await, Ok(()));
        assert_eq!(timeout(writer.close()).await, Err(StreamError::Closed));
    });
}
