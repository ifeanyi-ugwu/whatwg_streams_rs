use super::*;
use crate::streams::QueuingStrategy;
use futures::{SinkExt, StreamExt, stream};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone)]
struct TestSink {
    id: String,
    received_items: SharedPtr<Mutex<Vec<String>>>,
    write_delay: Option<Duration>,
    fail_on_write: Option<usize>,
    fail_on_close: bool,
    operation_log: SharedPtr<Mutex<Vec<String>>>,
}

impl TestSink {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            received_items: SharedPtr::new(Mutex::new(Vec::new())),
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

    fn with_close_failure(mut self) -> Self {
        self.fail_on_close = true;
        self
    }

    fn get_received_items(&self) -> Vec<String> {
        self.received_items.lock().unwrap().clone()
    }

    fn get_operation_log(&self) -> Vec<String> {
        self.operation_log.lock().unwrap().clone()
    }

    fn log_operation(&self, op: &str) {
        self.operation_log
            .lock()
            .unwrap()
            .push(format!("{}: {}", self.id, op));
    }
}

impl WritableSink<String> for TestSink {
    async fn start(
        &mut self,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.log_operation("start called");
        Ok(())
    }

    async fn write(
        &mut self,
        chunk: String,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.log_operation(&format!("write called with: {}", chunk));

        if let Some(delay) = self.write_delay {
            tokio::time::sleep(delay).await;
        }

        let current_count = self.received_items.lock().unwrap().len();
        if let Some(fail_on) = self.fail_on_write {
            if current_count >= fail_on {
                self.log_operation(&format!("write failed on item {}", current_count + 1));
                return Err(
                    format!("Intentional write failure on item {}", current_count + 1).into(),
                );
            }
        }

        self.received_items.lock().unwrap().push(chunk.clone());
        self.log_operation(&format!("write completed: {}", chunk));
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

    async fn abort(&mut self, reason: Option<String>) -> StreamResult<()> {
        let reason_str = reason.as_deref().unwrap_or("no reason");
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

impl QueuingStrategy<String> for TestQueuingStrategy {
    fn size(&self, _chunk: &String) -> usize {
        1
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}

#[tokio_localset_test::localset_test]
async fn processes_sink_operations_in_order() {
    let sink = TestSink::new("basic");
    let strategy = TestQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    assert!(
        sink_handle
            .poll_ready_unpin(&mut std::task::Context::from_waker(
                &futures::task::noop_waker()
            ))
            .is_ready()
    );

    sink_handle.start_send_unpin("item1".to_string()).unwrap();
    sink_handle.start_send_unpin("item2".to_string()).unwrap();
    sink_handle.start_send_unpin("item3".to_string()).unwrap();

    sink_handle.flush().await.unwrap();

    let received = sink.get_received_items();
    assert_eq!(received, vec!["item1", "item2", "item3"]);

    sink_handle.close().await.unwrap();

    let log = sink.get_operation_log();
    assert!(log.contains(&"basic: start called".to_string()));
    assert!(log.contains(&"basic: write completed: item1".to_string()));
    assert!(log.contains(&"basic: close completed".to_string()));
}

#[tokio_localset_test::localset_test]
async fn handles_backpressure_with_small_buffer() {
    let sink = TestSink::new("backpressure").with_write_delay(Duration::from_millis(10));
    let strategy = TestQueuingStrategy::new(2);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    sink_handle.start_send_unpin("item1".to_string()).unwrap();
    sink_handle.start_send_unpin("item2".to_string()).unwrap();

    let start = std::time::Instant::now();
    sink_handle.send("item3".to_string()).await.unwrap();

    assert!(start.elapsed() >= Duration::from_millis(10));
    sink_handle.close().await.unwrap();

    let received = sink.get_received_items();
    assert_eq!(received, vec!["item1", "item2", "item3"]);
}

#[tokio_localset_test::localset_test]
async fn handles_write_failures_appropriately() {
    let sink = TestSink::new("write_fail").with_write_failure(2);
    let strategy = TestQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    sink_handle.send("item1".to_string()).await.unwrap();
    sink_handle.send("item2".to_string()).await.unwrap();

    let result = sink_handle.send("item3".to_string()).await;
    assert!(result.is_err(), "third write should fail");

    let ready_result = sink_handle.poll_ready_unpin(&mut std::task::Context::from_waker(
        &futures::task::noop_waker(),
    ));
    match ready_result {
        std::task::Poll::Ready(Err(_)) => {}
        other => panic!("Expected error state after write failure, got: {:?}", other),
    }

    let received = sink.get_received_items();
    assert_eq!(received, vec!["item1", "item2"]);
}

#[tokio_localset_test::localset_test]
async fn handles_close_failures() {
    let sink = TestSink::new("close_fail").with_close_failure();
    let strategy = TestQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    sink_handle.send("item1".to_string()).await.unwrap();
    sink_handle.send("item2".to_string()).await.unwrap();

    let close_result = sink_handle.close().await;
    assert!(close_result.is_err(), "close should fail");

    let received = sink.get_received_items();
    assert_eq!(received, vec!["item1", "item2"]);
}

#[tokio_localset_test::localset_test]
async fn rejects_operations_after_close() {
    let sink = TestSink::new("after_close");
    let strategy = TestQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    sink_handle.send("item1".to_string()).await.unwrap();
    sink_handle.close().await.unwrap();

    let send_result = sink_handle.send("item2".to_string()).await;
    assert!(send_result.is_err(), "send after close should fail");

    let received = sink.get_received_items();
    assert_eq!(received, vec!["item1"]);
}

#[tokio_localset_test::localset_test]
async fn handles_abort_with_reason() {
    let sink = TestSink::new("abort_test");
    let strategy = TestQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let (_locked_stream, writer) = stream.get_writer().unwrap();

    writer.write("item1".to_string()).await.unwrap();
    writer.write("item2".to_string()).await.unwrap();

    writer
        .abort(Some("Test abort reason".to_string()))
        .await
        .unwrap();

    let log = sink.get_operation_log();
    assert!(
        log.iter()
            .any(|entry| entry.contains("abort called with reason: Test abort reason"))
    );
    assert!(log.iter().any(|entry| entry.contains("abort completed")));

    let received = sink.get_received_items();
    assert_eq!(received, vec!["item1", "item2"]);
}

#[tokio_localset_test::localset_test]
async fn handles_multiple_close_calls_idempotently() {
    let sink = TestSink::new("multi_close");
    let strategy = TestQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    sink_handle.send("item1".to_string()).await.unwrap();

    // Per spec: first close() succeeds; subsequent ones reject (WPT close.any.js tests 24/25)
    sink_handle.close().await.unwrap();
    assert!(
        sink_handle.close().await.is_err(),
        "second close() must reject"
    );
    assert!(
        sink_handle.close().await.is_err(),
        "third close() must reject"
    );

    let log = sink.get_operation_log();
    let close_count = log
        .iter()
        .filter(|entry| entry.contains("close called"))
        .count();
    assert_eq!(close_count, 1, "should only see one close operation");
}

#[tokio_localset_test::localset_test]
async fn flush_waits_for_all_pending_writes() {
    let sink = TestSink::new("flush_test").with_write_delay(Duration::from_millis(50));
    let strategy = TestQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    sink_handle.start_send_unpin("item1".to_string()).unwrap();
    sink_handle.start_send_unpin("item2".to_string()).unwrap();
    sink_handle.start_send_unpin("item3".to_string()).unwrap();

    let start = std::time::Instant::now();
    sink_handle.flush().await.unwrap();
    let elapsed = start.elapsed();

    assert!(
        elapsed >= Duration::from_millis(30),
        "flush should wait for writes to complete"
    );

    let received_after_flush = sink.get_received_items();
    assert_eq!(received_after_flush, vec!["item1", "item2", "item3"]);

    sink_handle.close().await.unwrap();
}

#[tokio_localset_test::localset_test]
async fn integrates_with_futures_stream() {
    let sink = TestSink::new("stream_integration");
    let strategy = TestQueuingStrategy::new(3);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    let mut items = stream::iter(vec!["a", "b", "c", "d", "e"])
        .map(|s| Ok::<String, StreamError>(s.to_string()));

    sink_handle.send_all(&mut items).await.unwrap();

    let received = sink.get_received_items();
    assert_eq!(received, vec!["a", "b", "c", "d", "e"]);
}

#[tokio_localset_test::localset_test]
async fn handles_timeout_scenarios() {
    use tokio::time::timeout;

    let sink = TestSink::new("timeout_test").with_write_delay(Duration::from_millis(50));
    let strategy = TestQueuingStrategy::new(1);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let mut sink_handle = stream;

    let result = timeout(
        Duration::from_millis(10),
        sink_handle.send("slow_item".to_string()),
    )
    .await;
    assert!(result.is_err(), "operation should timeout");

    let _ = sink_handle.close().await;

    let received = sink.get_received_items();
    assert_eq!(
        received,
        vec!["slow_item"],
        "item should eventually be received"
    );
}

#[tokio_localset_test::localset_test]
async fn handles_concurrent_operations() {
    use tokio::sync::Mutex;

    let sink = TestSink::new("concurrent");
    let strategy = TestQueuingStrategy::new(10);
    let stream = WritableStream::builder(sink.clone())
        .strategy(strategy)
        .spawn(tokio::task::spawn_local);

    let sink_handle = SharedPtr::new(Mutex::new(stream));
    let item_count = 100;
    let mut send_futures = Vec::new();

    for i in 0..item_count {
        let sink_clone = SharedPtr::clone(&sink_handle);
        let item = format!("item_{}", i);
        send_futures.push(tokio::task::spawn_local(async move {
            let mut sink = sink_clone.lock().await;
            sink.send(item).await
        }));
    }

    let results = futures::future::join_all(send_futures).await;
    for r in results {
        r.unwrap().unwrap();
    }

    sink_handle.lock().await.close().await.unwrap();

    let received = sink.get_received_items();
    assert_eq!(received.len(), item_count);

    for i in 0..item_count {
        let expected = format!("item_{}", i);
        assert!(received.contains(&expected), "Missing item: {}", expected);
    }
}
