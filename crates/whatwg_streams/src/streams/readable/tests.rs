use super::*;
use bytes::BytesMut;
use futures::stream;
use std::time::Duration;
use tokio::time::timeout;

#[tokio_localset_test::localset_test]
async fn reads_items_sequentially_from_iterator() {
    let data = vec![1, 2, 3, 4, 5];
    let stream = ReadableStream::from_iterator(data.clone().into_iter()).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = stream.get_reader().unwrap();

    for expected in data {
        assert_eq!(reader.read().await.unwrap(), Some(expected));
    }

    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn transitions_to_closed_state_after_exhaustion() {
    let data = vec![1, 2, 3];
    let stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);
    let (_locked, reader) = stream.get_reader().unwrap();

    assert!(!reader.0.closed.load(std::sync::atomic::Ordering::Acquire));
    assert!(!reader.0.errored.load(std::sync::atomic::Ordering::Acquire));

    while reader.read().await.unwrap().is_some() {}

    reader.closed().await.unwrap();
    assert!(reader.0.closed.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio_localset_test::localset_test]
async fn handles_empty_stream_immediately() {
    let empty: Vec<i32> = vec![];
    let stream = ReadableStream::from_iterator(empty.into_iter()).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), None);
    reader.closed().await.unwrap();
}

#[tokio_localset_test::localset_test]
async fn enforces_stream_locking_correctly() {
    let data = vec![1, 2, 3];
    let stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    assert!(!stream.locked());

    let (_locked_stream, reader) = stream.get_reader().unwrap();
    let unlocked_stream = reader.release_lock();
    assert!(!unlocked_stream.locked());
}

#[tokio_localset_test::localset_test]
async fn auto_unlocks_on_reader_drop() {
    let data = vec![1, 2, 3];
    let stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);
    let locked_ref = SharedPtr::clone(&stream.locked);

    {
        let (_locked_stream, _reader) = stream.get_reader().unwrap();
    } // Reader drops here

    assert!(!locked_ref.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio_localset_test::localset_test]
async fn cancels_stream_and_stops_reading() {
    let data = vec![1, 2, 3, 4, 5];
    let stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);
    let (_locked, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(1));

    reader
        .cancel(Some("test cancellation".to_string()))
        .await
        .unwrap();

    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn cancels_without_reason() {
    let data = vec![1, 2, 3];
    let stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);
    let (_locked, reader) = stream.get_reader().unwrap();

    reader.cancel(None).await.unwrap();
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn propagates_source_errors() {
    struct ErroringSource {
        call_count: std::cell::RefCell<usize>,
    }

    impl ReadableSource<i32> for ErroringSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableStreamDefaultController<i32>,
        ) -> StreamResult<()> {
            let count = *self.call_count.borrow();
            *self.call_count.borrow_mut() += 1;

            if count == 0 {
                controller.enqueue(42)?;
                Ok(())
            } else {
                controller.error("Source error".into())?;
                Ok(())
            }
        }
    }

    let source = ErroringSource {
        call_count: std::cell::RefCell::new(0),
    };
    let stream = ReadableStream::builder(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(42));

    let read_result = reader.read().await;
    assert!(read_result.is_err(), "Second read should propagate error");
    assert!(reader.0.errored.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio_localset_test::localset_test]
async fn integrates_with_async_streams() {
    let items = vec![10, 20, 30];
    let async_stream = stream::iter(items.clone());

    let readable_stream =
        ReadableStream::from_stream(async_stream).spawn(tokio::task::spawn_local);
    let (_locked, reader) = readable_stream.get_reader().unwrap();

    for expected in items {
        assert_eq!(reader.read().await.unwrap(), Some(expected));
    }
    assert_eq!(reader.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn futures_stream_trait_yields_all_chunks() {
    use futures::stream::StreamExt;

    let items = vec![1, 2, 3, 4, 5];
    let mut stream = ReadableStream::from_vec(items.clone()).spawn(tokio::task::spawn_local);

    let mut collected = Vec::new();
    while let Some(result) = stream.next().await {
        collected.push(result.unwrap());
    }
    assert_eq!(collected, items);
}

#[tokio_localset_test::localset_test]
async fn futures_stream_trait_propagates_errors() {
    use futures::stream::StreamExt;

    struct FailSource {
        count: usize,
    }

    impl ReadableSource<String> for FailSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableStreamDefaultController<String>,
        ) -> StreamResult<()> {
            self.count += 1;
            if self.count <= 2 {
                controller.enqueue(format!("item-{}", self.count))?;
                Ok(())
            } else {
                Err(StreamError::from("source failed"))
            }
        }
    }

    let mut stream =
        ReadableStream::builder(FailSource { count: 0 }).spawn(tokio::task::spawn_local);

    // First two items succeed
    assert_eq!(stream.next().await.unwrap().unwrap(), "item-1");
    assert_eq!(stream.next().await.unwrap().unwrap(), "item-2");

    // Third should be an error
    let err = stream.next().await.unwrap().unwrap_err();
    assert!(err.to_string().contains("source failed"));
}

#[tokio_localset_test::localset_test]
async fn handles_byte_stream_operations() {
    struct ChunkedByteSource {
        chunks: Vec<Vec<u8>>,
        index: std::cell::RefCell<usize>,
    }

    impl ReadableByteSource for ChunkedByteSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            let idx = *self.index.borrow();

            if idx >= self.chunks.len() {
                controller.close()?;
                return Ok(());
            }

            let chunk = self.chunks[idx].clone();
            *self.index.borrow_mut() = idx + 1;

            controller.enqueue(chunk)?;
            Ok(())
        }
    }

    let source = ChunkedByteSource {
        chunks: vec![b"hello".to_vec(), b" world".to_vec()],
        index: std::cell::RefCell::new(0),
    };

    let stream = ReadableStream::builder_bytes(source).spawn(tokio::task::spawn_local);
    let (_locked, reader) = stream.get_reader().unwrap();

    let mut all_data = Vec::new();
    while let Some(chunk) = reader.read().await.unwrap() {
        all_data.extend(chunk);
    }

    assert_eq!(all_data, b"hello world");
}

#[tokio_localset_test::localset_test]
async fn supports_byob_reader_operations() {
    struct SingleChunkByteSource {
        data: Vec<u8>,
        consumed: std::cell::RefCell<bool>,
    }

    impl ReadableByteSource for SingleChunkByteSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            if *self.consumed.borrow() {
                controller.close()?;
                return Ok(());
            }

            let chunk = self.data.clone();
            *self.consumed.borrow_mut() = true;

            controller.enqueue(chunk)?;
            Ok(())
        }
    }

    let source = SingleChunkByteSource {
        data: b"byob test data".to_vec(),
        consumed: std::cell::RefCell::new(false),
    };

    let stream = ReadableStream::builder_bytes(source).spawn(tokio::task::spawn_local);
    let (_locked, byob_reader) = stream.get_byob_reader().unwrap();

    let mut buffer = [0u8; 20];
    let bytes_read = byob_reader.read(&mut buffer).await.unwrap();

    assert!(bytes_read > 0, "BYOB reader should return bytes read");
    assert_eq!(byob_reader.read(&mut buffer).await.unwrap(), 0);
}

#[tokio_localset_test::localset_test]
async fn read_owned_direct_fill_single_threaded() {
    // The owned-buffer handoff (move out, fill, move back) works under the
    // single-threaded Rc runtime as well as the multi-threaded one.
    struct DirectSource {
        data: Vec<u8>,
        sent: std::cell::RefCell<bool>,
    }

    impl ReadableByteSource for DirectSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            if *self.sent.borrow() {
                controller.close()?;
                return Ok(());
            }
            if let Some(mut req) = controller.byob_request() {
                let n = self.data.len().min(req.len());
                req[..n].copy_from_slice(&self.data[..n]);
                *self.sent.borrow_mut() = true;
                req.respond(n)?;
            } else {
                controller.enqueue(self.data.clone())?;
                *self.sent.borrow_mut() = true;
            }
            Ok(())
        }
    }

    let source = DirectSource {
        data: b"owned bytes".to_vec(),
        sent: std::cell::RefCell::new(false),
    };
    let stream = ReadableStream::builder_bytes(source).spawn(tokio::task::spawn_local);
    let (_locked, byob) = stream.get_byob_reader().unwrap();

    let (buf, n) = byob.read_owned(BytesMut::zeroed(32)).await.unwrap();
    assert_eq!(&buf[..n], b"owned bytes");

    let (_buf, n) = byob.read_owned(BytesMut::zeroed(32)).await.unwrap();
    assert_eq!(n, 0);
}

#[tokio_localset_test::localset_test]
async fn controller_closes_stream_properly() {
    struct ControlledSource {
        items: Vec<i32>,
        index: std::cell::RefCell<usize>,
    }

    impl ReadableSource<i32> for ControlledSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableStreamDefaultController<i32>,
        ) -> StreamResult<()> {
            let idx = *self.index.borrow();

            if idx >= self.items.len() {
                controller.close()?;
                return Ok(());
            }

            controller.enqueue(self.items[idx])?;
            *self.index.borrow_mut() = idx + 1;
            Ok(())
        }
    }

    let source = ControlledSource {
        items: vec![1, 2],
        index: std::cell::RefCell::new(0),
    };

    let stream = ReadableStream::builder(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(1));
    assert_eq!(reader.read().await.unwrap(), Some(2));
    assert_eq!(reader.read().await.unwrap(), None);
    reader.closed().await.unwrap();
}

#[tokio_localset_test::localset_test]
async fn controller_errors_stream_correctly() {
    struct ErrorAfterItemsSource {
        sent_items: std::cell::RefCell<bool>,
    }

    impl ReadableSource<String> for ErrorAfterItemsSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableStreamDefaultController<String>,
        ) -> StreamResult<()> {
            if !*self.sent_items.borrow() {
                controller.enqueue("valid item".to_string())?;
                *self.sent_items.borrow_mut() = true;
                Ok(())
            } else {
                controller.error("Controller error".into())?;
                Ok(())
            }
        }
    }

    let source = ErrorAfterItemsSource {
        sent_items: std::cell::RefCell::new(false),
    };

    let stream = ReadableStream::builder(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some("valid item".to_string()));

    let read_result = reader.read().await;
    assert!(read_result.is_err(), "Controller error should propagate");
}

#[tokio_localset_test::localset_test]
async fn handles_concurrent_read_attempts() {
    let data: Vec<i32> = (0..10).collect();
    let stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);
    let (_locked, reader) = stream.get_reader().unwrap();

    let read1 = reader.read();
    let read2 = reader.read();

    let result1 = timeout(Duration::from_millis(100), read1).await.unwrap();
    let result2 = timeout(Duration::from_millis(100), read2).await.unwrap();

    assert!(result1.is_ok());
    assert!(result2.is_ok());
}

#[tokio_localset_test::localset_test]
async fn notifies_when_closed() {
    let data = vec![1];
    let stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);
    let (_locked, reader) = stream.get_reader().unwrap();

    let close_future = reader.closed();

    assert_eq!(reader.read().await.unwrap(), Some(1));
    assert_eq!(reader.read().await.unwrap(), None);

    timeout(Duration::from_millis(100), close_future)
        .await
        .expect("Stream should close within timeout")
        .expect("Close should succeed");
}

#[tokio_localset_test::localset_test]
async fn processes_large_streams_efficiently() {
    let large_data: Vec<i32> = (0..1000).collect();
    let expected_sum: i32 = large_data.iter().sum();

    let stream = ReadableStream::from_iterator(large_data.into_iter()).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = stream.get_reader().unwrap();

    let mut actual_sum = 0;
    while let Some(item) = reader.read().await.unwrap() {
        actual_sum += item;
    }

    assert_eq!(actual_sum, expected_sum);
}

#[tokio_localset_test::localset_test]
async fn supports_push_based_sources() {
    use parking_lot::Mutex;

    struct PushStartSource {
        data: Vec<i32>,
        enqueued: SharedPtr<Mutex<bool>>,
    }

    impl ReadableSource<i32> for PushStartSource {
        fn start(
            &mut self,
            controller: &mut ReadableStreamDefaultController<i32>,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            let enqueued = self.enqueued.clone();
            let data = self.data.clone();

            async move {
                let mut enq_lock = enqueued.lock();
                if !*enq_lock {
                    for item in data {
                        controller.enqueue(item)?;
                    }
                    controller.close()?;
                    *enq_lock = true;
                }
                Ok(())
            }
        }

        fn pull(
            &mut self,
            _controller: &mut ReadableStreamDefaultController<i32>,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            async { Ok(()) }
        }
    }

    let source = PushStartSource {
        data: vec![10, 20, 30],
        enqueued: SharedPtr::new(Mutex::new(false)),
    };

    let stream = ReadableStream::builder(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked_stream, reader) = stream.get_reader().unwrap();

    assert_eq!(reader.read().await.unwrap(), Some(10));
    assert_eq!(reader.read().await.unwrap(), Some(20));
    assert_eq!(reader.read().await.unwrap(), Some(30));
    assert_eq!(reader.read().await.unwrap(), None);

    reader.closed().await.unwrap();
}

#[tokio_localset_test::localset_test]
async fn errors_when_start_method_fails() {
    struct FailingStartSource;

    impl ReadableSource<i32> for FailingStartSource {
        fn start(
            &mut self,
            _controller: &mut ReadableStreamDefaultController<i32>,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            async { Err("Start initialization failed".into()) }
        }

        fn pull(
            &mut self,
            _controller: &mut ReadableStreamDefaultController<i32>,
        ) -> impl std::future::Future<Output = StreamResult<()>> {
            async { Ok(()) }
        }
    }

    let source = FailingStartSource;
    let stream = ReadableStream::builder(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked_stream, reader) = stream.get_reader().unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    let read_result = reader.read().await;
    assert!(read_result.is_err());

    if let Err(err) = read_result {
        assert_eq!(err.to_string(), "Start initialization failed");
    }

    let read_result2 = reader.read().await;
    assert!(read_result2.is_err());

    let closed_result = reader.closed().await;
    assert!(closed_result.is_err());

    if let Err(err) = closed_result {
        assert_eq!(err.to_string(), "Start initialization failed");
    }
}

#[tokio_localset_test::localset_test]
async fn start_blocks_read_operations() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Barrier;

    struct SlowStartByteSource {
        data: Vec<u8>,
        start_barrier: SharedPtr<Barrier>,
        start_completed: SharedPtr<AtomicBool>,
    }

    impl ReadableByteSource for SlowStartByteSource {
        async fn start(
            &mut self,
            _controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            self.start_barrier.wait().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.start_completed.store(true, Ordering::Release);
            Ok(())
        }

        async fn pull(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            assert!(
                self.start_completed.load(Ordering::Acquire),
                "pull called before start completed"
            );

            if !self.data.is_empty() {
                let chunk = self.data.clone();
                self.data.clear();
                controller.enqueue(chunk)?;
            } else {
                controller.close()?;
            }
            Ok(())
        }
    }

    let barrier = SharedPtr::new(Barrier::new(2));
    let start_completed = SharedPtr::new(AtomicBool::new(false));

    let source = SlowStartByteSource {
        data: b"delayed data".to_vec(),
        start_barrier: SharedPtr::clone(&barrier),
        start_completed: SharedPtr::clone(&start_completed),
    };

    let stream = ReadableStream::builder_bytes(source).spawn(|fut| {
        tokio::task::spawn_local(fut);
    });
    let (_locked, reader) = stream.get_reader().unwrap();

    let read_future = reader.read();
    assert!(!start_completed.load(Ordering::Acquire));

    barrier.wait().await;

    let result = timeout(Duration::from_millis(500), read_future)
        .await
        .expect("Read should complete after start finishes")
        .unwrap();

    assert!(
        result.is_some(),
        "Should receive data after start completes"
    );
    assert!(start_completed.load(Ordering::Acquire));
}
