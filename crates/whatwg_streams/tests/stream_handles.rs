//! One handle per stream: what a stream, its writer and a pipe over it give back.

mod support;

use std::sync::{Arc, Mutex};
use support::{run, spawn, timeout};
use tokio::sync::Semaphore;
use whatwg_streams::{
    CountQueuingStrategy, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamPipeOptions, StreamResult, TransformStream,
    TransformStreamDefaultController, Transformer, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

struct Once(u32);

impl ReadableSource<u32> for Once {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.enqueue(self.0)?;
        controller.close()
    }
}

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

/// Keeps what it is given, and fails on one chunk.
#[derive(Clone, Default)]
struct Collect {
    chunks: Arc<Mutex<Vec<u32>>>,
    fail_on: Option<u32>,
}

impl Collect {
    fn seen(&self) -> Vec<u32> {
        self.chunks.lock().unwrap().clone()
    }
}

impl WritableSink<u32> for Collect {
    async fn write(
        &mut self,
        chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        if self.fail_on == Some(chunk) {
            return Err("disk full".into());
        }
        self.chunks.lock().unwrap().push(chunk);
        Ok(())
    }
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

async fn read_all(stream: ReadableStream<u32>) -> Vec<u32> {
    let reader = stream.get_reader();
    let mut chunks = Vec::new();
    while let Some(chunk) = timeout(reader.read()).await.unwrap() {
        chunks.push(chunk);
    }
    chunks
}

#[test]
fn streams_from_different_sources_share_a_type() {
    run(|| async {
        let transform = TransformStream::builder(Identity).spawn(spawn);
        let (left, right) = ReadableStream::from_vec(vec![5])
            .spawn(spawn)
            .tee()
            .spawn(spawn);
        let sources = [
            ReadableStream::builder(Once(1)).spawn(spawn),
            ReadableStream::from_vec(vec![2]).spawn(spawn),
            ReadableStream::from_iterator(3..4).spawn(spawn),
            ReadableStream::from_iterator(4..5)
                .spawn(spawn)
                .pipe_through(transform, None)
                .spawn(spawn),
            left,
        ];
        let mut chunks = read_all(right).await;
        for source in sources {
            chunks.extend(read_all(source).await);
        }
        assert_eq!(chunks, [5, 1, 2, 3, 4, 5]);

        for destination in [
            WritableStream::builder(Collect::default()).spawn(spawn),
            WritableStream::builder(Discard).spawn(spawn),
        ] {
            timeout(destination.get_writer().write(1)).await.unwrap();
        }
    });
}

#[test]
fn prevent_cancel_returns_a_usable_source() {
    run(|| async {
        let mut source = ReadableStream::from_vec(vec![1, 2, 3]).spawn(spawn);
        let mut full = WritableStream::builder(Collect {
            fail_on: Some(1),
            ..Default::default()
        })
        .spawn(spawn);
        let options = StreamPipeOptions {
            prevent_cancel: true,
            ..Default::default()
        };
        let error = timeout(source.pipe_to(&mut full, Some(options)))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "disk full");

        let spare = Collect::default();
        let mut destination = WritableStream::builder(spare.clone()).spawn(spawn);
        timeout(source.pipe_to(&mut destination, None))
            .await
            .unwrap();
        assert_eq!(spare.seen(), [2, 3]);

        let writer = destination.get_writer();
        assert_eq!(timeout(writer.write(4)).await, Err(StreamError::Closed));
    });
}

/// Takes a chunk for each permit.
struct Gated(Arc<Semaphore>);

impl WritableSink<u32> for Gated {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.0.acquire().await.unwrap().forget();
        Ok(())
    }
}

#[test]
fn writer_desired_size_goes_negative() {
    run(|| async {
        let gate = Arc::new(Semaphore::new(0));
        let writer = WritableStream::builder(Gated(gate.clone()))
            .strategy(CountQueuingStrategy::new(1))
            .spawn(spawn)
            .get_writer();
        writer.enqueue(1).unwrap();
        writer.enqueue(2).unwrap();
        let last = writer.write(3);
        assert_eq!(writer.desired_size(), Some(-2));

        gate.add_permits(3);
        timeout(last).await.unwrap();
        assert_eq!(writer.desired_size(), Some(1));
    });
}
