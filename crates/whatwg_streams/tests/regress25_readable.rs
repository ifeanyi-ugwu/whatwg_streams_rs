//! What a readable stream does with a chunk it accepted, how iteration ends, and what the
//! ready-made sources take before anyone reads.

mod support;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use support::{run, spawn, timeout};
use tokio::task::yield_now;
use whatwg_streams::{
    QueuingStrategy, ReadableSource, ReadableStream, ReadableStreamDefaultController, StreamResult,
};

type Controller = ReadableStreamDefaultController<u32>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

/// Enqueues nothing by itself. The test drives it through the controller it captures.
#[derive(Clone, Default)]
struct Push {
    controller: Arc<Mutex<Option<Controller>>>,
    pulls: Arc<AtomicUsize>,
}

impl Push {
    fn controller(&self) -> Controller {
        let controller = self.controller.lock().unwrap();
        controller.clone().expect("start() has run")
    }
}

impl ReadableSource<u32> for Push {
    async fn start(&mut self, controller: &mut Controller) -> StreamResult<()> {
        *self.controller.lock().unwrap() = Some(controller.clone());
        Ok(())
    }

    async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
        self.pulls.fetch_add(1, SeqCst);
        Ok(())
    }
}

mod accepted_chunks {
    use super::*;

    /// Closes the stream from `size()`, between the moment `enqueue()` finds it open and the moment
    /// it adds the chunk.
    struct ClosesStream(Push);

    impl QueuingStrategy<u32> for ClosesStream {
        fn size(&self, _chunk: &u32) -> usize {
            let _ = self.0.controller().close();
            1
        }

        fn high_water_mark(&self) -> usize {
            1
        }
    }

    #[test]
    fn a_chunk_whose_size_call_closes_the_stream_is_refused() {
        run(|| async {
            let source = Push::default();
            let stream = ReadableStream::builder(source.clone())
                .strategy(ClosesStream(source.clone()))
                .spawn(spawn);
            settle().await;
            assert!(source.controller().enqueue(1).is_err());
            assert_eq!(source.controller().desired_size(), Some(0));
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.read()).await.unwrap(), None);
        });
    }

    /// Closes the stream while another thread enqueues. Returns the chunks that were accepted, and
    /// those that the stream then delivered.
    #[cfg(feature = "send")]
    async fn enqueue_against_close(read_waiting: bool) -> (Vec<u32>, Vec<u32>) {
        use std::{sync::Barrier, thread};

        let source = Push::default();
        let stream = ReadableStream::builder(source.clone()).spawn(spawn);
        settle().await;
        let controller = source.controller();
        let (_locked, reader) = stream.get_reader().unwrap();
        let mut first = Box::pin(reader.read());
        if read_waiting {
            assert!(futures::poll!(&mut first).is_pending());
            settle().await;
        }

        let barrier = Arc::new(Barrier::new(2));
        let producer = thread::spawn({
            let (controller, barrier) = (controller.clone(), barrier.clone());
            move || {
                barrier.wait();
                (0..64)
                    .take_while(|n| controller.enqueue(*n).is_ok())
                    .collect()
            }
        });
        barrier.wait();
        controller.close().unwrap();
        let accepted = producer.join().unwrap();

        let mut delivered = Vec::new();
        delivered.extend(timeout(first).await.unwrap());
        while let Some(chunk) = timeout(reader.read()).await.unwrap() {
            delivered.push(chunk);
        }
        (accepted, delivered)
    }

    #[cfg(feature = "send")]
    #[test]
    fn a_concurrent_close_keeps_every_accepted_chunk() {
        run(|| async {
            for round in 0..500 {
                let (accepted, delivered) = enqueue_against_close(round % 2 == 0).await;
                assert_eq!(delivered, accepted, "round {round}");
            }
        });
    }
}
