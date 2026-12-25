use super::*;
use crate::streams::CountQueuingStrategy;

#[cfg(feature = "send")]
pub struct TestSink {
    pub written_data: crate::platform::SharedPtr<std::sync::Mutex<Vec<String>>>,
}

#[cfg(feature = "local")]
pub struct TestSink {
    pub written_data: crate::platform::SharedPtr<std::cell::RefCell<Vec<String>>>,
}

impl TestSink {
    #[cfg(feature = "send")]
    pub fn new() -> Self {
        Self {
            written_data: crate::platform::SharedPtr::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    #[cfg(feature = "local")]
    pub fn new() -> Self {
        Self {
            written_data: crate::platform::SharedPtr::new(std::cell::RefCell::new(Vec::new())),
        }
    }
}

// Helper to access written data regardless of feature
#[cfg(feature = "send")]
macro_rules! get_written_data {
    ($data:expr) => {
        $data.lock().unwrap()
    };
}

#[cfg(feature = "local")]
macro_rules! get_written_data {
    ($data:expr) => {
        $data.borrow()
    };
}

impl WritableSink<String> for TestSink {
    #[cfg(feature = "send")]
    async fn write(
        &mut self,
        chunk: String,
        _controller: &mut super::WritableStreamDefaultController,
    ) -> Result<(), StreamError> {
        self.written_data.lock().unwrap().push(chunk);
        Ok(())
    }

    #[cfg(feature = "local")]
    async fn write(
        &mut self,
        chunk: String,
        _controller: &mut super::WritableStreamDefaultController,
    ) -> Result<(), StreamError> {
        self.written_data.borrow_mut().push(chunk);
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
    let written_data = crate::platform::SharedPtr::clone(&sink.written_data);

    let stream = WritableStream::builder(sink).spawn(tokio::task::spawn_local);
    let (_, writer) = stream.get_writer().unwrap();

    writer.write("hello".to_string()).await.unwrap();
    writer.write("world".to_string()).await.unwrap();
    writer.close().await.unwrap();

    let data = get_written_data!(written_data);
    assert_eq!(*data, vec!["hello".to_string(), "world".to_string()]);
}

#[tokio_localset_test::localset_test]
async fn builder_prepare_allows_manual_spawning() {
    let sink = TestSink::new();
    let written_data = crate::platform::SharedPtr::clone(&sink.written_data);

    let (stream, fut) = WritableStream::builder(sink).prepare();

    tokio::task::spawn_local(fut);

    let (_, writer) = stream.get_writer().unwrap();

    writer.write("test".to_string()).await.unwrap();
    writer.close().await.unwrap();

    let data = get_written_data!(written_data);
    assert_eq!(*data, vec!["test".to_string()]);
}

fn spawn_local_fn(fut: crate::platform::PlatformFuture<'static, ()>) {
    tokio::task::spawn_local(fut);
}

#[tokio_localset_test::localset_test]
async fn builder_spawn_ref_works_with_function_pointer() {
    let sink = TestSink::new();
    let written_data = crate::platform::SharedPtr::clone(&sink.written_data);

    let stream = WritableStream::builder(sink).spawn_ref(&spawn_local_fn);
    let (_, writer) = stream.get_writer().unwrap();

    writer.write("reference".to_string()).await.unwrap();
    writer.close().await.unwrap();

    let data = get_written_data!(written_data);
    assert_eq!(*data, vec!["reference".to_string()]);
}

#[tokio_localset_test::localset_test]
async fn builder_accepts_custom_strategy() {
    let sink = TestSink::new();
    let written_data = crate::platform::SharedPtr::clone(&sink.written_data);

    let custom_strategy = CountQueuingStrategy::new(5);
    let stream = WritableStream::builder(sink)
        .strategy(custom_strategy)
        .spawn(tokio::task::spawn_local);

    let (_, writer) = stream.get_writer().unwrap();

    writer.write("custom".to_string()).await.unwrap();
    writer.close().await.unwrap();

    let data = get_written_data!(written_data);
    assert_eq!(*data, vec!["custom".to_string()]);
}
