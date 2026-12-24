use super::*;
use crate::streams::CountQueuingStrategy;

pub struct TestSource {
    pub data: Vec<String>,
    pub index: usize,
}

impl TestSource {
    pub fn new(data: Vec<String>) -> Self {
        Self { data, index: 0 }
    }
}

impl ReadableSource<String> for TestSource {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<String>,
    ) -> Result<(), StreamError> {
        if self.index < self.data.len() {
            let item = self.data[self.index].clone();
            self.index += 1;
            controller.enqueue(item)?;
        } else {
            controller.close()?;
        }
        Ok(())
    }
}

#[tokio_localset_test::localset_test]
async fn builder_spawn_creates_working_stream() {
    let source = TestSource::new(vec!["hello".to_string(), "world".to_string()]);
    let stream = ReadableStream::builder(source).spawn(tokio::task::spawn_local);
    let (_, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some("hello".to_string()));
    assert_eq!(reader.read().await.unwrap(), Some("world".to_string()));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn builder_prepare_allows_manual_task_spawn() {
    let source = TestSource::new(vec!["test".to_string()]);
    let (stream, fut) = ReadableStream::builder(source).prepare();

    tokio::task::spawn_local(fut);

    let (_, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some("test".to_string()));
    assert_eq!(reader.read().await.unwrap(), None);
}

fn spawn_local_fn(fut: crate::platform::PlatformFuture<'static, ()>) {
    tokio::task::spawn_local(fut);
}

#[tokio_localset_test::localset_test]
async fn builder_spawn_ref_works_with_function_pointer() {
    let source = TestSource::new(vec!["reference".to_string()]);
    let stream = ReadableStream::builder(source).spawn_ref(&spawn_local_fn);
    let (_, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some("reference".to_string()));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn builder_accepts_custom_strategy() {
    let source = TestSource::new(vec!["custom".to_string()]);
    let custom_strategy = CountQueuingStrategy::new(5);
    let stream = ReadableStream::builder(source)
        .strategy(custom_strategy)
        .spawn(tokio::task::spawn_local);

    let (_, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some("custom".to_string()));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn builds_from_vec_data() {
    let data = vec!["a".to_string(), "b".to_string(), "c".to_string()];
    let stream = ReadableStreamBuilder::from_vec(data).spawn(tokio::task::spawn_local);
    let (_, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some("a".to_string()));
    assert_eq!(reader.read().await.unwrap(), Some("b".to_string()));
    assert_eq!(reader.read().await.unwrap(), Some("c".to_string()));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn builds_from_iterator_data() {
    let numbers = vec![1, 2, 3];
    let stream = ReadableStreamBuilder::from_iterator(numbers.into_iter())
        .spawn(tokio::task::spawn_local);
    let (_, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(1));
    assert_eq!(reader.read().await.unwrap(), Some(2));
    assert_eq!(reader.read().await.unwrap(), Some(3));
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn builds_from_async_stream() {
    let async_stream = futures::stream::iter(vec!["x", "y", "z"]);
    let stream =
        ReadableStreamBuilder::from_stream(async_stream).spawn(tokio::task::spawn_local);
    let (_, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some("x"));
    assert_eq!(reader.read().await.unwrap(), Some("y"));
    assert_eq!(reader.read().await.unwrap(), Some("z"));
    assert_eq!(reader.read().await.unwrap(), None);
}
