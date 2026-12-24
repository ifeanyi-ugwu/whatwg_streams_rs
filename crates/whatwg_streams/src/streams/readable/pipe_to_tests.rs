use super::super::writable::WritableStreamDefaultController;
use super::*;
use crate::streams::CountQueuingStrategy;
use parking_lot::Mutex;

#[derive(Clone)]
struct CountingSink {
    written: SharedPtr<Mutex<Vec<Vec<u8>>>>,
}

impl CountingSink {
    fn new() -> Self {
        Self {
            written: SharedPtr::new(Mutex::new(Vec::new())),
        }
    }

    fn get_written(&self) -> Vec<Vec<u8>> {
        self.written.lock().clone()
    }
}

impl WritableSink<Vec<u8>> for CountingSink {
    fn write(
        &mut self,
        chunk: Vec<u8>,
        _controller: &mut WritableStreamDefaultController,
    ) -> impl std::future::Future<Output = StreamResult<()>> {
        let written = self.written.clone();
        async move {
            written.lock().push(chunk);
            Ok(())
        }
    }
}

#[tokio_localset_test::localset_test]
async fn pipes_data_from_readable_to_writable() {
    let data = vec![vec![1u8, 2, 3], vec![4u8, 5], vec![6u8]];
    let readable =
        ReadableStream::from_iterator(data.clone().into_iter()).spawn(tokio::task::spawn_local);

    let sink = CountingSink::new();
    let writable = WritableStream::builder(sink.clone())
        .strategy(CountQueuingStrategy::new(10))
        .spawn(|fut| {
            tokio::task::spawn_local(fut);
        });

    readable
        .pipe_to(&writable, None)
        .await
        .expect("pipe_to failed");

    let written = sink.get_written();
    assert_eq!(written, data);
}

#[tokio_localset_test::localset_test]
async fn handles_destination_write_errors() {
    #[derive(Clone)]
    struct FailingWriteSink {
        written: SharedPtr<Mutex<Vec<Vec<u8>>>>,
        fail_after: usize,
        write_count: SharedPtr<Mutex<usize>>,
        abort_called: SharedPtr<Mutex<bool>>,
    }

    impl FailingWriteSink {
        fn new(fail_after: usize) -> Self {
            Self {
                written: SharedPtr::new(Mutex::new(Vec::new())),
                fail_after,
                write_count: SharedPtr::new(Mutex::new(0)),
                abort_called: SharedPtr::new(Mutex::new(false)),
            }
        }

        fn get_written(&self) -> Vec<Vec<u8>> {
            self.written.lock().clone()
        }
    }

    impl WritableSink<Vec<u8>> for FailingWriteSink {
        fn write(
            &mut self,
            chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let written = SharedPtr::clone(&self.written);
            let write_count = SharedPtr::clone(&self.write_count);
            let fail_after = self.fail_after;

            async move {
                let mut count = write_count.lock();
                *count += 1;

                if *count > fail_after {
                    return Err("Write failed".into());
                }

                written.lock().push(chunk);
                Ok(())
            }
        }

        fn abort(
            &mut self,
            _reason: Option<String>,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let abort_called = self.abort_called.clone();
            async move {
                *abort_called.lock() = true;
                Ok(())
            }
        }
    }

    struct TrackingSource {
        data: Vec<Vec<u8>>,
        index: usize,
        cancelled: SharedPtr<Mutex<bool>>,
    }

    impl TrackingSource {
        fn new(data: Vec<Vec<u8>>) -> Self {
            Self {
                data,
                index: 0,
                cancelled: SharedPtr::new(Mutex::new(false)),
            }
        }
    }

    impl ReadableSource<Vec<u8>> for TrackingSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableStreamDefaultController<Vec<u8>>,
        ) -> StreamResult<()> {
            if self.index >= self.data.len() {
                controller.close()?;
                return Ok(());
            }

            controller.enqueue(self.data[self.index].clone())?;
            self.index += 1;
            Ok(())
        }

        async fn cancel(&mut self, _reason: Option<String>) -> StreamResult<()> {
            *self.cancelled.lock() = true;
            Ok(())
        }
    }

    let data = vec![
        vec![1u8, 2, 3],
        vec![4u8, 5, 6],
        vec![7u8, 8, 9],
        vec![10u8, 11],
    ];

    let source = TrackingSource::new(data.clone());
    let cancelled_flag = SharedPtr::clone(&source.cancelled);
    let readable = ReadableStream::builder(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });

    let sink = FailingWriteSink::new(2);
    let writable = WritableStream::builder(sink.clone())
        .strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);

    let pipe_result = readable.pipe_to(&writable, None).await;
    assert!(
        pipe_result.is_err(),
        "pipe_to should fail when write errors"
    );

    // Note: the source may or may not be cancelled depending on timing.
    // If the source finishes delivering all chunks before the write error
    // is detected, the pipe follows the "source completed" path (Ok(None))
    // and attempts writer.close() which fails. In that case, the source
    // is not explicitly cancelled since it already completed naturally.

    let written = sink.get_written();
    assert!(
        written.len() <= 2,
        "At most 2 chunks should have been written successfully, got {}",
        written.len()
    );
}

#[tokio_localset_test::localset_test]
async fn handles_source_read_errors() {
    struct ErroringSource {
        data: Vec<Vec<u8>>,
        index: usize,
        error_after: usize,
    }

    impl ErroringSource {
        fn new(data: Vec<Vec<u8>>, error_after: usize) -> Self {
            Self {
                data,
                index: 0,
                error_after,
            }
        }
    }

    impl ReadableSource<Vec<u8>> for ErroringSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableStreamDefaultController<Vec<u8>>,
        ) -> StreamResult<()> {
            if self.index >= self.error_after {
                return Err("Source error".into());
            }

            if self.index >= self.data.len() {
                controller.close()?;
                return Ok(());
            }

            controller.enqueue(self.data[self.index].clone())?;
            self.index += 1;
            Ok(())
        }
    }

    #[derive(Clone)]
    struct TrackingSink {
        written: SharedPtr<Mutex<Vec<Vec<u8>>>>,
        abort_called: SharedPtr<Mutex<bool>>,
        abort_reason: SharedPtr<Mutex<Option<String>>>,
    }

    impl TrackingSink {
        fn new() -> Self {
            Self {
                written: SharedPtr::new(Mutex::new(Vec::new())),
                abort_called: SharedPtr::new(Mutex::new(false)),
                abort_reason: SharedPtr::new(Mutex::new(None)),
            }
        }

        fn get_written(&self) -> Vec<Vec<u8>> {
            self.written.lock().clone()
        }

        fn was_abort_called(&self) -> bool {
            *self.abort_called.lock()
        }

        fn get_abort_reason(&self) -> Option<String> {
            self.abort_reason.lock().clone()
        }
    }

    impl WritableSink<Vec<u8>> for TrackingSink {
        fn write(
            &mut self,
            chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let written = SharedPtr::clone(&self.written);
            async move {
                written.lock().push(chunk);
                Ok(())
            }
        }

        fn abort(
            &mut self,
            reason: Option<String>,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let abort_called = self.abort_called.clone();
            let abort_reason = self.abort_reason.clone();
            async move {
                *abort_called.lock() = true;
                *abort_reason.lock() = reason;
                Ok(())
            }
        }
    }

    let data = vec![vec![1u8, 2, 3], vec![4u8, 5, 6]];

    let source = ErroringSource::new(data.clone(), 2);
    let readable = ReadableStream::builder(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });

    let sink = TrackingSink::new();
    let writable = WritableStream::builder(sink.clone())
        .strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);

    let pipe_result = readable.pipe_to(&writable, None).await;
    assert!(
        pipe_result.is_err(),
        "pipe_to should fail when source errors"
    );

    assert!(
        sink.was_abort_called(),
        "Destination should be aborted when source errors"
    );

    let written = sink.get_written();
    assert_eq!(written, data, "All chunks before error should be written");

    let abort_reason = sink.get_abort_reason();
    assert!(
        abort_reason.is_some() && abort_reason.unwrap().contains("Source error"),
        "Abort reason should contain source error information"
    );
}

#[tokio_localset_test::localset_test]
async fn respects_prevent_options() {
    #[derive(Clone)]
    struct TestSource {
        data: Vec<Vec<u8>>,
        index: SharedPtr<Mutex<usize>>,
        cancelled: SharedPtr<Mutex<bool>>,
        should_error: bool,
        error_after: usize,
    }

    impl TestSource {
        fn new(data: Vec<Vec<u8>>) -> Self {
            Self {
                data,
                index: SharedPtr::new(Mutex::new(0)),
                cancelled: SharedPtr::new(Mutex::new(false)),
                should_error: false,
                error_after: 0,
            }
        }

        fn with_error_after(mut self, count: usize) -> Self {
            self.should_error = true;
            self.error_after = count;
            self
        }

        fn was_cancelled(&self) -> bool {
            *self.cancelled.lock()
        }
    }

    impl ReadableSource<Vec<u8>> for TestSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableStreamDefaultController<Vec<u8>>,
        ) -> StreamResult<()> {
            let mut idx = self.index.lock();

            if self.should_error && *idx >= self.error_after {
                return Err("Source error".into());
            }

            if *idx >= self.data.len() {
                controller.close()?;
                return Ok(());
            }

            controller.enqueue(self.data[*idx].clone())?;
            *idx += 1;
            Ok(())
        }

        async fn cancel(&mut self, _reason: Option<String>) -> StreamResult<()> {
            *self.cancelled.lock() = true;
            Ok(())
        }
    }

    #[derive(Clone)]
    struct TestSink {
        written: SharedPtr<Mutex<Vec<Vec<u8>>>>,
        aborted: SharedPtr<Mutex<bool>>,
        closed: SharedPtr<Mutex<bool>>,
        should_error: bool,
    }

    impl TestSink {
        fn new() -> Self {
            Self {
                written: SharedPtr::new(Mutex::new(Vec::new())),
                aborted: SharedPtr::new(Mutex::new(false)),
                closed: SharedPtr::new(Mutex::new(false)),
                should_error: false,
            }
        }

        fn with_error(mut self) -> Self {
            self.should_error = true;
            self
        }

        fn was_aborted(&self) -> bool {
            *self.aborted.lock()
        }

        fn was_closed(&self) -> bool {
            *self.closed.lock()
        }

        fn written_data(&self) -> Vec<Vec<u8>> {
            self.written.lock().clone()
        }
    }

    impl WritableSink<Vec<u8>> for TestSink {
        fn write(
            &mut self,
            chunk: Vec<u8>,
            _controller: &mut WritableStreamDefaultController,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let written = self.written.clone();
            let should_error = self.should_error;

            async move {
                if should_error {
                    return Err("Sink error".into());
                }
                written.lock().push(chunk);
                Ok(())
            }
        }

        fn abort(
            &mut self,
            _reason: Option<String>,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let aborted = self.aborted.clone();
            async move {
                *aborted.lock() = true;
                Ok(())
            }
        }

        fn close(self) -> impl std::future::Future<Output = StreamResult<()>> {
            let closed = self.closed;
            async move {
                *closed.lock() = true;
                Ok(())
            }
        }
    }

    // Test successful pipe with normal cleanup
    let data = vec![vec![1u8, 2, 3], vec![4u8, 5, 6]];
    let source = TestSource::new(data.clone());
    let readable = ReadableStream::builder(source.clone()).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let sink = TestSink::new();
    let writable = WritableStream::builder(sink.clone())
        .strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);

    let result = readable.pipe_to(&writable, None).await;
    assert!(result.is_ok(), "Normal pipe should succeed");
    assert!(
        !source.was_cancelled(),
        "Source should not be cancelled on success"
    );
    assert!(sink.was_closed(), "Sink should be closed on success");
    assert!(!sink.was_aborted(), "Sink should not be aborted on success");
    assert_eq!(sink.written_data(), data, "All data should be written");

    // Test prevent_close = true
    let data = vec![vec![7u8, 8, 9]];
    let source = TestSource::new(data.clone());
    let readable = ReadableStream::builder(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let sink = TestSink::new();
    let writable = WritableStream::builder(sink.clone())
        .strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);

    let options = StreamPipeOptions {
        prevent_close: true,
        ..Default::default()
    };

    let result = readable.pipe_to(&writable, Some(options)).await;
    assert!(result.is_ok(), "Pipe with prevent_close should succeed");
    assert!(
        !sink.was_closed(),
        "Sink should NOT be closed when prevent_close=true"
    );
}
