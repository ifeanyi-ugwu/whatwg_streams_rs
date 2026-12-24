use super::super::super::CountQueuingStrategy;
use super::*;
use std::sync::Mutex;

#[derive(Clone)]
struct CountingSink {
    write_count: SharedPtr<Mutex<usize>>,
}

impl CountingSink {
    fn new() -> Self {
        CountingSink {
            write_count: SharedPtr::new(Mutex::new(0)),
        }
    }

    fn get_count(&self) -> usize {
        *self.write_count.lock().unwrap()
    }
}

impl WritableSink<Vec<u8>> for CountingSink {
    fn write(
        &mut self,
        _chunk: Vec<u8>,
        _controller: &mut WritableStreamDefaultController,
    ) -> impl std::future::Future<Output = StreamResult<()>> {
        let count = SharedPtr::clone(&self.write_count);
        async move {
            let mut guard = count.lock().unwrap();
            *guard += 1;
            Ok(())
        }
    }
}

#[tokio_localset_test::localset_test]
async fn writes_chunks_to_underlying_sink() {
    let sink = CountingSink::new();
    let expected_writes = 2;
    let strategy = CountQueuingStrategy::new(2);

    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);
    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");

    writer
        .write(vec![1, 2, 3])
        .await
        .expect("first write failed");
    writer.write(vec![4, 5]).await.expect("second write failed");
    writer.close().await.expect("close failed");

    assert_eq!(sink.get_count(), expected_writes);
}

#[tokio_localset_test::localset_test]
async fn handles_basic_write_close_lifecycle() {
    #[derive(Clone)]
    struct TestSink {
        write_count: SharedPtr<Mutex<usize>>,
    }

    impl TestSink {
        fn new() -> Self {
            Self {
                write_count: SharedPtr::new(Mutex::new(0)),
            }
        }

        fn get_count(&self) -> usize {
            *self.write_count.lock().unwrap()
        }
    }

    impl WritableSink<Vec<u8>> for TestSink {
        fn write(
            &mut self,
            _chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let count = self.write_count.clone();
            async move {
                let mut guard = count.lock().unwrap();
                *guard += 1;
                Ok(())
            }
        }
    }

    let sink = TestSink::new();
    let strategy = CountQueuingStrategy::new(10);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);
    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");

    writer.write(vec![1]).await.expect("write failed");
    writer.write(vec![2]).await.expect("write failed");
    writer.close().await.expect("close failed");

    assert_eq!(sink.get_count(), 2);
}

#[tokio_localset_test::localset_test]
async fn handles_close_and_abort_operations() {
    #[derive(Clone)]
    struct TestSink {
        closed: SharedPtr<Mutex<bool>>,
        aborted: SharedPtr<Mutex<Option<String>>>,
    }

    impl TestSink {
        fn new() -> Self {
            Self {
                closed: SharedPtr::new(Mutex::new(false)),
                aborted: SharedPtr::new(Mutex::new(None)),
            }
        }

        fn abort_reason(&self) -> Option<String> {
            self.aborted.lock().unwrap().clone()
        }
    }

    impl WritableSink<Vec<u8>> for TestSink {
        fn write(
            &mut self,
            _chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            async { Ok(()) }
        }

        fn close(self) -> impl std::future::Future<Output = StreamResult<()>> {
            let closed = self.closed.clone();
            async move {
                *closed.lock().unwrap() = true;
                Ok(())
            }
        }

        fn abort(
            &mut self,
            reason: Option<String>,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let aborted = self.aborted.clone();
            async move {
                *aborted.lock().unwrap() = reason;
                Ok(())
            }
        }
    }

    let sink = TestSink::new();
    let strategy = CountQueuingStrategy::new(1);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");

    writer
        .abort(Some("test failure".to_string()))
        .await
        .expect("abort failed");

    assert_eq!(sink.abort_reason(), Some("test failure".to_string()));

    // Operations after abort should fail
    let write_result = writer.write(vec![1]).await;
    assert!(write_result.is_err(), "write after abort should fail");

    let close_result = writer.close().await;
    assert!(close_result.is_err(), "close after abort should fail");
}

#[tokio_localset_test::localset_test]
async fn enforces_writer_lock_exclusivity() {
    let sink = CountingSink::new();
    let strategy = CountQueuingStrategy::new(10);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let (_locked_stream, writer1) = stream.get_writer().expect("first get_writer failed");

    // Second writer acquisition should fail
    let second_writer_result = stream.get_writer();
    assert!(
        second_writer_result.is_err(),
        "second get_writer should fail when locked"
    );

    writer1.release_lock().expect("release_lock failed");

    // Now acquisition should succeed
    let (_locked_stream2, _writer2) = stream
        .get_writer()
        .expect("get_writer after release failed");
}

#[tokio_localset_test::localset_test]
async fn applies_backpressure_correctly() {
    struct SlowSink {
        calls: SharedPtr<Mutex<usize>>,
        unblock_notify: SharedPtr<tokio::sync::Notify>,
    }

    impl SlowSink {
        fn new() -> (Self, SharedPtr<tokio::sync::Notify>) {
            let notify = SharedPtr::new(tokio::sync::Notify::new());
            (
                Self {
                    calls: SharedPtr::new(Mutex::new(0)),
                    unblock_notify: notify.clone(),
                },
                notify,
            )
        }
    }

    impl WritableSink<Vec<u8>> for SlowSink {
        fn write(
            &mut self,
            _chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let calls_clone = self.calls.clone();
            let notify = self.unblock_notify.clone();

            async move {
                {
                    let mut guard = calls_clone.lock().unwrap();
                    *guard += 1;
                }
                notify.notified().await;
                Ok(())
            }
        }
    }

    let (sink, unblock_notify) = SlowSink::new();
    let strategy = CountQueuingStrategy::new(1);
    let stream = WritableStream::builder(sink)
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);
    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");
    let writer = SharedPtr::new(writer);

    // First write starts but blocks in sink.
    // With spec-correct inflight accounting, the in-flight write keeps
    // queue_total_size=1 (HWM=1), so backpressure is active immediately.
    let writer_clone = writer.clone();
    let write1 = tokio::task::spawn_local(async move { writer_clone.write(vec![1]).await });

    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    assert!(
        stream
            .backpressure
            .load(std::sync::atomic::Ordering::Acquire),
        "backpressure must be active while a write is in-flight (HWM=1)"
    );

    // Second write queues on top — backpressure remains active
    let writer_clone_2 = writer.clone();
    let write2 = tokio::task::spawn_local(async move { writer_clone_2.write(vec![2]).await });

    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    assert!(
        stream
            .backpressure
            .load(std::sync::atomic::Ordering::Acquire)
    );

    // Ready should be pending during backpressure
    let ready_fut = writer.ready();
    tokio::pin!(ready_fut);

    let waker = futures::task::noop_waker_ref();
    let mut cx = std::task::Context::from_waker(waker);
    assert!(matches!(
        ready_fut.as_mut().poll(&mut cx),
        std::task::Poll::Pending
    ));

    // Unblock writes
    unblock_notify.notify_one();
    write1
        .await
        .expect("write1 task failed")
        .expect("write1 failed");

    unblock_notify.notify_one();
    write2
        .await
        .expect("write2 task failed")
        .expect("write2 failed");

    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    assert!(
        !stream
            .backpressure
            .load(std::sync::atomic::Ordering::Acquire)
    );

    let ready_result = ready_fut.await;
    assert!(
        ready_result.is_ok(),
        "ready future should resolve after backpressure clears"
    );
}

#[derive(Clone, Default)]
struct DummySink;

impl WritableSink<Vec<u8>> for DummySink {
    fn write(
        &mut self,
        _chunk: Vec<u8>,
        _controller: &mut WritableStreamDefaultController,
    ) -> impl std::future::Future<Output = StreamResult<()>> {
        futures::future::ready(Ok(()))
    }
}

#[tokio_localset_test::localset_test]
async fn desired_size_returns_none_when_closed_or_errored() {
    // closed → Some(0)
    {
        let stream =
            WritableStream::builder(DummySink::default()).spawn(tokio::task::spawn_local);
        let (_locked, writer) = stream.get_writer().expect("get writer");
        writer.close().await.expect("close");
        assert_eq!(
            writer.desired_size(),
            Some(0),
            "desired_size must be Some(0) when closed (not None)"
        );
    }

    // errored → None
    {
        #[derive(Clone, Default)]
        struct AlwaysFailSink;
        impl WritableSink<u32> for AlwaysFailSink {
            fn write(
                &mut self,
                _chunk: u32,
                _controller: &mut WritableStreamDefaultController,
            ) -> impl std::future::Future<Output = StreamResult<()>> {
                async { Err(StreamError::from("write failed")) }
            }
        }
        let stream =
            WritableStream::builder(AlwaysFailSink::default()).spawn(tokio::task::spawn_local);
        let (_locked, writer) = stream.get_writer().expect("get writer");
        let _ = writer.write(1u32).await; // force errored state
        assert_eq!(
            writer.desired_size(),
            None,
            "desired_size must be None when errored"
        );
    }
}

#[tokio_localset_test::localset_test]
async fn propagates_sink_errors_to_stream() {
    #[derive(Clone)]
    struct FailingSink {
        error_flag: SharedPtr<Mutex<bool>>,
    }

    impl FailingSink {
        fn new() -> Self {
            Self {
                error_flag: SharedPtr::new(Mutex::new(false)),
            }
        }

        fn did_error(&self) -> bool {
            *self.error_flag.lock().unwrap()
        }
    }

    impl WritableSink<Vec<u8>> for FailingSink {
        fn write(
            &mut self,
            _chunk: Vec<u8>,
            _ctrl: &mut WritableStreamDefaultController,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let flag = self.error_flag.clone();
            async move {
                *flag.lock().unwrap() = true;
                Err("intentional write failure".into())
            }
        }
    }

    let sink = FailingSink::new();
    let strategy = CountQueuingStrategy::new(10);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");

    let write_result = writer.write(vec![1]).await;
    assert!(write_result.is_err(), "write should error on sink failure");
    assert!(sink.did_error(), "sink error flag should be set");

    assert!(stream.errored.load(std::sync::atomic::Ordering::Acquire));
    assert!(
        !stream
            .backpressure
            .load(std::sync::atomic::Ordering::Acquire)
    );

    let close_result = writer.close().await;
    assert!(
        close_result.is_err(),
        "close should error when stream errored"
    );

    let closed_future_result = writer.closed().await;
    assert!(
        closed_future_result.is_err(),
        "closed future should reject on error"
    );
}

#[tokio_localset_test::localset_test]
async fn writer_enqueue_when_ready_respects_backpressure() {
    let sink = CountingSink::new();
    let strategy = CountQueuingStrategy::new(2);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);
    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");

    writer
        .enqueue_when_ready(vec![1, 2, 3])
        .await
        .expect("enqueue_when_ready failed");
    writer
        .enqueue_when_ready(vec![4, 5, 6])
        .await
        .expect("enqueue_when_ready failed");

    writer.close().await.expect("close failed");

    assert_eq!(sink.get_count(), 2);
}

#[tokio_localset_test::localset_test]
async fn handles_multiple_close_calls_idempotently() {
    let stream = WritableStream::builder(DummySink)
        .strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);
    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");

    // Per spec: first close() succeeds; subsequent close() calls on an already-closed
    // or closing stream must reject (WPT close.any.js tests 24 and 25).
    writer.close().await.expect("first close failed");
    assert!(
        writer.close().await.is_err(),
        "second close() must reject after stream is closed"
    );
    assert!(
        writer.close().await.is_err(),
        "third close() must reject after stream is closed"
    );

    let closed_res = writer.closed().await;
    assert!(
        closed_res.is_ok(),
        "closed future should resolve after close"
    );
}

#[tokio_localset_test::localset_test]
async fn rejects_operations_after_close() {
    let stream = WritableStream::builder(DummySink)
        .strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);
    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");

    writer.close().await.expect("close failed");

    let write_err = writer.write(vec![1]).await;
    assert!(write_err.is_err(), "write after close must fail");
}

#[tokio_localset_test::localset_test]
async fn ready_future_resolves_when_no_backpressure() {
    #[derive(Clone)]
    struct BlockSink {
        notify: SharedPtr<tokio::sync::Notify>,
        write_calls: SharedPtr<Mutex<usize>>,
    }

    impl BlockSink {
        fn new() -> (Self, SharedPtr<tokio::sync::Notify>) {
            let notify = SharedPtr::new(tokio::sync::Notify::new());
            (
                Self {
                    notify: notify.clone(),
                    write_calls: SharedPtr::new(Mutex::new(0)),
                },
                notify,
            )
        }
    }

    impl WritableSink<Vec<u8>> for BlockSink {
        fn write(
            &mut self,
            _chunk: Vec<u8>,
            _ctrl: &mut WritableStreamDefaultController,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let notify = self.notify.clone();
            let count_clone = self.write_calls.clone();
            async move {
                *count_clone.lock().unwrap() += 1;
                notify.notified().await;
                Ok(())
            }
        }
    }

    let (sink, notify) = BlockSink::new();
    let strategy = CountQueuingStrategy::new(1usize);
    let stream = WritableStream::builder(sink)
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);
    let (_locked_stream, writer) = stream.get_writer().expect("failed to get writer");
    let writer = SharedPtr::new(writer);

    // Start first write
    let writer_clone = writer.clone();
    let write1 = tokio::task::spawn_local(async move { writer_clone.write(vec![1]).await });
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    // Queue more writes to trigger backpressure
    let writer_clone = writer.clone();
    let write2 = tokio::task::spawn_local(async move { writer_clone.write(vec![2]).await });
    let writer_clone = writer.clone();
    let write3 = tokio::task::spawn_local(async move { writer_clone.write(vec![3]).await });
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    // Ready should be pending during backpressure
    let mut ready = writer.ready();
    use futures::task::{Context, Poll};
    use std::pin::Pin;
    let waker = futures::task::noop_waker_ref();
    let mut cx = Context::from_waker(waker);
    let mut pinned = Pin::new(&mut ready);
    assert!(matches!(pinned.as_mut().poll(&mut cx), Poll::Pending));

    // Unblock writes
    notify.notify_waiters();
    write1
        .await
        .expect("write1 task failed")
        .expect("write1 failed");

    notify.notify_waiters();
    write2
        .await
        .expect("write2 task failed")
        .expect("write2 failed");

    notify.notify_waiters();
    write3
        .await
        .expect("write3 task failed")
        .expect("write3 failed");

    let ready_res = ready.await;
    assert!(
        ready_res.is_ok(),
        "ready future must resolve after backpressure clears"
    );
}
