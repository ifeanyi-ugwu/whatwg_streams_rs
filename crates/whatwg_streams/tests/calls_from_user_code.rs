//! Fixed cases of user code that calls back into its stream. With a lock of the stream held, the
//! call back would panic with `local` and hang without it. `reentrancy.rs` does the same in random
//! order.

mod support;

use futures::{FutureExt, Stream};
use std::cell::{Cell, RefCell};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use support::{run, spawn, timeout};
use whatwg_streams::{
    Bytes, QueuingStrategy, ReadableByteSource, ReadableByteStreamController, ReadableSource,
    ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader, StreamError,
    StreamResult, TransformStream, TransformStreamDefaultController, Transformer,
    WritableStreamDefaultWriter,
};

// Every test runs on one thread, so what its user code reaches is kept in thread locals. Each test
// empties the ones it filled, so that no stream is dropped while the thread's locals are.
thread_local! {
    static CONTROLLER: RefCell<Option<ReadableStreamDefaultController<Looks>>> = const { RefCell::new(None) };
    static BYTE_CONTROLLER: RefCell<Option<ReadableByteStreamController>> = const { RefCell::new(None) };
    static READER: RefCell<Option<Rc<ReadableStreamDefaultReader<Looks>>>> = const { RefCell::new(None) };
    static WRITER: RefCell<Option<Rc<WritableStreamDefaultWriter<u32>>>> = const { RefCell::new(None) };
    static CALLED: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static NESTED: Cell<bool> = const { Cell::new(false) };
}

fn record(what: &'static str) {
    CALLED.with_borrow_mut(|called| called.push(what));
}

fn called() -> Vec<&'static str> {
    CALLED.take()
}

/// Reads the stream's state through the controller.
fn look() {
    let controller = CONTROLLER.with_borrow(Clone::clone);
    if let Some(controller) = controller {
        controller.desired_size();
    }
}

/// Registers a waker with the reader, as a `closed()` that is still pending does.
fn wait_for_close() {
    let reader = READER.with_borrow(Clone::clone);
    // Registering drops the waker it replaces, which can be one that calls this again.
    if let Some(reader) = reader
        && !NESTED.replace(true)
    {
        assert!(reader.closed().now_or_never().is_none_or(|r| r.is_err()));
        NESTED.set(false);
    }
}

/// A chunk whose `Drop` calls the stream.
#[derive(Debug, PartialEq)]
struct Looks;

impl Drop for Looks {
    fn drop(&mut self) {
        look();
        record("chunk drop");
    }
}

struct Idle;

impl ReadableSource<Looks> for Idle {
    async fn start(
        &mut self,
        controller: &mut ReadableStreamDefaultController<Looks>,
    ) -> StreamResult<()> {
        CONTROLLER.set(Some(controller.clone()));
        Ok(())
    }

    async fn pull(&mut self, _: &mut ReadableStreamDefaultController<Looks>) -> StreamResult<()> {
        Ok(())
    }
}

#[test]
fn a_queued_chunk_that_cancel_discards_can_use_the_stream_as_it_drops() {
    run(|| async {
        let stream = ReadableStream::builder(Idle).spawn(spawn);
        let reader = stream.get_reader();
        tokio::task::yield_now().await;
        let controller = CONTROLLER.with_borrow(Clone::clone).unwrap();
        controller.enqueue(Looks).unwrap();

        timeout(reader.cancel(None)).await.unwrap();

        assert_eq!(called(), ["chunk drop"]);
        CONTROLLER.take();
    });
}

struct IdleBytes;

impl ReadableByteSource for IdleBytes {
    async fn start(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        BYTE_CONTROLLER.set(Some(controller.clone()));
        Ok(())
    }

    async fn pull(&mut self, _: &mut ReadableByteStreamController) -> StreamResult<()> {
        Ok(())
    }
}

/// Memory behind a `Bytes` whose release calls the stream.
struct Owner;

impl AsRef<[u8]> for Owner {
    fn as_ref(&self) -> &[u8] {
        b"owned"
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        BYTE_CONTROLLER.with_borrow(|c| c.as_ref().unwrap().desired_size());
        record("owner drop");
    }
}

#[test]
fn queued_bytes_that_cancel_discards_can_use_the_stream_as_they_drop() {
    run(|| async {
        let stream = ReadableStream::builder_bytes(IdleBytes).spawn(spawn);
        let reader = stream.get_reader();
        tokio::task::yield_now().await;
        let controller = BYTE_CONTROLLER.with_borrow(Clone::clone).unwrap();
        controller.enqueue(Bytes::from_owner(Owner)).unwrap();

        timeout(reader.cancel(None)).await.unwrap();

        assert_eq!(called(), ["owner drop"]);
        BYTE_CONTROLLER.take();
    });
}

/// A waker that calls the stream when its last clone is dropped.
struct DropLooks;

// Waking does nothing, but dropping does.
#[allow(clippy::manual_noop_waker)]
impl Wake for DropLooks {
    fn wake(self: Arc<Self>) {}
}

impl Drop for DropLooks {
    fn drop(&mut self) {
        wait_for_close();
        record("waker drop");
    }
}

#[test]
fn a_waker_that_another_replaces_can_use_the_stream_as_it_drops() {
    run(|| async {
        let stream = ReadableStream::builder(Idle).spawn(spawn);
        let reader = Rc::new(stream.get_reader());
        READER.set(Some(reader.clone()));

        let mut closed = pin!(reader.closed());
        let waker = Waker::from(Arc::new(DropLooks));
        assert!(
            closed
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        drop(waker);
        assert_eq!(called(), [] as [&str; 0], "the stream holds the waker");

        assert!(
            closed
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert_eq!(called(), ["waker drop"]);
        READER.take();
        CONTROLLER.take();
    });
}

/// A stream for `try_from_stream` that yields a chunk and then fails. Its `poll_next`, the
/// conversion of its error and its `Drop` call the stream it feeds.
struct Fails(u32);

struct Failed;

impl From<Failed> for StreamError {
    fn from(_: Failed) -> Self {
        wait_for_close();
        record("error conversion");
        "failed".into()
    }
}

impl Stream for Fails {
    type Item = Result<Looks, Failed>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        wait_for_close();
        record("poll_next");
        self.0 += 1;
        Poll::Ready(Some(if self.0 == 1 { Ok(Looks) } else { Err(Failed) }))
    }
}

impl Drop for Fails {
    fn drop(&mut self) {
        wait_for_close();
        record("source drop");
    }
}

#[test]
fn a_stream_wrapped_by_try_from_stream_can_use_the_stream_it_feeds() {
    run(|| async {
        let stream = ReadableStream::try_from_stream(Fails(0)).spawn(spawn);
        let reader = Rc::new(stream.get_reader());
        READER.set(Some(reader.clone()));

        assert!(timeout(reader.read()).await.is_ok_and(|c| c.is_some()));
        assert!(timeout(reader.read()).await.is_err());
        tokio::task::yield_now().await;

        let called = called();
        for what in ["poll_next", "error conversion", "source drop"] {
            assert!(called.contains(&what), "{what} did not run: {called:?}");
        }
        READER.take();
    });
}

/// A strategy whose `size()` calls the writer of the stream that it measures for.
struct AsksTheWriter;

impl QueuingStrategy<u32> for AsksTheWriter {
    fn size(&self, _: &u32) -> usize {
        let writer = WRITER.with_borrow(Clone::clone).unwrap();
        writer.desired_size();
        record("size");
        1
    }

    fn high_water_mark(&self) -> usize {
        4
    }
}

struct Echo;

impl Transformer<u32, u32> for Echo {
    async fn transform(
        &mut self,
        chunk: u32,
        controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.enqueue(chunk)
    }
}

#[test]
fn size_of_a_transform_writable_side_can_use_its_writer() {
    run(|| async {
        let (readable, writable) = TransformStream::builder(Echo)
            .writable_strategy(AsksTheWriter)
            .spawn(spawn)
            .split();
        let writer = Rc::new(writable.get_writer());
        WRITER.set(Some(writer.clone()));
        let reader = readable.get_reader();

        let (written, read) = timeout(futures::future::join(writer.write(1), reader.read())).await;

        assert_eq!(written, Ok(()));
        assert_eq!(read, Ok(Some(1)));
        assert_eq!(called(), ["size"]);
        WRITER.take();
    });
}
