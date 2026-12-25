//! The one handle to each stream: its type, and what a pipe or a writer leaves in it.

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

mod held_chunk {
    use super::*;
    use futures::poll;
    #[cfg(feature = "send")]
    use whatwg_streams::QueuingStrategy;
    use whatwg_streams::{ReadableByteSource, ReadableByteStreamController};

    async fn settle() {
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
    }

    impl ReadableByteSource for Once {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            controller.enqueue(vec![self.0 as u8])?;
            controller.close()
        }
    }

    /// Hands out its controller, and never gets a chunk because its queue has no room for one.
    #[derive(Clone, Default)]
    struct Full(Arc<Mutex<Option<WritableStreamDefaultController>>>);

    impl Full {
        fn stream<T: Send + 'static>(&self) -> WritableStream<T> {
            WritableStream::builder(self.clone())
                .strategy(CountQueuingStrategy::new(0))
                .spawn(spawn)
        }

        fn fail(&self) {
            let controller = self.0.lock().unwrap().clone().unwrap();
            controller.error("disk full".into());
        }
    }

    impl<T: Send + 'static> WritableSink<T> for Full {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.0.lock().unwrap() = Some(controller.clone());
            Ok(())
        }

        async fn write(
            &mut self,
            _chunk: T,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            unreachable!("the queue has no room")
        }
    }

    // A closed source holds a chunk only if an abandoned read gave it back. The pipe takes such a
    // chunk before the destination has room for it. The two kinds of stream have no type in common
    // that could name them here.
    macro_rules! check {
        ($source:expr, $chunk:expr) => {
            for fail in [false, true] {
                let reader = $source.get_reader();
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut read).is_pending());
                settle().await;
                drop(read);
                timeout(reader.closed()).await.unwrap();

                let mut source = reader.release_lock();
                let sink = Full::default();
                let mut destination = sink.stream();
                let options = StreamPipeOptions {
                    prevent_cancel: true,
                    ..Default::default()
                };
                let mut pipe = Box::pin(source.pipe_to(&mut destination, Some(options)));
                for _ in 0..8 {
                    assert!(poll!(&mut pipe).is_pending());
                    settle().await;
                }
                if fail {
                    sink.fail();
                    let error = timeout(&mut pipe).await.unwrap_err();
                    assert_eq!(error.to_string(), "disk full");
                }
                drop(pipe);

                let reader = source.get_reader();
                let read = timeout(reader.read()).await;
                assert_eq!(read, Ok(Some($chunk)), "destination failed: {fail}");
                assert_eq!(timeout(reader.read()).await, Ok(None));
            }
        };
    }

    #[test]
    fn dropped_pipe_returns_its_held_chunk() {
        run(|| async {
            check!(ReadableStream::builder(Once(1)).spawn(spawn), 1);
        });
    }

    #[test]
    fn dropped_pipe_returns_its_held_bytes() {
        run(|| async {
            check!(
                ReadableStream::builder_bytes(Once(1)).spawn(spawn),
                "\x01".into()
            );
        });
    }

    /// Fails the stream while the first chunk is being measured, and returns once it has failed.
    #[cfg(feature = "send")]
    struct FailsMeanwhile {
        sink: Full,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(feature = "send")]
    impl QueuingStrategy<u32> for FailsMeanwhile {
        fn size(&self, _chunk: &u32) -> usize {
            use std::sync::atomic::Ordering::SeqCst;

            self.sink.fail();
            let start = std::time::Instant::now();
            while !self.dropped.load(SeqCst) && start.elapsed().as_secs() < 5 {
                std::thread::yield_now();
            }
            1
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    #[cfg(feature = "send")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refused_write_returns_the_chunk_to_the_source() {
        struct TellsOfDrop(Full, Arc<std::sync::atomic::AtomicBool>);

        impl Drop for TellsOfDrop {
            fn drop(&mut self) {
                self.1.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        impl WritableSink<u32> for TellsOfDrop {
            async fn start(
                &mut self,
                controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                WritableSink::<u32>::start(&mut self.0, controller).await
            }

            async fn write(
                &mut self,
                _chunk: u32,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                unreachable!("the write is refused")
            }
        }

        let sink = Full::default();
        let dropped = Arc::default();
        let mut destination =
            WritableStream::builder(TellsOfDrop(sink.clone(), Arc::clone(&dropped)))
                .strategy(FailsMeanwhile {
                    sink: sink.clone(),
                    dropped,
                })
                .spawn(spawn);
        timeout(async {
            while sink.0.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await;

        let mut source = ReadableStream::from_vec(vec![1, 2]).spawn(spawn);
        let options = StreamPipeOptions {
            prevent_cancel: true,
            ..Default::default()
        };
        let error = timeout(source.pipe_to(&mut destination, Some(options)))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "disk full");
        assert_eq!(read_all(source).await, [1, 2]);
    }
}
