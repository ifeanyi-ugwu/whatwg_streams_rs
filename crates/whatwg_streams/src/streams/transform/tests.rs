use super::*;
use futures::future;
use std::time::Duration;
use tokio::time::timeout;

// Test transformer that converts strings to uppercase
pub struct UppercaseTransformer;

impl Transformer<String, String> for UppercaseTransformer {
    fn transform(
        &mut self,
        chunk: String,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> impl Future<Output = StreamResult<()>> {
        let result = controller.enqueue(chunk.to_uppercase());
        future::ready(result)
    }
}

// Test transformer that multiplies numbers by 2
pub struct DoubleTransformer;

impl Transformer<i32, i32> for DoubleTransformer {
    fn transform(
        &mut self,
        chunk: i32,
        controller: &mut TransformStreamDefaultController<i32>,
    ) -> impl Future<Output = StreamResult<()>> {
        let result = controller.enqueue(chunk * 2);
        future::ready(result)
    }
}

// Test transformer that filters out even numbers and passes odd ones
pub struct OddFilterTransformer;

impl Transformer<i32, i32> for OddFilterTransformer {
    fn transform(
        &mut self,
        chunk: i32,
        controller: &mut TransformStreamDefaultController<i32>,
    ) -> impl Future<Output = StreamResult<()>> {
        let result = if chunk % 2 != 0 {
            controller.enqueue(chunk)
        } else {
            Ok(()) // Filter out even numbers
        };
        future::ready(result)
    }
}

// Test transformer that errors on specific input
pub struct ErrorOnThreeTransformer;

impl Transformer<i32, i32> for ErrorOnThreeTransformer {
    fn transform(
        &mut self,
        chunk: i32,
        controller: &mut TransformStreamDefaultController<i32>,
    ) -> impl Future<Output = StreamResult<()>> {
        if chunk == 3 {
            future::ready(Err("Cannot process 3".into()))
        } else {
            let result = controller.enqueue(chunk);
            future::ready(result)
        }
    }
}

#[tokio_localset_test::localset_test]
async fn test_basic_transform() {
    let transformer = UppercaseTransformer;
    let transform_stream = TransformStream::builder(transformer)
        .readable_strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);
    let (readable, writable) = transform_stream.split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();

    // Write some data
    writer.write("hello".to_string()).await.unwrap();
    writer.write("world".to_string()).await.unwrap();
    writer.close().await.unwrap();

    // Read the transformed data
    let result1 = timeout(Duration::from_secs(1), reader.read())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result1, Some("HELLO".to_string()));

    let result2 = timeout(Duration::from_secs(1), reader.read())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result2, Some("WORLD".to_string()));

    let result3 = timeout(Duration::from_secs(1), reader.read())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result3, None); // Stream closed
}

#[tokio_localset_test::localset_test]
async fn test_numeric_transform() {
    let transformer = DoubleTransformer;
    let transform_stream = TransformStream::builder(transformer)
        .readable_strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);
    let (readable, writable) = transform_stream.split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();

    // Write numbers
    writer.write(5).await.unwrap();
    writer.write(10).await.unwrap();
    writer.write(-3).await.unwrap();
    writer.close().await.unwrap();

    // Read doubled numbers
    assert_eq!(reader.read().await.unwrap(), Some(10));
    assert_eq!(reader.read().await.unwrap(), Some(20));
    assert_eq!(reader.read().await.unwrap(), Some(-6));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn test_filtering_transform() {
    let transformer = OddFilterTransformer;
    let transform_stream = TransformStream::builder(transformer)
        .readable_strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);
    let (readable, writable) = transform_stream.split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();

    // Write mix of odd and even numbers
    writer.write(1).await.unwrap(); // odd - should pass
    writer.write(2).await.unwrap(); // even - should be filtered
    writer.write(3).await.unwrap(); // odd - should pass  
    writer.write(4).await.unwrap(); // even - should be filtered
    writer.write(5).await.unwrap(); // odd - should pass
    writer.close().await.unwrap();

    // Should only get odd numbers
    assert_eq!(reader.read().await.unwrap(), Some(1));
    assert_eq!(reader.read().await.unwrap(), Some(3));
    assert_eq!(reader.read().await.unwrap(), Some(5));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn test_transform_error_handling() {
    let transformer = ErrorOnThreeTransformer;
    let transform_stream = TransformStream::builder(transformer)
        .readable_strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);
    let (readable, writable) = transform_stream.split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();

    // Write data that will cause an error
    writer.write(1).await.unwrap();
    writer.write(2).await.unwrap();

    // This should work fine
    assert_eq!(reader.read().await.unwrap(), Some(1));
    assert_eq!(reader.read().await.unwrap(), Some(2));

    // This write should fail
    let write_result = writer.write(3).await;
    assert!(write_result.is_err());

    // Reading should now error too since transform errored
    let read_result = reader.read().await;
    assert!(read_result.is_err());
}

#[tokio_localset_test::localset_test]
async fn test_empty_stream() {
    let transformer = UppercaseTransformer;
    let transform_stream = TransformStream::builder(transformer).spawn(tokio::task::spawn_local);
    let (readable, writable) = transform_stream.split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();

    // Close immediately without writing
    writer.close().await.unwrap();

    // Should get None immediately
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn test_multiple_writes_before_read() {
    let transformer = DoubleTransformer;
    let transform_stream = TransformStream::builder(transformer)
        .readable_strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);
    let (readable, writable) = transform_stream.split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();

    // Write multiple items before reading any
    writer.write(1).await.unwrap();
    writer.write(2).await.unwrap();
    writer.write(3).await.unwrap();
    writer.close().await.unwrap();

    // All should be available to read
    assert_eq!(reader.read().await.unwrap(), Some(2));
    assert_eq!(reader.read().await.unwrap(), Some(4));
    assert_eq!(reader.read().await.unwrap(), Some(6));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn test_abort_stream() {
    let transformer = UppercaseTransformer;
    let transform_stream = TransformStream::builder(transformer)
        .readable_strategy(CountQueuingStrategy::new(1)) // buffer to await write before read
        .spawn(tokio::task::spawn_local);
    let (readable, writable) = transform_stream.split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();

    writer.write("hello".to_string()).await.unwrap();

    // Read one item
    assert_eq!(reader.read().await.unwrap(), Some("HELLO".to_string()));

    // Per spec: abort() resolves with Ok — it's the readable that errors, not the abort call.
    let abort_result = writer.abort(Some("Test abort".into())).await;
    assert!(abort_result.is_ok(), "abort() must resolve per spec");

    // Subsequent reads should fail
    let read_result = reader.read().await;
    assert!(read_result.is_err());
}

#[tokio_localset_test::localset_test]
async fn test_identity_transform_default() {
    let transform_stream = TransformStream::builder(IdentityTransformer::new())
        .readable_strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);
    let (readable, writable) = transform_stream.split();
    let writer = writable.get_writer();
    let reader = readable.get_reader();

    let numbers = [1, 2, 3, 4, 5];

    for &num in numbers.iter() {
        writer.write(num).await.unwrap();
    }
    writer.close().await.unwrap();

    for &num in numbers.iter() {
        let result = timeout(Duration::from_secs(1), reader.read())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result, Some(num));
    }

    let result_none = timeout(Duration::from_secs(1), reader.read())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result_none, None);
}

/// An `enqueue()` that measured a full queue can be overtaken by the reads that empty it and the
/// `pull()` that follows. If it then applied backpressure, no further `pull()` would come.
#[test]
fn a_late_enqueue_does_not_undo_a_newer_pull() {
    let backpressure = Backpressure::new(1);
    let measured = backpressure.release(Some(1)).unwrap();
    backpressure.apply(measured);
    let newer = backpressure.release(Some(1)).unwrap();
    backpressure.apply(measured);
    assert_eq!(backpressure.round(), newer);
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_after_the_transform_task_is_gone_keeps_its_reason() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct Discard;
            impl WritableSink<u32> for Discard {
                async fn write(
                    &mut self,
                    _chunk: u32,
                    _controller: &mut WritableStreamDefaultController,
                ) -> StreamResult<()> {
                    Ok(())
                }
            }

            let writable = WritableStream::builder(Discard).spawn(tokio::task::spawn_local);
            let shared = SharedPtr::new(Shared {
                backpressure: Backpressure::new(1),
                writable_controller: writable.controller().clone(),
                writable_error: std::sync::Mutex::new(None),
                finished: std::sync::Mutex::new(None),
                writable_task_ended: AtomicBool::new(false),
                enqueue_refused: Default::default(),
                writable_gone_waker: futures::task::AtomicWaker::new(),
            });
            let (cancel_tx, _) = unbounded();
            let mut source =
                TransformReadableSource::<u32>::new(cancel_tx, shared, OwnController::default());
            let reason = StreamError::other(std::io::Error::other("no space left"));

            assert_eq!(source.cancel(Some(reason.clone())).await, Ok(()));

            let writer = writable.get_writer();
            let closed = timeout(Duration::from_secs(5), writer.closed()).await;
            assert_eq!(closed.unwrap(), Err(reason));
        })
        .await;
}

/// A sink whose transform task is gone, on a writable side that has failed. Through a whole stream
/// the sink would have to send to the task in the moment after it dies.
#[tokio::test]
async fn a_command_that_cannot_be_sent_fails_with_the_writable_sides_error() {
    let (transform_tx, transform_rx) = unbounded::<TransformCommand<u32>>();
    drop(transform_rx);
    let (_started, started) = oneshot::channel();
    // Its task stays alive, so the error is still on its way to it, as `failure()` reports.
    let (writable, _task) = WritableStream::builder(Discards).prepare();
    let writable_controller = writable.controller().clone();
    writable_controller.error("boom".into());
    let shared = SharedPtr::new(OnceLock::new());
    let _ = shared.set(SharedPtr::new(Shared {
        backpressure: Backpressure::new(1),
        writable_controller: writable_controller.clone(),
        writable_error: std::sync::Mutex::new(None),
        finished: std::sync::Mutex::new(None),
        writable_task_ended: AtomicBool::new(false),
        enqueue_refused: AtomicBool::new(false),
        writable_gone_waker: futures::task::AtomicWaker::new(),
    }));
    let mut sink = TransformWritableSink::new(transform_tx, started, shared);
    let mut controller = WritableStreamDefaultController::clone(&writable_controller);

    let written = sink.write(1, &mut controller).await;
    assert_eq!(written.map_err(|e| e.to_string()), Err("boom".into()));
    // The sink never reports on an abort it could not send.
    assert_eq!(sink.abort(None).await, Err(StreamError::TaskDropped));
    let closed = sink.close().await;
    assert_eq!(closed.map_err(|e| e.to_string()), Err("boom".into()));
}

struct Discards;

impl WritableSink<u32> for Discards {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Ok(())
    }
}
