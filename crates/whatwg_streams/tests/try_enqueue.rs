//! `try_enqueue()` takes a chunk only if the queue has room, and gives it back otherwise.

mod support;

use futures::FutureExt;
use std::sync::{Arc, Mutex};
use support::{run, spawn, timeout};
use tokio::sync::Semaphore;
use whatwg_streams::{
    ByteLengthQueuingStrategy, CountQueuingStrategy, QueuingStrategy, StreamError, StreamResult,
    TryEnqueueError, WritableSink, WritableStream, WritableStreamDefaultController,
    WritableStreamDefaultWriter,
};

/// Not `Clone` or `Debug`, as chunks need not be.
struct Chunk(u32);

/// Finishes one write per permit.
#[derive(Clone)]
struct Gated {
    permits: Arc<Semaphore>,
    written: Arc<Mutex<Vec<u32>>>,
}

impl Gated {
    fn new() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(0)),
            written: Arc::default(),
        }
    }

    fn writer(&self, mark: usize) -> WritableStreamDefaultWriter<Chunk> {
        WritableStream::builder(self.clone())
            .strategy(CountQueuingStrategy::new(mark))
            .spawn(spawn)
            .get_writer()
    }
}

impl WritableSink<Chunk> for Gated {
    async fn write(
        &mut self,
        chunk: Chunk,
        _: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.permits.acquire().await.unwrap().forget();
        self.written.lock().unwrap().push(chunk.0);
        Ok(())
    }
}

#[test]
fn a_full_queue_hands_the_chunk_back() {
    run(|| async {
        let sink = Gated::new();
        let writer = sink.writer(2);
        assert!(writer.try_enqueue(Chunk(1)).is_ok());
        assert!(writer.try_enqueue(Chunk(2)).is_ok());

        let refused = writer.try_enqueue(Chunk(3)).unwrap_err();
        assert!(matches!(refused, TryEnqueueError::Full(_)));
        assert_eq!(refused.into_inner().0, 3);
        assert_eq!(writer.desired_size(), Some(0));

        sink.permits.add_permits(1);
        timeout(writer.ready()).await.unwrap();
        assert!(writer.try_enqueue(Chunk(4)).is_ok());

        sink.permits.add_permits(2);
        timeout(writer.close()).await.unwrap();
        assert_eq!(*sink.written.lock().unwrap(), [1, 2, 4]);
    });
}

#[test]
fn any_room_takes_a_chunk_of_any_size() {
    struct Discard;

    impl WritableSink<String> for Discard {
        async fn write(
            &mut self,
            _: String,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
    }

    let (stream, _task) = WritableStream::builder(Discard)
        .strategy(ByteLengthQueuingStrategy::new(5))
        .prepare();
    let writer = stream.get_writer();
    let full = |chunk: &str| Err(TryEnqueueError::Full(chunk.to_string()));

    assert_eq!(writer.try_enqueue("1234".into()), Ok(()));
    assert_eq!(writer.try_enqueue("123456".into()), Ok(()));
    assert_eq!(writer.desired_size(), Some(-5));
    assert_eq!(writer.try_enqueue("1".into()), full("1"));
    assert_eq!(writer.try_enqueue("".into()), full(""));
}

/// The loop hangs a current-thread runtime if `ready()` and `try_enqueue()` disagree on what room is.
#[test]
fn a_retry_after_ready_waits_for_the_sink() {
    run(|| async {
        let sink = Gated::new();
        sink.permits.add_permits(Semaphore::MAX_PERMITS);
        let writer = WritableStream::builder(sink.clone())
            .strategy(Weighted)
            .spawn(spawn)
            .get_writer();
        timeout(async {
            for n in 0..20 {
                let mut chunk = Chunk(n);
                loop {
                    writer.ready().await.unwrap();
                    match writer.try_enqueue(chunk) {
                        Ok(()) => break,
                        Err(TryEnqueueError::Full(refused)) => chunk = refused,
                        Err(refused) => panic!("{refused}"),
                    }
                }
            }
            writer.close().await
        })
        .await
        .unwrap();
        assert!(sink.written.lock().unwrap().iter().copied().eq(0..20));
    });
}

/// Every chunk is larger than the room that the first one leaves.
struct Weighted;

impl QueuingStrategy<Chunk> for Weighted {
    fn size(&self, _: &Chunk) -> usize {
        3
    }

    fn high_water_mark(&self) -> usize {
        4
    }
}

/// Each of these streams has a full queue as well, and the caller hears of the end that is permanent.
#[test]
fn a_stream_that_takes_no_more_says_why() {
    #[track_caller]
    fn assert_rejected(writer: &WritableStreamDefaultWriter<Chunk>, expected: StreamError) {
        let refused = writer.try_enqueue(Chunk(7)).unwrap_err();
        assert_eq!(refused.to_string(), expected.to_string());
        let TryEnqueueError::Rejected { chunk, error } = refused else {
            panic!("the queue was reported as full");
        };
        assert_eq!((chunk.0, error), (7, expected));
    }

    run(|| async {
        let sink = Gated::new();
        let writer = sink.writer(1);
        writer.enqueue(Chunk(1)).unwrap();
        let mut close = Box::pin(writer.close());
        assert!(close.as_mut().now_or_never().is_none());
        assert_rejected(&writer, StreamError::Closing);
        sink.permits.add_permits(1);
        timeout(close).await.unwrap();
        assert_rejected(&writer, StreamError::Closed);

        let writer = Gated::new().writer(0);
        let reason = StreamError::from("stop");
        timeout(writer.abort(Some(reason.clone()))).await.unwrap();
        assert_rejected(&writer, reason);

        let (stream, task) = WritableStream::builder(Gated::new())
            .strategy(CountQueuingStrategy::new(0))
            .prepare();
        drop(task);
        assert_rejected(&stream.get_writer(), StreamError::TaskDropped);
    });
}

/// `size()` is user code, so it may use the stream that is asking.
#[test]
// A `send` strategy needs the `Arc`, and the same source runs on the `local` types.
#[cfg_attr(not(feature = "send"), allow(clippy::arc_with_non_send_sync))]
fn a_strategy_can_use_the_writer() {
    type SharedWriter = Arc<Mutex<Option<Arc<WritableStreamDefaultWriter<Chunk>>>>>;

    struct Nested(SharedWriter);

    impl QueuingStrategy<Chunk> for Nested {
        fn size(&self, chunk: &Chunk) -> usize {
            let writer = self.0.lock().unwrap().take();
            if let Some(writer) = writer {
                writer.try_enqueue(Chunk(chunk.0 + 1)).unwrap();
            }
            1
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    run(|| async {
        let shared = SharedWriter::default();
        let (stream, _task) = WritableStream::builder(Gated::new())
            .strategy(Nested(Arc::clone(&shared)))
            .prepare();
        let writer = Arc::new(stream.get_writer());
        *shared.lock().unwrap() = Some(Arc::clone(&writer));
        assert!(matches!(
            writer.try_enqueue(Chunk(1)),
            Err(TryEnqueueError::Full(Chunk(1)))
        ));
        assert_eq!(writer.desired_size(), Some(0));
    });
}

#[cfg(feature = "send")]
mod producers {
    use super::*;
    use futures::executor::block_on;
    use std::{sync::Barrier, thread};

    const PRODUCERS: u32 = 8;

    /// The task never runs, so nothing makes room again.
    #[test]
    fn producers_take_as_many_chunks_as_there_is_room_for() {
        for round in 0..2_000 {
            let mark = round % 20;
            let (stream, _task) = WritableStream::builder(Gated::new())
                .strategy(CountQueuingStrategy::new(mark))
                .prepare();
            let writer = stream.get_writer();
            let barrier = Barrier::new(PRODUCERS as usize);
            let taken: usize = thread::scope(|scope| {
                let producers: Vec<_> = (0..PRODUCERS)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            (0..4)
                                .filter(|&n| writer.try_enqueue(Chunk(n)).is_ok())
                                .count()
                        })
                    })
                    .collect();
                producers.into_iter().map(|p| p.join().unwrap()).sum()
            });
            assert_eq!(taken, mark);
            assert_eq!(writer.desired_size(), Some(0));
        }
    }

    #[test]
    fn producers_beside_a_running_sink_never_pass_the_mark() {
        const CHUNKS: u32 = 5_000;

        run(|| async {
            let sink = Gated::new();
            sink.permits.add_permits(Semaphore::MAX_PERMITS);
            let (stream, task) = WritableStream::builder(sink.clone())
                .strategy(CountQueuingStrategy::new(3))
                .prepare();
            let sink_thread = thread::spawn(|| block_on(task));
            let writer = stream.get_writer();

            thread::scope(|scope| {
                for producer in 0..PRODUCERS {
                    let writer = &writer;
                    scope.spawn(move || {
                        for n in 0..CHUNKS {
                            let mut chunk = Chunk(producer * CHUNKS + n);
                            while let Err(refused) = writer.try_enqueue(chunk) {
                                assert!(matches!(refused, TryEnqueueError::Full(_)));
                                chunk = refused.into_inner();
                                thread::yield_now();
                            }
                            let room = writer.desired_size().unwrap();
                            assert!(room >= 0, "{room}");
                        }
                    });
                }
            });

            timeout(writer.close()).await.unwrap();
            drop(writer);
            sink_thread.join().unwrap();
            let mut written = sink.written.lock().unwrap().clone();
            for producer in 0..PRODUCERS {
                let own = written.iter().filter(|&&n| n / CHUNKS == producer);
                assert!(own.is_sorted(), "a producer's chunks were reordered");
            }
            written.sort_unstable();
            assert!(written.iter().copied().eq(0..PRODUCERS * CHUNKS));
        });
    }
}
