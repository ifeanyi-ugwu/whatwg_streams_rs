//! `enqueue_when_ready()` finds room and takes it in one step, so producers that share a writer keep to
//! the high-water mark. Until then the call holds the chunk.

mod support;

use futures::FutureExt;
use std::{
    rc::Rc,
    sync::{Arc, Mutex},
};
use support::{run, spawn, timeout};
use tokio::{sync::Semaphore, task::spawn_local};
use whatwg_streams::{
    ByteLengthQueuingStrategy, CountQueuingStrategy, StreamError, StreamResult, WritableSink,
    WritableStream, WritableStreamDefaultController, WritableStreamDefaultWriter,
};

type Writer = WritableStreamDefaultWriter<u32>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

/// Finishes one write per permit.
#[derive(Clone)]
struct Gated {
    permits: Arc<Semaphore>,
    written: Arc<Mutex<Vec<u32>>>,
    controller: Arc<Mutex<Option<WritableStreamDefaultController>>>,
}

impl Gated {
    fn new() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(0)),
            written: Arc::default(),
            controller: Arc::default(),
        }
    }

    /// The writer's queue is full already, with chunk 0.
    fn full_writer(&self) -> Writer {
        let writer = WritableStream::builder(self.clone())
            .strategy(CountQueuingStrategy::new(1))
            .spawn(spawn)
            .get_writer();
        writer.enqueue(0).unwrap();
        writer
    }

    /// Finishes the next write.
    async fn release(&self) {
        self.permits.add_permits(1);
        settle().await;
    }

    fn written(&self) -> Vec<u32> {
        self.written.lock().unwrap().clone()
    }
}

impl WritableSink<u32> for Gated {
    async fn start(
        &mut self,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        *self.controller.lock().unwrap() = Some(controller.clone());
        Ok(())
    }

    async fn write(
        &mut self,
        chunk: u32,
        _: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.permits.acquire().await.unwrap().forget();
        self.written.lock().unwrap().push(chunk);
        Ok(())
    }
}

/// Every one of them is woken by the write, and there is room for one.
#[test]
fn callers_that_lose_the_room_wait_again() {
    run(|| async {
        let sink = Gated::new();
        let writer = Rc::new(sink.full_writer());
        let callers: Vec<_> = (1..=4)
            .map(|n| {
                let writer = Rc::clone(&writer);
                spawn_local(async move { writer.enqueue_when_ready(n).await })
            })
            .collect();
        settle().await;

        for taken in 1..=4 {
            sink.release().await;
            let finished = callers.iter().filter(|call| call.is_finished()).count();
            assert_eq!(finished, taken);
            assert_eq!(writer.desired_size(), Some(0));
        }

        sink.release().await;
        let mut written = sink.written();
        written.sort_unstable();
        assert_eq!(written, [0, 1, 2, 3, 4]);
        for call in callers {
            assert_eq!(call.await.unwrap(), Ok(()));
        }
    });
}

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

/// The task never runs, so nothing makes room again.
#[test]
fn a_large_chunk_passes_the_mark_by_less_than_its_size() {
    let (stream, _task) = WritableStream::builder(Discard)
        .strategy(ByteLengthQueuingStrategy::new(3))
        .prepare();
    let writer = stream.get_writer();
    writer.enqueue("12".into()).unwrap();

    let mut calls: Vec<_> = (0..3)
        .map(|_| Box::pin(writer.enqueue_when_ready("0123456789".into())))
        .collect();
    let taken = calls
        .iter_mut()
        .filter_map(|call| call.as_mut().now_or_never())
        .collect::<Vec<_>>();
    assert_eq!(taken, [Ok(())]);
    assert_eq!(writer.desired_size(), Some(-9));
}

#[test]
fn a_dropped_call_writes_nothing_and_holds_up_nobody() {
    run(|| async {
        let sink = Gated::new();
        let writer = sink.full_writer();
        let mut dropped = Box::pin(writer.enqueue_when_ready(1));
        let mut idle = Box::pin(writer.enqueue_when_ready(2));
        let mut waiting = Box::pin(writer.enqueue_when_ready(3));
        for call in [&mut dropped, &mut idle, &mut waiting] {
            assert!(call.as_mut().now_or_never().is_none());
        }

        sink.release().await;
        // Woken as the others were, and dropped without a poll.
        drop(dropped);
        assert_eq!(timeout(waiting).await, Ok(()));
        drop(idle);

        sink.permits.add_permits(1);
        assert_eq!(timeout(writer.close()).await, Ok(()));
        assert_eq!(sink.written(), [0, 3]);
    });
}

#[test]
fn with_a_mark_of_0_the_call_waits_until_the_stream_ends() {
    run(|| async {
        let sink = Gated::new();
        let writer = WritableStream::builder(sink.clone())
            .strategy(CountQueuingStrategy::new(0))
            .spawn(spawn)
            .get_writer();
        let mut call = Box::pin(writer.enqueue_when_ready(1));
        assert!(call.as_mut().now_or_never().is_none());
        settle().await;
        assert!(call.as_mut().now_or_never().is_none());

        timeout(writer.close()).await.unwrap();
        assert_eq!(timeout(call).await, Err(StreamError::Closed));
        assert!(sink.written().is_empty());
    });
}

#[test]
fn the_end_of_the_stream_reaches_every_caller() {
    run(|| async {
        for end in ["close", "error", "abort", "task"] {
            let sink = Gated::new();
            let (stream, task) = WritableStream::builder(sink.clone())
                .strategy(CountQueuingStrategy::new(1))
                .prepare();
            let task = spawn_local(task);
            let writer = Rc::new(stream.get_writer());
            writer.enqueue(0).unwrap();
            let callers: Vec<_> = (1..=3)
                .map(|n| {
                    let writer = Rc::clone(&writer);
                    spawn_local(async move { writer.enqueue_when_ready(n).await })
                })
                .collect();
            settle().await;

            // The sink still has chunk 0, so the calls do not wait for it to finish.
            let reason = StreamError::from("stop");
            let expected = match end {
                "close" => {
                    assert!(writer.close().now_or_never().is_none());
                    StreamError::Closing
                }
                "error" => {
                    let controller = sink.controller.lock().unwrap().clone();
                    controller.unwrap().error(reason.clone());
                    reason
                }
                "abort" => {
                    let abort = writer.abort(Some(reason.clone()));
                    assert!(abort.now_or_never().is_none());
                    reason
                }
                _ => {
                    task.abort();
                    StreamError::TaskDropped
                }
            };

            for caller in callers {
                let result = timeout(caller).await.unwrap();
                assert_eq!(result, Err(expected.clone()), "{end}");
            }
            sink.release().await;
            assert!(sink.written().iter().all(|&n| n == 0), "{end}");
        }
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
            let mark = round % PRODUCERS as usize;
            let (stream, _task) = WritableStream::builder(Gated::new())
                .strategy(CountQueuingStrategy::new(mark))
                .prepare();
            let writer = stream.get_writer();
            let barrier = Barrier::new(PRODUCERS as usize);
            let taken: usize = thread::scope(|scope| {
                let producers: Vec<_> = (0..PRODUCERS)
                    .map(|n| {
                        let (writer, barrier) = (&writer, &barrier);
                        scope.spawn(move || {
                            barrier.wait();
                            let call = writer.enqueue_when_ready(n).now_or_never();
                            usize::from(call.is_some())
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
        const CHUNKS: u32 = 2_000;

        run(|| async {
            let sink = Gated::new();
            sink.permits.add_permits(Semaphore::MAX_PERMITS);
            let (stream, task) = WritableStream::builder(sink.clone())
                .strategy(CountQueuingStrategy::new(1))
                .prepare();
            let sink_thread = thread::spawn(|| block_on(task));
            let writer = stream.get_writer();

            thread::scope(|scope| {
                for producer in 0..PRODUCERS {
                    let writer = &writer;
                    scope.spawn(move || {
                        for n in 0..CHUNKS {
                            block_on(writer.enqueue_when_ready(producer * CHUNKS + n)).unwrap();
                            let room = writer.desired_size().unwrap();
                            assert!(room >= 0, "{room}");
                        }
                    });
                }
            });

            timeout(writer.close()).await.unwrap();
            drop(writer);
            sink_thread.join().unwrap();
            let mut written = sink.written();
            for producer in 0..PRODUCERS {
                let own = written.iter().filter(|&&n| n / CHUNKS == producer);
                assert!(own.is_sorted(), "a producer's chunks were reordered");
            }
            written.sort_unstable();
            assert!(written.iter().copied().eq(0..PRODUCERS * CHUNKS));
        });
    }
}
