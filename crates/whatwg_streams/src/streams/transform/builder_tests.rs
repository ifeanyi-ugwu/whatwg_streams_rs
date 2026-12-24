use super::tests::*;
use super::*;

#[tokio_localset_test::localset_test]
async fn test_builder_spawn() {
    let transform_stream = TransformStream::builder(DoubleTransformer)
        .readable_strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::task::spawn_local);

    let (readable, writable) = transform_stream.split();
    let (_, writer) = writable.get_writer().unwrap();
    let (_, reader) = readable.get_reader().unwrap();

    writer.write(1).await.unwrap();
    writer.write(2).await.unwrap();
    writer.close().await.unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(2));
    assert_eq!(reader.read().await.unwrap(), Some(4));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn test_builder_spawn_parts() {
    let transform_stream = TransformStream::builder(DoubleTransformer)
        .readable_strategy(CountQueuingStrategy::new(10))
        .spawn_parts(
            tokio::task::spawn_local, // readable
            tokio::task::spawn_local, // writable
            tokio::task::spawn_local, // transform
        );

    let (readable, writable) = transform_stream.split();
    let (_, writer) = writable.get_writer().unwrap();
    let (_, reader) = readable.get_reader().unwrap();

    writer.write(3).await.unwrap();
    writer.write(4).await.unwrap();
    writer.close().await.unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(6));
    assert_eq!(reader.read().await.unwrap(), Some(8));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn test_builder_prepare() {
    let (stream, rfut, wfut, tfut) = TransformStream::builder(DoubleTransformer)
        .readable_strategy(CountQueuingStrategy::new(1)) // buffer to await write before read
        .prepare();

    // spawn the tasks manually for the test
    tokio::task::spawn_local(rfut);
    tokio::task::spawn_local(wfut);
    tokio::task::spawn_local(tfut);

    let (readable, writable) = stream.split();
    let (_, writer) = writable.get_writer().unwrap();
    let (_, reader) = readable.get_reader().unwrap();

    writer.write(2).await.unwrap();
    writer.close().await.unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(4));
    assert_eq!(reader.read().await.unwrap(), None);
}

fn spawn_local_fn(fut: crate::platform::PlatformFuture<'static, ()>) {
    tokio::task::spawn_local(fut);
}

#[tokio_localset_test::localset_test]
async fn test_builder_spawn_ref() {
    let stream = TransformStream::builder(DoubleTransformer)
        .readable_strategy(CountQueuingStrategy::new(1)) // buffer to await write before read
        .spawn_ref(&spawn_local_fn);

    let (readable, writable) = stream.split();
    let (_, writer) = writable.get_writer().unwrap();
    let (_, reader) = readable.get_reader().unwrap();

    writer.write(3).await.unwrap();
    writer.close().await.unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(6));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn test_builder_spawn_parts_ref() {
    let stream = TransformStream::builder(DoubleTransformer)
        .readable_strategy(CountQueuingStrategy::new(1)) // buffer to await write before read
        .spawn_parts_ref(&spawn_local_fn, &spawn_local_fn, &spawn_local_fn);

    let (readable, writable) = stream.split();
    let (_, writer) = writable.get_writer().unwrap();
    let (_, reader) = readable.get_reader().unwrap();

    writer.write(4).await.unwrap();
    writer.close().await.unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(8));
    assert_eq!(reader.read().await.unwrap(), None);
}
