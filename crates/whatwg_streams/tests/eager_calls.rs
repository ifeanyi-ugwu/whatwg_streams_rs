//! A call takes effect when it is made, and its future only reports the outcome.

mod support;

use std::sync::{Arc, Mutex};
use support::{run, timeout};
use tokio::sync::Semaphore;
use whatwg_streams::{
    StreamError, StreamResult, TryEnqueueError, WritableSink, WritableStream,
    WritableStreamDefaultController,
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
}
