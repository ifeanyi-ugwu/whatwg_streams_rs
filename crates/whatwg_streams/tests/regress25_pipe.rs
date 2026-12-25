//! What a tee does when one branch lags, and what a pipe reports when its signal fires as one of
//! its ends fails.

mod support;

use bytes::Bytes;
use futures::poll;
use std::{
    fmt::Debug,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::SeqCst},
    },
    task::Poll,
};
use support::{run, spawn, timeout};
use tokio::task::yield_now;
use whatwg_streams::{
    BackpressureMode, ByteStream, CountQueuingStrategy, DefaultStream, Locked, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    ReadableStreamDefaultReader, StreamResult, StreamTypeMarker, streams::readable::TeeSource,
};

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

/// Produces 1, 2, 3 and so on up to `last`, one per pull, and closes with the last.
struct Numbers {
    pulls: Arc<AtomicU32>,
    last: u32,
}

impl ReadableSource<u32> for Numbers {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        let next = self.pulls.fetch_add(1, SeqCst) + 1;
        controller.enqueue(next)?;
        if next == self.last {
            controller.close()?;
        }
        Ok(())
    }
}

impl ReadableByteSource for Numbers {
    async fn pull(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        let next = self.pulls.fetch_add(1, SeqCst) + 1;
        controller.enqueue(vec![next as u8])?;
        if next == self.last {
            controller.close()?;
        }
        Ok(())
    }
}

/// The readers of a tee's two branches, and how often its source has been pulled.
struct Tee<T: Send + 'static, S: StreamTypeMarker> {
    fast: ReadableStreamDefaultReader<T, TeeSource<T>, S, Locked>,
    slow: ReadableStreamDefaultReader<T, TeeSource<T>, S, Locked>,
    pulls: Arc<AtomicU32>,
    chunk: fn(u32) -> T,
}

/// Tees [`Numbers`] up to `last`, which are pulled only when the tee reads.
fn tee_numbers(
    mode: BackpressureMode,
    high_water_mark: usize,
    last: u32,
) -> Tee<u32, DefaultStream> {
    let pulls = Arc::new(AtomicU32::new(0));
    let (fast, slow) = ReadableStream::builder(Numbers {
        pulls: pulls.clone(),
        last,
    })
    .strategy(CountQueuingStrategy::new(0))
    .spawn(spawn)
    .tee()
    .backpressure_mode(mode)
    .strategy(CountQueuingStrategy::new(high_water_mark))
    .spawn(spawn)
    .unwrap();
    Tee {
        fast: fast.get_reader().unwrap().1,
        slow: slow.get_reader().unwrap().1,
        pulls,
        chunk: |n| n,
    }
}

/// The same over a byte stream, whose chunks are one byte each.
fn tee_bytes(mode: BackpressureMode, high_water_mark: usize, last: u32) -> Tee<Bytes, ByteStream> {
    let pulls = Arc::new(AtomicU32::new(0));
    let (fast, slow) = ReadableStream::builder_bytes(Numbers {
        pulls: pulls.clone(),
        last,
    })
    .spawn(spawn)
    .tee()
    .backpressure_mode(mode)
    .strategy(CountQueuingStrategy::new(high_water_mark))
    .spawn(spawn)
    .unwrap();
    Tee {
        fast: fast.get_reader().unwrap().1,
        slow: slow.get_reader().unwrap().1,
        pulls,
        chunk: |n| Bytes::from(vec![n as u8]),
    }
}

/// Both branches together may hold `limit` chunks. The slow one is over its own mark for most of
/// this, and does not ask for a chunk when it takes one.
async fn check_that_room_in_one_branch_serves_the_other<T, S>(tee: Tee<T, S>, limit: u32)
where
    T: Send + PartialEq + Debug + 'static,
    S: StreamTypeMarker,
{
    let Tee {
        fast,
        slow,
        pulls,
        chunk,
    } = tee;
    for n in 1..=limit {
        assert_eq!(timeout(fast.read()).await, Ok(Some(chunk(n))), "{limit}");
    }
    for n in 1..=5 {
        let mut waiting = Box::pin(fast.read());
        assert!(poll!(&mut waiting).is_pending());
        settle().await;
        assert!(poll!(&mut waiting).is_pending(), "no room yet, {limit}");
        assert_eq!(pulls.load(SeqCst), limit + n - 1, "{limit}");

        assert_eq!(timeout(slow.read()).await, Ok(Some(chunk(n))), "{limit}");
        settle().await;
        assert_eq!(
            poll!(&mut waiting),
            Poll::Ready(Ok(Some(chunk(limit + n)))),
            "the slow branch made room, {limit}"
        );
        assert_eq!(pulls.load(SeqCst), limit + n, "one pull for it, {limit}");
    }
}

#[test]
fn aggregate_serves_a_waiting_read_when_the_other_branch_takes_a_chunk() {
    run(|| async {
        for high_water_mark in [1, 2, 3] {
            let limit = 2 * high_water_mark as u32;
            let mode = BackpressureMode::Aggregate;
            let tee = tee_numbers(mode.clone(), high_water_mark, 100);
            check_that_room_in_one_branch_serves_the_other(tee, limit).await;
            let tee = tee_bytes(mode, high_water_mark, 100);
            check_that_room_in_one_branch_serves_the_other(tee, limit).await;
        }
    });
}

// Only a waiting read counts as room here, and for one chunk.
#[test]
fn aggregate_without_queues_needs_only_the_unread_chunk_taken() {
    run(|| async {
        let mode = BackpressureMode::Aggregate;
        check_that_room_in_one_branch_serves_the_other(tee_numbers(mode.clone(), 0, 100), 1).await;
        check_that_room_in_one_branch_serves_the_other(tee_bytes(mode, 0, 100), 1).await;
    });
}

async fn check_that_a_full_branch_does_not_withhold_the_end<T, S>(tee: Tee<T, S>, last: u32)
where
    T: Send + PartialEq + Debug + 'static,
    S: StreamTypeMarker,
{
    let Tee {
        fast, slow, chunk, ..
    } = tee;
    for n in 1..=last {
        assert_eq!(timeout(fast.read()).await, Ok(Some(chunk(n))), "{last}");
    }
    assert_eq!(timeout(fast.read()).await, Ok(None), "{last}");
    assert_eq!(timeout(fast.closed()).await, Ok(()), "{last}");
    for n in 1..=last {
        assert_eq!(timeout(slow.read()).await, Ok(Some(chunk(n))), "{last}");
    }
    assert_eq!(timeout(slow.read()).await, Ok(None), "{last}");
}

#[test]
fn slowest_consumer_ends_a_branch_that_has_every_chunk() {
    run(|| async {
        for high_water_mark in [1, 3] {
            let last = high_water_mark as u32;
            let mode = BackpressureMode::SlowestConsumer;
            let tee = tee_numbers(mode.clone(), high_water_mark, last);
            check_that_a_full_branch_does_not_withhold_the_end(tee, last).await;
            let tee = tee_bytes(mode, high_water_mark, last);
            check_that_a_full_branch_does_not_withhold_the_end(tee, last).await;
        }
    });
}

// The slow branch holds as many chunks as both may, so there is no room for another.
#[test]
fn aggregate_ends_a_branch_that_has_every_chunk() {
    run(|| async {
        for high_water_mark in [0, 1, 3] {
            let last = (2 * high_water_mark as u32).max(1);
            let mode = BackpressureMode::Aggregate;
            let tee = tee_numbers(mode.clone(), high_water_mark, last);
            check_that_a_full_branch_does_not_withhold_the_end(tee, last).await;
            let tee = tee_bytes(mode, high_water_mark, last);
            check_that_a_full_branch_does_not_withhold_the_end(tee, last).await;
        }
    });
}

/// A closed stream that still holds 1, 2 and 3, because the reads that took them were dropped.
async fn closed_with_chunks() -> ReadableStream<u32, Numbers, DefaultStream> {
    let source = Numbers {
        pulls: Arc::default(),
        last: 3,
    };
    let (_locked, reader) = ReadableStream::builder(source)
        .spawn(spawn)
        .get_reader()
        .unwrap();
    let mut reads: Vec<_> = (0..3).map(|_| Box::pin(reader.read())).collect();
    for read in &mut reads {
        assert!(poll!(read).is_pending());
    }
    settle().await;
    assert_eq!(timeout(reader.closed()).await, Ok(()));
    // Each one goes back to the front of the queue.
    while let Some(read) = reads.pop() {
        drop(read);
        settle().await;
    }
    drop(reads);
    reader.release_lock()
}

#[test]
fn chunks_left_in_a_closed_source_still_wait_for_room() {
    run(|| async {
        let (fast, slow) = closed_with_chunks()
            .await
            .tee()
            .backpressure_mode(BackpressureMode::SlowestConsumer)
            .spawn(spawn)
            .unwrap();
        let (_locked, fast) = fast.get_reader().unwrap();
        let (_locked, slow) = slow.get_reader().unwrap();
        for n in 1..=3 {
            let mut read = Box::pin(fast.read());
            assert_eq!(timeout(&mut read).await, Ok(Some(n)));
            let mut next = Box::pin(fast.read());
            assert!(poll!(&mut next).is_pending());
            settle().await;
            let end = if n == 3 {
                Poll::Ready(Ok(None))
            } else {
                Poll::Pending
            };
            assert_eq!(poll!(&mut next), end, "the slow branch still holds {n}");
            drop(next);
            assert_eq!(timeout(slow.read()).await, Ok(Some(n)));
        }
        assert_eq!(timeout(slow.read()).await, Ok(None));
    });
}

/// Interleavings that one thread cannot produce.
#[cfg(feature = "send")]
mod on_several_threads {
    use super::*;

    const ROUNDS: usize = 500;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_hears_of_room_made_while_a_read_arrives() {
        for round in 0..ROUNDS {
            let high_water_mark = round % 3;
            let limit = (2 * high_water_mark as u32).max(1);
            let source = Numbers {
                pulls: Arc::default(),
                last: u32::MAX,
            };
            let (fast, slow) = ReadableStream::builder(source)
                .spawn(tokio::spawn)
                .tee()
                .backpressure_mode(BackpressureMode::Aggregate)
                .strategy(CountQueuingStrategy::new(high_water_mark))
                .spawn_parts(tokio::spawn, tokio::spawn, tokio::spawn)
                .unwrap();
            let (_locked, fast) = fast.get_reader().unwrap();
            let (_locked, slow) = slow.get_reader().unwrap();
            for n in 1..=limit {
                assert_eq!(timeout(fast.read()).await, Ok(Some(n)), "{round}");
            }
            let read = tokio::spawn(async move { timeout(fast.read()).await });
            // The slow branch takes this one chunk and no more.
            assert_eq!(timeout(slow.read()).await, Ok(Some(1)), "{round}");
            assert_eq!(read.await.unwrap(), Ok(Some(limit + 1)), "{round}");
        }
    }
}
