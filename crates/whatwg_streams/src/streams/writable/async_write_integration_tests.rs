use super::*;
use crate::streams::QueuingStrategy;
use futures::io::AsyncWriteExt;
use std::io::ErrorKind;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone)]
struct BytesSink {
    id: String,
    received_data: SharedPtr<Mutex<Vec<u8>>>,
    write_delay: Option<Duration>,
    fail_on_write: Option<usize>,
    fail_on_close: bool,
    operation_log: SharedPtr<Mutex<Vec<String>>>,
}

impl BytesSink {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            received_data: SharedPtr::new(Mutex::new(Vec::new())),
            write_delay: None,
            fail_on_write: None,
            fail_on_close: false,
            operation_log: SharedPtr::new(Mutex::new(Vec::new())),
        }
    }

    fn with_write_delay(mut self, delay: Duration) -> Self {
        self.write_delay = Some(delay);
        self
    }

    fn with_write_failure(mut self, fail_on_nth: usize) -> Self {
        self.fail_on_write = Some(fail_on_nth);
        self
    }

    fn get_received_data(&self) -> Vec<u8> {
        self.received_data.lock().unwrap().clone()
    }

    fn get_received_string(&self) -> String {
        String::from_utf8_lossy(&self.get_received_data()).to_string()
    }

    fn log_operation(&self, op: &str) {
        self.operation_log
            .lock()
            .unwrap()
            .push(format!("{}: {}", self.id, op));
    }
}

impl WritableSink<Vec<u8>> for BytesSink {
    async fn start(
        &mut self,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.log_operation("start called");
        Ok(())
    }

    async fn write(
        &mut self,
        chunk: Vec<u8>,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.log_operation(&format!("write called with {} bytes", chunk.len()));

        if let Some(delay) = self.write_delay {
            tokio::time::sleep(delay).await;
        }

        let current_writes = self
            .operation_log
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.contains("write called"))
            .count();

        if self
            .fail_on_write
            .is_some_and(|fail_on| current_writes > fail_on)
        {
            self.log_operation("write failed");
            return Err(format!("Intentional write failure on write {}", current_writes).into());
        }

        self.received_data.lock().unwrap().extend_from_slice(&chunk);
        self.log_operation(&format!("write completed: {} bytes", chunk.len()));
        Ok(())
    }

    async fn close(self) -> StreamResult<()> {
        self.log_operation("close called");
        if self.fail_on_close {
            self.log_operation("close failed");
            return Err("Intentional close failure".into());
        }
        self.log_operation("close completed");
        Ok(())
    }

    async fn abort(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        let reason_str = reason.map_or("no reason".to_string(), |reason| reason.to_string());
        self.log_operation(&format!("abort called with reason: {}", reason_str));
        self.log_operation("abort completed");
        Ok(())
    }
}

struct TestQueuingStrategy {
    high_water_mark: usize,
}

impl TestQueuingStrategy {
    fn new(high_water_mark: usize) -> Self {
        Self { high_water_mark }
    }
}

impl<T> QueuingStrategy<T> for TestQueuingStrategy {
    fn size(&self, _chunk: &T) -> usize {
        1
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}

#[tokio_localset_test::localset_test]
async fn writes_bytes_through_async_write_interface() {
    let sink = BytesSink::new("basic");
    let strategy = TestQueuingStrategy::new(5);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let data1 = b"Hello, ";
    let data2 = b"World!";

    stream.write_all(data1).await.unwrap();
    stream.write_all(data2).await.unwrap();
    AsyncWriteExt::flush(&mut stream).await.unwrap();

    let received = sink.get_received_string();
    assert_eq!(received, "Hello, World!");

    stream.close().await.unwrap();
}

#[tokio_localset_test::localset_test]
async fn handles_empty_writes_correctly() {
    let sink = BytesSink::new("empty");
    let strategy = TestQueuingStrategy::new(5);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let result = stream.write(&[]).await.unwrap();
    assert_eq!(result, 0, "empty write should return 0");

    stream.write_all(b"test").await.unwrap();
    stream.close().await.unwrap();

    let received = sink.get_received_string();
    assert_eq!(received, "test");
}

#[tokio_localset_test::localset_test]
async fn handles_large_data_writes() {
    let sink = BytesSink::new("large");
    let strategy = TestQueuingStrategy::new(10);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let large_data = vec![b'X'; 10000];
    stream.write_all(&large_data).await.unwrap();
    AsyncWriteExt::flush(&mut stream).await.unwrap();

    let received = sink.get_received_data();
    assert_eq!(received.len(), 10000);
    assert!(received.iter().all(|&b| b == b'X'));

    stream.close().await.unwrap();
}

#[tokio_localset_test::localset_test]
async fn processes_multiple_small_writes() {
    let sink = BytesSink::new("multi");
    let strategy = TestQueuingStrategy::new(5);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    for i in 0..10 {
        let data = format!("{}", i);
        stream.write_all(data.as_bytes()).await.unwrap();
    }
    AsyncWriteExt::flush(&mut stream).await.unwrap();

    let received = sink.get_received_string();
    assert_eq!(received, "0123456789");

    stream.close().await.unwrap();
}

#[tokio_localset_test::localset_test]
async fn propagates_write_errors_correctly() {
    let sink = BytesSink::new("error").with_write_failure(2);
    let strategy = TestQueuingStrategy::new(5);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    stream.write_all(b"write1").await.unwrap();
    stream.write_all(b"write2").await.unwrap();

    stream.write_all(b"write3").await.unwrap();
    let result = AsyncWriteExt::flush(&mut stream).await;
    assert!(
        result.is_err(),
        "flush should report the failed third write"
    );

    let result = stream.write_all(b"write4").await;
    assert!(result.is_err(), "subsequent writes should also fail");

    let received = sink.get_received_string();
    assert_eq!(received, "write1write2");
}

#[tokio_localset_test::localset_test]
async fn rejects_writes_after_close() {
    let sink = BytesSink::new("closed");
    let strategy = TestQueuingStrategy::new(5);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    stream.write_all(b"before_close").await.unwrap();
    stream.close().await.unwrap();

    let result = stream.write_all(b"after_close").await;
    assert!(result.is_err(), "write after close should fail");

    if let Err(e) = result {
        assert_eq!(e.kind(), ErrorKind::BrokenPipe);
    }

    let received = sink.get_received_string();
    assert_eq!(received, "before_close");
}

#[tokio_localset_test::localset_test]
async fn applies_backpressure_correctly() {
    let sink = BytesSink::new("backpressure").with_write_delay(Duration::from_millis(50));
    let strategy = TestQueuingStrategy::new(2);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let start = std::time::Instant::now();

    for i in 0..5 {
        let data = format!("chunk{}", i);
        stream.write_all(data.as_bytes()).await.unwrap();
    }

    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100),
        "should take time due to backpressure"
    );

    stream.close().await.unwrap();

    let received = sink.get_received_string();
    assert_eq!(received, "chunk0chunk1chunk2chunk3chunk4");
}

#[tokio_localset_test::localset_test]
async fn handles_partial_writes() {
    let sink = BytesSink::new("partial");
    let strategy = TestQueuingStrategy::new(5);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let data = b"Hello, World!";

    let mut written = 0;
    while written < data.len() {
        let chunk_size = std::cmp::min(5, data.len() - written);
        let n = stream
            .write(&data[written..written + chunk_size])
            .await
            .unwrap();
        written += n;
        assert!(n > 0, "should make progress on each write");
    }

    AsyncWriteExt::flush(&mut stream).await.unwrap();
    stream.close().await.unwrap();

    let received = sink.get_received_string();
    assert_eq!(received, "Hello, World!");
}

#[tokio_localset_test::localset_test]
async fn produces_appropriate_io_error_kinds() {
    // Test closed stream error
    {
        let sink = BytesSink::new("closed_error");
        let strategy = TestQueuingStrategy::new(5);
        let mut stream = WritableStream::builder(sink.clone())
            .strategy(strategy)
            .spawn(tokio::task::spawn_local);
        stream.close().await.unwrap();

        let result = stream.write_all(b"data").await;
        assert!(result.is_err());
        if let Err(e) = result {
            assert_eq!(e.kind(), ErrorKind::BrokenPipe);
        }
    }

    // Test error state
    {
        let sink = BytesSink::new("error_state").with_write_failure(0);
        let strategy = TestQueuingStrategy::new(5);
        let mut stream = WritableStream::builder(sink.clone())
            .strategy(strategy)
            .spawn(tokio::task::spawn_local);

        let _ = stream.write_all(b"data").await;
        let _ = AsyncWriteExt::flush(&mut stream).await;

        let result = stream.write_all(b"more_data").await;
        assert!(result.is_err());
        if let Err(e) = result {
            assert_eq!(e.kind(), ErrorKind::Other);
        }
    }
}

#[tokio_localset_test::localset_test]
async fn handles_binary_data_correctly() {
    let sink = BytesSink::new("binary");
    let strategy = TestQueuingStrategy::new(5);
    let mut stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let binary_data = vec![0u8, 1, 255, 128, 0, 42, 255];
    stream.write_all(&binary_data).await.unwrap();
    stream.close().await.unwrap();

    let received = sink.get_received_data();
    assert_eq!(received, binary_data);
}
