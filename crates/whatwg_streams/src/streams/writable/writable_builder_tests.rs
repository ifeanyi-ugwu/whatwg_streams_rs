use super::super::platform::{PlatformFuture, SharedPtr};
use super::*;
use crate::common::CountQueuingStrategy;

pub struct TestSink {
    pub written_data: SharedPtr<Mutex<Vec<String>>>,
}

impl TestSink {
    pub fn new() -> Self {
        Self {
            written_data: SharedPtr::new(Mutex::new(Vec::new())),
        }
    }
}

impl WritableSink<String> for TestSink {
    async fn write(
        &mut self,
        chunk: String,
        _controller: &mut super::WritableStreamDefaultController,
    ) -> Result<(), StreamError> {
        self.written_data.lock().push(chunk);
        Ok(())
    }

    async fn close(self) -> Result<(), StreamError> {
        Ok(())
    }

    async fn abort(&mut self, _reason: Option<StreamError>) -> Result<(), StreamError> {
        Ok(())
    }
}

#[tokio_localset_test::localset_test]
async fn builder_spawn_creates_working_stream() {
    let sink = TestSink::new();
    let written_data = SharedPtr::clone(&sink.written_data);

    let stream = WritableStream::builder(sink).spawn(tokio::task::spawn_local);
    let writer = stream.get_writer();

    writer.write("hello".to_string()).await.unwrap();
    writer.write("world".to_string()).await.unwrap();
    writer.close().await.unwrap();

    let data = written_data.lock();
    assert_eq!(*data, vec!["hello".to_string(), "world".to_string()]);
}

#[tokio_localset_test::localset_test]
async fn builder_prepare_allows_manual_spawning() {
    let sink = TestSink::new();
    let written_data = SharedPtr::clone(&sink.written_data);

    let (stream, fut) = WritableStream::builder(sink).prepare();

    tokio::task::spawn_local(fut);

    let writer = stream.get_writer();

    writer.write("test".to_string()).await.unwrap();
    writer.close().await.unwrap();

    let data = written_data.lock();
    assert_eq!(*data, vec!["test".to_string()]);
}

fn spawn_local_fn(fut: PlatformFuture<'static, ()>) {
    tokio::task::spawn_local(fut);
}

#[tokio_localset_test::localset_test]
async fn builder_spawn_takes_a_function_by_reference() {
    let sink = TestSink::new();
    let written_data = SharedPtr::clone(&sink.written_data);

    let spawner = &spawn_local_fn;
    let stream = WritableStream::builder(sink).spawn(spawner);
    let writer = stream.get_writer();

    writer.write("reference".to_string()).await.unwrap();
    writer.close().await.unwrap();

    let data = written_data.lock();
    assert_eq!(*data, vec!["reference".to_string()]);
}

#[tokio_localset_test::localset_test]
async fn builder_accepts_custom_strategy() {
    let sink = TestSink::new();
    let written_data = SharedPtr::clone(&sink.written_data);

    let custom_strategy = CountQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink)
        .strategy(custom_strategy)
        .spawn(tokio::task::spawn_local);

    let writer = stream.get_writer();

    writer.write("custom".to_string()).await.unwrap();
    writer.close().await.unwrap();

    let data = written_data.lock();
    assert_eq!(*data, vec!["custom".to_string()]);
}
