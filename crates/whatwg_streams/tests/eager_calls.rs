//! A call takes effect when it is made, and its future only reports the outcome.

mod support;

use std::sync::{Arc, Mutex};
use support::{run, timeout};
use tokio::sync::Semaphore;
use whatwg_streams::{
    ByteStream, Bytes, BytesMut, CountQueuingStrategy, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamError, StreamResult, StreamTypeMarker, TryEnqueueError, WritableSink, WritableStream,
    WritableStreamDefaultController, WritableStreamDefaultWriter,
};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn add(&self, entry: impl ToString) {
        self.0.lock().unwrap().push(entry.to_string());
    }

    fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

async fn let_tasks_run() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

mod writable {
    use super::*;
    use futures::FutureExt;

    /// Writes a chunk once `permits` has one for it.
    struct Sink {
        log: Log,
        permits: Arc<Semaphore>,
    }

    impl WritableSink<u32> for Sink {
        async fn write(
            &mut self,
            chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.permits.acquire().await.unwrap().forget();
            self.log.add(chunk);
            Ok(())
        }

        async fn close(self) -> StreamResult<()> {
            self.log.add("close");
            Ok(())
        }

        async fn abort(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            let reason = reason.map_or("no reason".into(), |reason| reason.to_string());
            self.log.add(format!("abort: {reason}"));
            Ok(())
        }
    }

    fn stream(permits: usize) -> (WritableStream<u32>, Log, Arc<Semaphore>) {
        let log = Log::default();
        let permits = Arc::new(Semaphore::new(permits));
        let sink = Sink {
            log: log.clone(),
            permits: permits.clone(),
        };
        let stream = WritableStream::builder(sink).spawn(support::spawn);
        (stream, log, permits)
    }

    #[test]
    fn a_write_after_close_is_refused() {
        run(|| async {
            let (stream, log, _permits) = stream(9);
            let writer = stream.get_writer();

            let first = writer.write(1);
            let closed = writer.close();
            let late = writer.write(2);

            assert_eq!(timeout(late).await, Err(StreamError::Closing));
            assert_eq!(timeout(first).await, Ok(()));
            assert_eq!(timeout(closed).await, Ok(()));
            assert_eq!(log.entries(), ["1", "close"]);
        });
    }

    #[test]
    fn a_dropped_close_still_closes() {
        run(|| async {
            let (stream, log, _permits) = stream(9);
            let writer = stream.get_writer();

            writer.enqueue(1).unwrap();
            drop(writer.close());

            assert_eq!(timeout(writer.closed()).await, Ok(()));
            assert_eq!(log.entries(), ["1", "close"]);
        });
    }

    #[test]
    fn a_dropped_abort_still_aborts() {
        run(|| async {
            let (stream, log, _permits) = stream(9);
            let writer = stream.get_writer();

            drop(writer.abort(Some("stop".into())));

            let error = timeout(writer.closed()).await.unwrap_err();
            assert_eq!(error.to_string(), "stop");
            assert_eq!(log.entries(), ["abort: stop"]);
        });
    }

    #[test]
    fn a_write_after_abort_is_refused() {
        run(|| async {
            let (stream, log, permits) = stream(0);
            let writer = stream.get_writer();
            let running = writer.write(1);
            let queued = writer.write(2);
            let_tasks_run().await;

            let reason = StreamError::from("stop");
            let aborted = writer.abort(Some(reason.clone()));

            assert_eq!(writer.desired_size(), None);
            assert_eq!(writer.ready().now_or_never(), Some(Err(reason.clone())));
            assert_eq!(writer.enqueue(3), Err(reason.clone()));
            let refused = writer.try_enqueue(4).unwrap_err();
            assert!(matches!(
                refused,
                TryEnqueueError::Rejected { chunk: 4, .. }
            ));
            let late = writer.enqueue_when_ready(5).now_or_never();
            assert_eq!(late, Some(Err(reason.clone())));
            assert_eq!(timeout(writer.write(6)).await, Err(reason.clone()));

            permits.add_permits(9);
            assert_eq!(timeout(running).await, Ok(()));
            assert_eq!(timeout(queued).await, Err(reason.clone()));
            assert_eq!(timeout(aborted).await, Ok(()));
            assert_eq!(timeout(writer.closed()).await, Err(reason));
            assert_eq!(log.entries(), ["1", "abort: stop"]);
        });
    }

    /// The first of two failures is the error of the stream, before and after its task has seen them.
    #[test]
    fn a_second_abort_does_not_change_the_error() {
        run(|| async {
            let (stream, _log, _permits) = stream(9);
            drop(stream.abort(None));
            drop(stream.abort(Some("later".into())));
            let writer = stream.get_writer();
            assert_eq!(writer.enqueue(1), Err(StreamError::Aborted));
            assert_eq!(timeout(writer.closed()).await, Err(StreamError::Aborted));
            assert_eq!(writer.enqueue(1), Err(StreamError::Aborted));
        });
    }

    #[test]
    fn a_stream_without_a_writer_closes_and_aborts_when_called() {
        run(|| async {
            let (stream, _log, _permits) = stream(9);
            drop(stream.close());
            let writer = stream.get_writer();
            assert_eq!(writer.enqueue(1), Err(StreamError::Closing));
            assert_eq!(timeout(writer.closed()).await, Ok(()));

            let (stream, _log, _permits) = self::stream(9);
            drop(stream.abort(Some("stop".into())));
            let writer = stream.get_writer();
            assert_eq!(writer.enqueue(1).unwrap_err().to_string(), "stop");
            let error = timeout(writer.closed()).await.unwrap_err();
            assert_eq!(error.to_string(), "stop");
        });
    }

    #[test]
    fn a_flush_waits_for_the_writes_before_the_call_alone() {
        run(|| async {
            let (stream, log, permits) = stream(0);
            let writer = stream.get_writer();

            writer.enqueue(1).unwrap();
            let flushed = writer.flush();
            writer.enqueue(2).unwrap();
            permits.add_permits(1);

            assert_eq!(timeout(flushed).await, Ok(()));
            assert_eq!(log.entries(), ["1"]);

            permits.add_permits(1);
            let stream = writer.release_lock();
            let flushed = stream.flush();
            let writer = stream.get_writer();
            writer.enqueue(3).unwrap();

            assert_eq!(timeout(flushed).await, Ok(()));
            assert_eq!(log.entries(), ["1", "2"]);
        });
    }

    #[test]
    fn the_futures_do_not_borrow_the_writer() {
        run(|| async {
            let (stream, log, _permits) = stream(9);
            let writer = stream.get_writer();

            writer.enqueue(1).unwrap();
            let flushed = support::spawn(writer.flush());
            let closed = support::spawn(writer.close());
            drop(writer);

            assert_eq!(timeout(flushed).await.unwrap(), Ok(()));
            assert_eq!(timeout(closed).await.unwrap(), Ok(()));
            assert_eq!(log.entries(), ["1", "close"]);
        });
    }

    /// Drops the writer, or gets the stream back from it.
    fn release_or_drop(
        writer: WritableStreamDefaultWriter<u32>,
        release: bool,
    ) -> Option<WritableStream<u32>> {
        release.then(|| writer.release_lock())
    }

    #[test]
    fn a_wait_fails_with_its_writer() {
        run(|| async {
            for release in [true, false] {
                for polled in [true, false] {
                    let (stream, log, permits) = stream(0);
                    let writer = stream.get_writer();
                    let writes = [writer.write(1).boxed_local(), writer.write(2).boxed_local()];
                    writer.enqueue(3).unwrap();
                    let mut waits = [writer.ready().boxed_local(), writer.closed().boxed_local()];
                    if polled {
                        for wait in &mut waits {
                            assert!(wait.now_or_never().is_none());
                        }
                    }

                    let stream = release_or_drop(writer, release);

                    for wait in waits {
                        assert_eq!(timeout(wait).await, Err(StreamError::WriterReleased));
                    }
                    permits.add_permits(9);
                    for write in writes {
                        assert_eq!(timeout(write).await, Ok(()));
                    }
                    if let Some(stream) = stream {
                        let writer = stream.get_writer();
                        assert_eq!(timeout(writer.ready()).await, Ok(()));
                        assert_eq!(timeout(writer.close()).await, Ok(()));
                        assert_eq!(timeout(writer.closed()).await, Ok(()));
                    }
                    let_tasks_run().await;
                    assert_eq!(log.entries()[..3], ["1", "2", "3"]);
                }
            }
        });
    }

    #[test]
    fn a_wait_wakes_when_its_writer_goes() {
        run(|| async {
            for release in [true, false] {
                let (stream, _log, _permits) = stream(0);
                let writer = stream.get_writer();
                writer.enqueue(1).unwrap();
                let ready = support::spawn(writer.ready());
                let closed = support::spawn(writer.closed());
                let_tasks_run().await;
                let _stream = release_or_drop(writer, release);
                for wait in [ready, closed] {
                    let released = Err(StreamError::WriterReleased);
                    assert_eq!(timeout(wait).await.unwrap(), released);
                }
            }
        });
    }

    /// Its writer can go before the wait is polled. What it waits for came first all the same.
    #[test]
    fn a_wait_that_was_over_reports_that() {
        run(|| async {
            for release in [true, false] {
                let (stream, _log, _permits) = stream(9);
                let writer = stream.get_writer();
                let (ready, closed) = (writer.ready(), writer.closed());
                assert_eq!(timeout(writer.close()).await, Ok(()));
                let _stream = release_or_drop(writer, release);
                assert_eq!(timeout(ready).await, Ok(()));
                assert_eq!(timeout(closed).await, Ok(()));

                let (stream, _log, _permits) = self::stream(9);
                let writer = stream.get_writer();
                let (ready, closed) = (writer.ready(), writer.closed());
                assert_eq!(timeout(writer.abort(None)).await, Ok(()));
                let _stream = release_or_drop(writer, release);
                assert_eq!(timeout(ready).await, Err(StreamError::Aborted));
                assert_eq!(timeout(closed).await, Err(StreamError::Aborted));

                let (stream, _log, _permits) = self::stream(0);
                let writer = stream.get_writer();
                let ready = writer.ready();
                if let Some(stream) = release_or_drop(writer, release) {
                    stream.get_writer().enqueue(1).unwrap();
                }
                assert_eq!(timeout(ready).await, Ok(()), "there was room");
            }
        });
    }

    /// The sink is still at work, so the stream has not ended.
    #[test]
    fn a_wait_does_not_outlast_its_writer_while_the_stream_ends() {
        run(|| async {
            for release in [true, false] {
                let (stream, _log, permits) = stream(0);
                let writer = stream.get_writer();
                writer.enqueue(1).unwrap();
                let (ready, closed) = (writer.ready(), writer.closed());
                let closing = writer.close();
                let _stream = release_or_drop(writer, release);
                permits.add_permits(1);
                assert_eq!(timeout(closing).await, Ok(()));
                assert_eq!(timeout(ready).await, Ok(()));
                assert_eq!(timeout(closed).await, Err(StreamError::WriterReleased));

                let (stream, _log, permits) = self::stream(0);
                let writer = stream.get_writer();
                writer.enqueue(1).unwrap();
                let (ready, closed) = (writer.ready(), writer.closed());
                let aborting = writer.abort(None);
                let _stream = release_or_drop(writer, release);
                permits.add_permits(1);
                assert_eq!(timeout(aborting).await, Ok(()));
                assert_eq!(timeout(ready).await, Err(StreamError::Aborted));
                assert_eq!(timeout(closed).await, Err(StreamError::WriterReleased));
            }
        });
    }
}

mod readable {
    use super::*;
    use futures::{FutureExt, future::poll_immediate};
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    /// Hands its controller out, and logs each `pull()` and `cancel()`.
    struct Pushed<C> {
        controller: tokio::sync::mpsc::UnboundedSender<C>,
        log: Log,
    }

    impl ReadableSource<u32> for Pushed<ReadableStreamDefaultController<u32>> {
        async fn start(
            &mut self,
            controller: &mut ReadableStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            let _ = self.controller.send(controller.clone());
            Ok(())
        }

        async fn pull(
            &mut self,
            _controller: &mut ReadableStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            self.log.add("pull");
            Ok(())
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            self.log.add(format!("cancel: {}", reason.unwrap()));
            Ok(())
        }
    }

    impl ReadableByteSource for Pushed<ReadableByteStreamController> {
        async fn start(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            let _ = self.controller.send(controller.clone());
            Ok(())
        }

        async fn pull(
            &mut self,
            _controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            self.log.add("pull");
            Ok(())
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            self.log.add(format!("cancel: {}", reason.unwrap()));
            Ok(())
        }
    }

    async fn controller<C>(mut started: UnboundedReceiver<C>) -> C {
        timeout(started.recv()).await.unwrap()
    }

    async fn numbers() -> (
        ReadableStream<u32>,
        ReadableStreamDefaultController<u32>,
        Log,
    ) {
        let (tx, rx) = unbounded_channel();
        let log = Log::default();
        let source = Pushed {
            controller: tx,
            log: log.clone(),
        };
        let stream = ReadableStream::builder(source)
            .strategy(CountQueuingStrategy::new(0))
            .spawn(support::spawn);
        (stream, controller(rx).await, log)
    }

    async fn bytes() -> (
        ReadableStream<Bytes, ByteStream>,
        ReadableByteStreamController,
        Log,
    ) {
        let (tx, rx) = unbounded_channel();
        let log = Log::default();
        let source = Pushed {
            controller: tx,
            log: log.clone(),
        };
        let stream = ReadableStream::builder_bytes(source).spawn(support::spawn);
        (stream, controller(rx).await, log)
    }

    mod order {
        use super::*;

        #[test]
        fn default_reads_are_served_as_they_were_called() {
            run(|| async {
                let (stream, controller, _log) = numbers().await;
                let reader = stream.get_reader();
                controller.enqueue(1).unwrap();
                controller.enqueue(2).unwrap();

                let first = reader.read();
                let second = reader.read();

                assert_eq!(timeout(second).await, Ok(Some(2)));
                assert_eq!(timeout(first).await, Ok(Some(1)));
            });
        }

        #[test]
        fn default_reads_of_bytes_are_served_as_they_were_called() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_reader();

                let waiting = reader.read();
                controller.enqueue("a").unwrap();
                controller.enqueue("b").unwrap();
                let queued = reader.read();

                assert_eq!(timeout(queued).await, Ok(Some("b".into())));
                assert_eq!(timeout(waiting).await, Ok(Some("a".into())));
            });
        }

        #[test]
        fn byob_reads_are_served_as_they_were_called() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_byob_reader();
                let (mut first, mut second) = ([0; 2], [0; 2]);

                let waiting = reader.read(&mut first);
                controller.enqueue("ab").unwrap();
                controller.enqueue("cd").unwrap();
                let queued = reader.read(&mut second);

                assert_eq!(timeout(queued).await, Ok(2));
                assert_eq!(timeout(waiting).await, Ok(2));
                assert_eq!((&first, &second), (b"ab", b"cd"));
            });
        }

        #[test]
        fn owned_reads_are_served_as_they_were_called() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_byob_reader();

                let waiting = reader.read_owned(BytesMut::zeroed(2));
                controller.enqueue("ab").unwrap();
                controller.enqueue("cd").unwrap();
                let queued = reader.read_owned(BytesMut::zeroed(2));

                assert_eq!(timeout(queued).await.unwrap(), "cd");
                assert_eq!(timeout(waiting).await.unwrap(), "ab");
            });
        }

        #[test]
        fn a_read_after_cancel_finds_the_end() {
            run(|| async {
                let (stream, controller, _log) = numbers().await;
                let reader = stream.get_reader();
                controller.enqueue(1).unwrap();
                controller.enqueue(2).unwrap();

                let before = reader.read();
                let cancelled = reader.cancel(Some("stop".into()));
                let after = reader.read();

                assert_eq!(timeout(after).await, Ok(None));
                assert_eq!(timeout(cancelled).await, Ok(()));
                assert_eq!(timeout(before).await, Ok(Some(1)));
            });
        }
    }

    /// Before the task has run.
    #[test]
    fn a_controller_hears_of_a_cancel_at_once() {
        run(|| async {
            let (stream, controller, _log) = numbers().await;
            controller.enqueue(1).unwrap();
            drop(stream.cancel(Some("stop".into())));
            assert_eq!(controller.enqueue(2), Err(StreamError::Closed));
            assert_eq!(controller.close(), Err(StreamError::Closed));
            assert_eq!(controller.desired_size(), Some(0));
            assert!(controller.is_closed_or_errored());
            controller.error("late".into());
            assert_eq!(controller.enqueue(2), Err(StreamError::Closed));
            assert_eq!(timeout(stream.get_reader().closed()).await, Ok(()));

            let (stream, controller, _log) = numbers().await;
            controller.error(StreamError::Aborted);
            let cancelled = stream.cancel(Some("late".into()));
            assert_eq!(controller.enqueue(2), Err(StreamError::Errored));
            assert_eq!(timeout(cancelled).await, Err(StreamError::Aborted));

            let (stream, controller, _log) = bytes().await;
            controller.enqueue("ab").unwrap();
            drop(stream.cancel(Some("stop".into())));
            assert_eq!(controller.enqueue("cd"), Err(StreamError::Closed));
            assert_eq!(controller.desired_size(), Some(0));
        });
    }

    #[test]
    fn a_dropped_cancel_still_cancels() {
        run(|| async {
            let (stream, _controller, log) = numbers().await;
            drop(stream.cancel(Some("stream".into())));
            let_tasks_run().await;
            assert_eq!(log.entries(), ["cancel: stream"]);

            let (stream, _controller, log) = numbers().await;
            let reader = stream.get_reader();
            drop(reader.cancel(Some("reader".into())));
            let_tasks_run().await;
            assert_eq!(log.entries(), ["cancel: reader"]);

            let (stream, _controller, log) = bytes().await;
            let reader = stream.get_byob_reader();
            drop(reader.cancel(Some("byob".into())));
            let_tasks_run().await;
            assert_eq!(log.entries(), ["cancel: byob"]);
        });
    }

    #[test]
    fn a_read_asks_the_source_before_it_is_polled() {
        run(|| async {
            let (stream, _controller, log) = numbers().await;
            let reader = stream.get_reader();
            let_tasks_run().await;
            assert!(log.entries().is_empty());
            let _read = reader.read();
            let_tasks_run().await;
            assert_eq!(log.entries(), ["pull"]);

            let (stream, controller, log) = bytes().await;
            let reader = stream.get_byob_reader();
            let mut buffer = [0; 4];
            let read = reader.read(&mut buffer);
            let_tasks_run().await;
            assert_eq!(log.entries(), ["pull"]);

            // The buffer is there for the source as well.
            drop(read);
            let read = reader.read_owned(BytesMut::zeroed(2));
            let mut request = controller.byob_request().expect("a read waits");
            request.copy_from_slice(b"ab");
            request.respond(2).unwrap();
            assert_eq!(timeout(read).await.unwrap(), "ab");
        });
    }

    /// What was taken for a read at the call goes back when the future is dropped, whether or not it
    /// was ever polled.
    mod dropped {
        use super::*;

        #[test]
        fn a_default_read_returns_its_chunk() {
            run(|| async {
                let (stream, controller, _log) = numbers().await;
                let reader = stream.get_reader();
                controller.enqueue(1).unwrap();
                controller.enqueue(2).unwrap();

                drop(reader.read());
                let read = reader.read();
                let_tasks_run().await;
                drop(read);

                assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
                assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
            });
        }

        /// In whatever order they are dropped.
        #[test]
        fn default_reads_dropped_together_keep_their_chunks_in_order() {
            run(|| async {
                for order in [
                    [0, 1, 2],
                    [2, 1, 0],
                    [1, 0, 2],
                    [1, 2, 0],
                    [0, 2, 1],
                    [2, 0, 1],
                ] {
                    for settled in [false, true] {
                        let (stream, controller, _log) = numbers().await;
                        for chunk in 1..=4 {
                            controller.enqueue(chunk).unwrap();
                        }
                        controller.close().unwrap();
                        let reader = stream.get_reader();
                        let mut reads = [(); 3].map(|()| Some(reader.read()));
                        if settled {
                            let_tasks_run().await;
                        }
                        for index in order {
                            reads[index] = None;
                        }
                        let mut got = Vec::new();
                        while let Some(chunk) = timeout(reader.read()).await.unwrap() {
                            got.push(chunk);
                        }
                        assert_eq!(got, [1, 2, 3, 4], "{order:?}, settled: {settled}");
                    }
                }
            });
        }

        #[test]
        fn a_read_across_chunks_returns_them_all() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_byob_reader();
                for chunk in ["ab", "cd", "ef"] {
                    controller.enqueue(chunk).unwrap();
                }
                controller.close().unwrap();

                let mut buffer = [0; 5];
                drop(reader.read(&mut buffer));
                drop(reader.read_owned(BytesMut::zeroed(6)));
                assert_eq!(timeout(reader.read(&mut buffer)).await, Ok(5));
                assert_eq!(&buffer, b"abcde");
                assert_eq!(timeout(reader.read(&mut buffer)).await, Ok(1));
                assert_eq!(buffer[0], b'f');
                assert_eq!(timeout(reader.read(&mut buffer)).await, Ok(0));
            });
        }

        /// Any reads, dropped in any order, leave the bytes as they were.
        #[test]
        fn reads_of_every_kind_leave_the_bytes_in_order() {
            run(|| async {
                let mut seed = 7u32;
                let mut random = move |below: usize| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (seed >> 16) as usize % below
                };
                for round in 0..300 {
                    let (stream, controller, _log) = bytes().await;
                    let mut stream = Some(stream);
                    let mut expected = Vec::new();
                    // A read can also outlive the reader that made it.
                    let mut reads: Vec<futures::future::LocalBoxFuture<'static, ()>> = Vec::new();
                    for _ in 0..random(20) {
                        match random(4) {
                            0 => {
                                let chunk: Vec<u8> =
                                    (0..=random(5)).map(|_| random(256) as u8).collect();
                                expected.extend_from_slice(&chunk);
                                controller.enqueue(chunk).unwrap();
                            }
                            1 => {
                                let reader = stream.take().unwrap().get_reader();
                                reads.push(reader.read().map(drop).boxed_local());
                                stream = Some(reader.release_lock());
                            }
                            2 => {
                                let reader = stream.take().unwrap().get_byob_reader();
                                let buffer = BytesMut::zeroed(1 + random(9));
                                reads.push(reader.read_owned(buffer).map(drop).boxed_local());
                                stream = Some(reader.release_lock());
                            }
                            _ if !reads.is_empty() => {
                                drop(reads.swap_remove(random(reads.len())));
                            }
                            _ => {}
                        }
                    }
                    while !reads.is_empty() {
                        drop(reads.swap_remove(random(reads.len())));
                    }
                    controller.close().unwrap();

                    let reader = stream.unwrap().get_reader();
                    let mut got = Vec::new();
                    while let Some(chunk) = timeout(reader.read()).await.unwrap() {
                        got.extend_from_slice(&chunk);
                    }
                    assert_eq!(got, expected, "round {round}");
                }
            });
        }
    }

    /// The same for the chunks of a default stream, whose task runs at any point between.
    #[test]
    fn default_reads_dropped_in_any_order_leave_the_chunks_in_order() {
        run(|| async {
            let mut seed = 11u32;
            let mut random = move |below: usize| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (seed >> 16) as usize % below
            };
            for round in 0..300 {
                let (stream, controller, _log) = numbers().await;
                let mut reader = stream.get_reader();
                let mut chunks = 0..;
                let mut reads = Vec::new();
                for _ in 0..random(30) {
                    match random(5) {
                        0 | 1 => controller.enqueue(chunks.next().unwrap()).unwrap(),
                        2 => reads.push(reader.read()),
                        3 if !reads.is_empty() => {
                            drop(reads.swap_remove(random(reads.len())));
                        }
                        4 => tokio::task::yield_now().await,
                        _ => reader = reader.release_lock().get_reader(),
                    }
                }
                while !reads.is_empty() {
                    drop(reads.swap_remove(random(reads.len())));
                }
                controller.close().unwrap();

                let mut got = Vec::new();
                while let Some(chunk) = timeout(reader.read()).await.unwrap() {
                    got.push(chunk);
                }
                let expected: Vec<_> = (0..chunks.start).collect();
                assert_eq!(got, expected, "round {round}");
            }
        });
    }

    /// A stream that is polled itself, as an `AsyncRead` or a `Stream`.
    mod polled {
        use super::*;
        use futures::{AsyncRead, StreamExt};
        use std::{future::poll_fn, pin::Pin, task::Poll};

        /// Polls once.
        async fn poll_read(
            stream: &mut ReadableStream<Bytes, ByteStream>,
            buffer: &mut [u8],
        ) -> Poll<std::io::Result<usize>> {
            poll_fn(|cx| Poll::Ready(Pin::new(&mut *stream).poll_read(cx, buffer))).await
        }

        #[test]
        fn an_empty_buffer_reads_nothing() {
            run(|| async {
                let (mut stream, controller, log) = bytes().await;
                assert!(matches!(
                    poll_read(&mut stream, &mut []).await,
                    Poll::Ready(Ok(0))
                ));
                let_tasks_run().await;
                assert!(log.entries().is_empty());

                controller.enqueue("ab").unwrap();
                assert!(matches!(
                    poll_read(&mut stream, &mut []).await,
                    Poll::Ready(Ok(0))
                ));
                assert_eq!(timeout(stream.next()).await, Some(Ok("ab".into())));
            });
        }

        #[test]
        fn a_read_fills_its_buffer_across_chunks() {
            run(|| async {
                let (mut stream, controller, _log) = bytes().await;
                for chunk in ["ab", "cd", "ef"] {
                    controller.enqueue(chunk).unwrap();
                }
                let mut buffer = [0; 5];
                assert!(matches!(
                    poll_read(&mut stream, &mut buffer).await,
                    Poll::Ready(Ok(5))
                ));
                assert_eq!(&buffer, b"abcde");
            });
        }

        /// A `poll_read` that has to come back has taken several chunks, and `next()` carries on with it.
        #[test]
        fn next_after_a_pending_poll_read_loses_no_bytes() {
            run(|| async {
                let (mut stream, controller, _log) = bytes().await;
                let sent: Vec<u8> = (0..2000u32).map(|n| (n % 251) as u8).collect();
                for byte in &sent {
                    controller.enqueue(vec![*byte]).unwrap();
                }
                controller.close().unwrap();

                let mut got = Vec::new();
                let mut switched = 0;
                loop {
                    let mut buffer = [0; 3];
                    match poll_read(&mut stream, &mut buffer).await {
                        Poll::Ready(read) => match read.unwrap() {
                            0 => break,
                            len => got.extend_from_slice(&buffer[..len]),
                        },
                        Poll::Pending => {
                            switched += 1;
                            got.extend_from_slice(&timeout(stream.next()).await.unwrap().unwrap());
                        }
                    }
                }
                assert!(switched > 0);
                assert_eq!(got, sent);
            });
        }

        /// The bytes come between the call and its first poll, as they can from another thread.
        #[test]
        fn reads_served_before_their_first_poll_let_other_tasks_run() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_reader();
                let mut yielded = 0;
                for round in 0..500 {
                    let mut read = Box::pin(reader.read());
                    controller.enqueue(vec![round as u8]).unwrap();
                    let chunk = match poll_immediate(&mut read).await {
                        Some(chunk) => chunk,
                        None => {
                            yielded += 1;
                            timeout(read).await
                        }
                    };
                    assert_eq!(chunk.unwrap().unwrap(), [round as u8][..]);
                }
                assert!((1..50).contains(&yielded), "{yielded} of 500");
            });
        }
    }

    mod without_the_reader {
        use super::*;

        #[test]
        fn a_waiting_read_fails_and_leaves_its_chunk() {
            run(|| async {
                for release in [true, false] {
                    let (stream, controller, _log) = numbers().await;
                    let reader = stream.get_reader();
                    let read = support::spawn(reader.read());
                    let_tasks_run().await;
                    let stream = release_or_drop(reader, release, |reader| reader.release_lock());
                    let released = Err(StreamError::ReaderReleased);
                    assert_eq!(timeout(read).await.unwrap(), released, "release: {release}");
                    let Some(stream) = stream else {
                        assert_eq!(controller.enqueue(1), Err(StreamError::Closed));
                        continue;
                    };
                    controller.enqueue(1).unwrap();
                    assert_eq!(timeout(stream.get_reader().read()).await, Ok(Some(1)));
                }
            });
        }

        #[test]
        fn a_waiting_byte_read_fails_and_leaves_its_bytes() {
            run(|| async {
                for release in [true, false] {
                    let (stream, controller, _log) = bytes().await;
                    let reader = stream.get_byob_reader();
                    let mut buffer = [0; 4];
                    let into = reader.read(&mut buffer);
                    let owned = reader.read_owned(BytesMut::zeroed(4));
                    let stream = release_or_drop(reader, release, |reader| reader.release_lock());
                    let_tasks_run().await;
                    assert_eq!(timeout(into).await, Err(StreamError::ReaderReleased));
                    assert_eq!(timeout(owned).await, Err(StreamError::ReaderReleased));
                    let Some(stream) = stream else {
                        assert_eq!(controller.enqueue("ab"), Err(StreamError::Closed));
                        continue;
                    };

                    let reader = stream.get_reader();
                    let read = reader.read();
                    let stream = reader.release_lock();
                    controller.enqueue("ab").unwrap();
                    assert_eq!(timeout(read).await, Err(StreamError::ReaderReleased));
                    let next = timeout(stream.get_reader().read()).await;
                    assert_eq!(next, Ok(Some("ab".into())));
                }
            });
        }

        #[test]
        fn a_wait_fails_with_its_reader() {
            run(|| async {
                for release in [true, false] {
                    let (stream, controller, log) = numbers().await;
                    let reader = stream.get_reader();
                    let ready = support::spawn(reader.ready());
                    let closed = support::spawn(reader.closed());
                    let_tasks_run().await;
                    assert_eq!(log.entries(), ["pull"]);
                    let stream = release_or_drop(reader, release, |reader| reader.release_lock());
                    let released = Err(StreamError::ReaderReleased);
                    assert_eq!(
                        timeout(ready).await.unwrap(),
                        released,
                        "release: {release}"
                    );
                    assert_eq!(
                        timeout(closed).await.unwrap(),
                        released,
                        "release: {release}"
                    );
                    assert_eq!(controller.enqueue(1).is_ok(), release);
                    if let Some(stream) = stream {
                        let reader = stream.get_reader();
                        assert_eq!(timeout(reader.ready()).await, Ok(()));
                        assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
                        controller.close().unwrap();
                        assert_eq!(timeout(reader.closed()).await, Ok(()));
                    }

                    let (stream, controller, _log) = bytes().await;
                    let reader = stream.get_reader();
                    let ready = support::spawn(reader.ready());
                    let closed = support::spawn(reader.closed());
                    let_tasks_run().await;
                    let stream = release_or_drop(reader, release, |reader| reader.release_lock());
                    let released = Err(StreamError::ReaderReleased);
                    assert_eq!(
                        timeout(ready).await.unwrap(),
                        released,
                        "release: {release}"
                    );
                    assert_eq!(
                        timeout(closed).await.unwrap(),
                        released,
                        "release: {release}"
                    );
                    assert_eq!(controller.enqueue("a").is_ok(), release);

                    let Some(stream) = stream else { continue };
                    let reader = stream.get_byob_reader();
                    let (ready, closed) = (reader.ready(), reader.closed());
                    drop(reader);
                    let_tasks_run().await;
                    assert_eq!(timeout(ready).await, Err(StreamError::ReaderReleased));
                    assert_eq!(timeout(closed).await, Err(StreamError::ReaderReleased));
                }
            });
        }

        /// Its reader can go before the wait is polled. The end came first all the same.
        #[test]
        fn a_wait_for_an_end_that_came_reports_the_end() {
            run(|| async {
                for release in [true, false] {
                    let (stream, controller, _log) = numbers().await;
                    let reader = stream.get_reader();
                    let read = reader.read();
                    let (ready, closed) = (reader.ready(), reader.closed());
                    controller.enqueue(1).unwrap();
                    controller.close().unwrap();
                    let _stream = release_or_drop(reader, release, |reader| reader.release_lock());
                    assert_eq!(timeout(closed).await, Ok(()), "release: {release}");
                    assert_eq!(timeout(ready).await, Ok(()), "release: {release}");
                    assert_eq!(timeout(read).await, Ok(Some(1)));

                    let (stream, controller, _log) = bytes().await;
                    let reader = stream.get_reader();
                    let (ready, closed) = (reader.ready(), reader.closed());
                    controller.error(StreamError::Aborted);
                    let _stream = release_or_drop(reader, release, |reader| reader.release_lock());
                    assert_eq!(timeout(closed).await, Err(StreamError::Aborted));
                    assert_eq!(timeout(ready).await, Err(StreamError::Aborted));
                }
            });
        }

        #[test]
        fn a_byob_reader_waits_for_bytes_without_a_buffer() {
            run(|| async {
                let (stream, controller, log) = bytes().await;
                let reader = stream.get_byob_reader();
                let ready = support::spawn(reader.ready());
                let_tasks_run().await;
                assert_eq!(log.entries(), ["pull"]);
                assert!(controller.byob_request().is_none());

                controller.enqueue("ab").unwrap();
                assert_eq!(timeout(ready).await.unwrap(), Ok(()));
                let read = reader.read_owned(BytesMut::zeroed(4)).now_or_never();
                assert_eq!(read.unwrap().unwrap(), "ab");

                controller.close().unwrap();
                assert_eq!(timeout(reader.ready()).await, Ok(()));
            });
        }

        /// Drops the reader, or gets the stream back from it.
        fn release_or_drop<R, S>(reader: R, release: bool, get: impl FnOnce(R) -> S) -> Option<S> {
            release.then(|| get(reader))
        }

        /// In the standard its promise has been fulfilled by then.
        #[test]
        fn a_read_that_has_its_chunk_returns_it() {
            run(|| async {
                let (stream, controller, _log) = numbers().await;
                controller.enqueue(1).unwrap();
                controller.enqueue(2).unwrap();
                let reader = stream.get_reader();
                let read = reader.read();
                let reader = reader.release_lock().get_reader();
                let last = reader.read();
                drop(reader);
                assert_eq!(timeout(read).await, Ok(Some(1)));
                assert_eq!(timeout(last).await, Ok(Some(2)));

                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_byob_reader();
                let waited = reader.read_owned(BytesMut::zeroed(4));
                controller.enqueue("ab").unwrap();
                controller.enqueue("cd").unwrap();
                let queued = reader.read_owned(BytesMut::zeroed(4));
                drop(reader);
                let_tasks_run().await;
                assert_eq!(timeout(waited).await.unwrap(), "ab");
                assert_eq!(timeout(queued).await.unwrap(), "cd");
            });
        }

        /// The end was there before the release, so the read reports that.
        #[test]
        fn a_read_that_met_the_end_returns_it() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_reader();
                let read = reader.read();
                controller.close().unwrap();
                drop(reader);
                assert_eq!(timeout(read).await, Ok(None));

                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_reader();
                let read = reader.read();
                controller.error(StreamError::Aborted);
                drop(reader);
                assert_eq!(timeout(read).await, Err(StreamError::Aborted));

                let (stream, controller, _log) = numbers().await;
                let reader = stream.get_reader();
                let read = reader.read();
                controller.close().unwrap();
                drop(reader);
                assert_eq!(timeout(read).await, Ok(None));
            });
        }

        #[test]
        fn a_read_does_not_wait_for_its_lent_buffer() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_byob_reader();
                let owned = reader.read_owned(BytesMut::zeroed(2));
                let _request = controller.byob_request().unwrap();
                controller.close().unwrap();
                let _stream = reader.release_lock();
                assert_eq!(timeout(owned).await, Err(StreamError::ReaderReleased));
            });
        }

        #[test]
        fn a_read_with_a_lent_buffer_reports_the_error_before_the_release() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_byob_reader();
                let owned = reader.read_owned(BytesMut::zeroed(2));
                let _request = controller.byob_request().unwrap();
                controller.error(StreamError::Aborted);
                let _stream = reader.release_lock();
                assert_eq!(timeout(owned).await, Err(StreamError::Aborted));
            });
        }

        #[test]
        fn bytes_in_a_lent_buffer_go_to_the_next_reader() {
            run(|| async {
                let (stream, controller, _log) = bytes().await;
                let reader = stream.get_byob_reader();
                let owned = reader.read_owned(BytesMut::zeroed(2));
                let mut request = controller.byob_request().unwrap();
                controller.enqueue("cd").unwrap();
                let stream = reader.release_lock();
                assert_eq!(timeout(owned).await, Err(StreamError::ReaderReleased));

                request.copy_from_slice(b"ab");
                request.respond(2).unwrap();
                let reader = stream.get_reader();
                assert_eq!(timeout(reader.read()).await, Ok(Some("ab".into())));
                assert_eq!(timeout(reader.read()).await, Ok(Some("cd".into())));
            });
        }

        struct Stuck;

        impl<T: Send + 'static> WritableSink<T> for Stuck {
            async fn write(
                &mut self,
                _chunk: T,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                std::future::pending().await
            }
        }

        /// Reads three chunks, which closes the stream, and gives the last two back. A pipe then holds the
        /// second, which it has no room to write, while the first read still has the first. Drops both and
        /// returns the stream.
        async fn pipe_behind_a_read<T, K>(
            stream: ReadableStream<T, K>,
            read_goes_first: bool,
        ) -> ReadableStream<T, K>
        where
            T: Send + 'static,
            K: StreamTypeMarker,
        {
            let reader = stream.get_reader();
            let first = reader.read();
            let rest = [reader.read(), reader.read()];
            let_tasks_run().await;
            drop(rest);
            let mut stream = reader.release_lock();
            let mut destination = WritableStream::builder(Stuck)
                .strategy(CountQueuingStrategy::new(0))
                .spawn(support::spawn);
            let mut pipe = Box::pin(stream.pipe_to(&mut destination, None));
            for _ in 0..4 {
                assert!(poll_immediate(&mut pipe).await.is_none());
                let_tasks_run().await;
            }
            if read_goes_first {
                drop(first);
                let_tasks_run().await;
                drop(pipe);
            } else {
                drop(pipe);
                let_tasks_run().await;
                drop(first);
            }
            stream
        }

        #[test]
        fn a_chunk_that_a_pipe_gives_back_finds_its_place() {
            run(|| async {
                for read_goes_first in [true, false] {
                    let (stream, controller, _log) = numbers().await;
                    for chunk in 1..=3 {
                        controller.enqueue(chunk).unwrap();
                    }
                    controller.close().unwrap();
                    let reader = pipe_behind_a_read(stream, read_goes_first)
                        .await
                        .get_reader();
                    let mut left = Vec::new();
                    while let Some(chunk) = timeout(reader.read()).await.unwrap() {
                        left.push(chunk);
                    }
                    assert_eq!(left, [1, 2, 3], "read goes first: {read_goes_first}");

                    let (stream, controller, _log) = bytes().await;
                    for chunk in ["a", "b", "c"] {
                        controller.enqueue(chunk).unwrap();
                    }
                    controller.close().unwrap();
                    let reader = pipe_behind_a_read(stream, read_goes_first)
                        .await
                        .get_reader();
                    let mut left = Vec::new();
                    while let Some(chunk) = timeout(reader.read()).await.unwrap() {
                        left.extend_from_slice(&chunk);
                    }
                    assert_eq!(left, b"abc", "read goes first: {read_goes_first}");
                }
            });
        }
    }
}
