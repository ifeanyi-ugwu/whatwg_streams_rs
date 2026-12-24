use super::super::transform::*;
use super::*;
use std::time::Duration;
use tokio::time::timeout;

struct UppercaseTransformer;

impl Transformer<String, String> for UppercaseTransformer {
    fn transform(
        &mut self,
        chunk: String,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> impl Future<Output = StreamResult<()>> {
        let result = controller.enqueue(chunk.to_uppercase());
        futures::future::ready(result)
    }
}

struct DoubleTransformer;

impl Transformer<i32, i32> for DoubleTransformer {
    fn transform(
        &mut self,
        chunk: i32,
        controller: &mut TransformStreamDefaultController<i32>,
    ) -> impl Future<Output = StreamResult<()>> {
        let result = controller.enqueue(chunk * 2);
        futures::future::ready(result)
    }
}

#[tokio_localset_test::localset_test]
async fn transforms_data_through_pipe() {
    let data = vec!["hello".to_string(), "world".to_string()];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let transform =
        TransformStream::builder(UppercaseTransformer).spawn(tokio::task::spawn_local);

    let result_stream = source_stream
        .pipe_through(transform, None)
        .spawn(tokio::task::spawn_local);
    let (_locked, reader) = result_stream.get_reader().unwrap();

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
    assert_eq!(result3, None);
}

#[tokio_localset_test::localset_test]
async fn transforms_numeric_data() {
    let data = vec![1, 2, 3, 4];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let transform = TransformStream::builder(DoubleTransformer).spawn(tokio::task::spawn_local);
    let result_stream = source_stream.pipe_through(transform, None).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = result_stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(2));
    assert_eq!(reader.read().await.unwrap(), Some(4));
    assert_eq!(reader.read().await.unwrap(), Some(6));
    assert_eq!(reader.read().await.unwrap(), Some(8));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn handles_empty_input_stream() {
    let data: Vec<String> = vec![];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let transform =
        TransformStream::builder(UppercaseTransformer).spawn(tokio::task::spawn_local);
    let result_stream = source_stream.pipe_through(transform, None).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = result_stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn chains_multiple_transformations() {
    let data = vec![1, 2, 3];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let transform1 =
        TransformStream::builder(DoubleTransformer).spawn(tokio::task::spawn_local);
    let intermediate_stream = source_stream.pipe_through(transform1, None).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });

    let transform2 =
        TransformStream::builder(DoubleTransformer).spawn(tokio::task::spawn_local);
    let result_stream = intermediate_stream
        .pipe_through(transform2, None)
        .spawn(|fut| {
            tokio::task::spawn_local(fut);
        });
    let (_locked, reader) = result_stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(4)); // 1 * 2 * 2
    assert_eq!(reader.read().await.unwrap(), Some(8)); // 2 * 2 * 2
    assert_eq!(reader.read().await.unwrap(), Some(12)); // 3 * 2 * 2
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn respects_pipe_options() {
    let data = vec!["test".to_string()];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let transform =
        TransformStream::builder(UppercaseTransformer).spawn(tokio::task::spawn_local);

    let options = StreamPipeOptions {
        prevent_close: false,
        prevent_abort: false,
        prevent_cancel: false,
        signal: None,
    };

    let result_stream = source_stream
        .pipe_through(transform, Some(options))
        .spawn(|fut| {
            tokio::task::spawn_local(fut);
        });
    let (_locked, reader) = result_stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some("TEST".to_string()));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn handles_transformation_errors() {
    struct ErrorTransformer;

    impl Transformer<i32, i32> for ErrorTransformer {
        fn transform(
            &mut self,
            chunk: i32,
            controller: &mut TransformStreamDefaultController<i32>,
        ) -> impl Future<Output = StreamResult<()>> {
            if chunk == 3 {
                futures::future::ready(Err("Error on 3".into()))
            } else {
                let result = controller.enqueue(chunk);
                futures::future::ready(result)
            }
        }
    }

    let data = vec![1, 2, 3, 4];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let transform = TransformStream::builder(ErrorTransformer).spawn(tokio::task::spawn_local);
    let result_stream = source_stream.pipe_through(transform, None).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = result_stream.get_reader().unwrap();

    match reader.read().await {
        Ok(Some(v)) => assert_eq!(v, 1),
        _ => panic!("Expected first value"),
    }

    match reader.read().await {
        Ok(Some(v)) => assert_eq!(v, 2),
        Err(e) => assert_eq!(e.to_string(), "Error on 3"),
        Ok(None) => panic!("Expected value or error, got end of stream"),
    }

    let read_result = reader.read().await;
    assert!(read_result.is_err());
}
