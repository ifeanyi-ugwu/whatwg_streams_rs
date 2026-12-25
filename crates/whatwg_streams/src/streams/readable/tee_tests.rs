use super::*;
use crate::streams::CountQueuingStrategy;
use std::time::Duration;

#[tokio_localset_test::localset_test]
async fn splits_stream_into_two_identical_branches() {
    let data = vec![1, 2, 3, 4];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let (stream1, stream2) = source_stream.tee().spawn(tokio::task::spawn_local).unwrap();

    let (_, reader1) = stream1.get_reader().unwrap();
    let (_, reader2) = stream2.get_reader().unwrap();

    assert_eq!(reader1.read().await.unwrap(), Some(1));
    assert_eq!(reader2.read().await.unwrap(), Some(1));

    assert_eq!(reader1.read().await.unwrap(), Some(2));
    assert_eq!(reader2.read().await.unwrap(), Some(2));

    assert_eq!(reader1.read().await.unwrap(), Some(3));
    assert_eq!(reader2.read().await.unwrap(), Some(3));

    assert_eq!(reader1.read().await.unwrap(), Some(4));
    assert_eq!(reader2.read().await.unwrap(), Some(4));

    assert_eq!(reader1.read().await.unwrap(), None);
    assert_eq!(reader2.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn handles_different_consumption_speeds() {
    let data = vec![1, 2, 3];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let (stream1, stream2) = source_stream.tee().spawn(tokio::task::spawn_local).unwrap();
    let (_, reader1) = stream1.get_reader().unwrap();
    let (_, reader2) = stream2.get_reader().unwrap();

    // Reader1 reads everything quickly
    assert_eq!(reader1.read().await.unwrap(), Some(1));
    assert_eq!(reader1.read().await.unwrap(), Some(2));
    assert_eq!(reader1.read().await.unwrap(), Some(3));
    assert_eq!(reader1.read().await.unwrap(), None);

    // Reader2 can still read all data (buffered by coordinator)
    assert_eq!(reader2.read().await.unwrap(), Some(1));
    assert_eq!(reader2.read().await.unwrap(), Some(2));
    assert_eq!(reader2.read().await.unwrap(), Some(3));
    assert_eq!(reader2.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn continues_when_one_branch_cancels() {
    let data = vec![1, 2, 3, 4];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let (stream1, stream2) = source_stream.tee().spawn(tokio::task::spawn_local).unwrap();
    let (_, reader1) = stream1.get_reader().unwrap();
    let (_, reader2) = stream2.get_reader().unwrap();

    assert_eq!(reader1.read().await.unwrap(), Some(1));
    assert_eq!(reader2.read().await.unwrap(), Some(1));

    reader1
        .cancel(Some("Branch 1 canceled".to_string()))
        .await
        .unwrap();

    // Reader2 should still work
    assert_eq!(reader2.read().await.unwrap(), Some(2));
    assert_eq!(reader2.read().await.unwrap(), Some(3));
    assert_eq!(reader2.read().await.unwrap(), Some(4));
    assert_eq!(reader2.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn stops_when_both_branches_cancel() {
    let data = vec![1, 2, 3, 4];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let (stream1, stream2) = source_stream.tee().spawn(tokio::task::spawn_local).unwrap();
    let (_, reader1) = stream1.get_reader().unwrap();
    let (_, reader2) = stream2.get_reader().unwrap();

    assert_eq!(reader1.read().await.unwrap(), Some(1));
    assert_eq!(reader2.read().await.unwrap(), Some(1));

    reader1
        .cancel(Some("Branch 1 canceled".to_string()))
        .await
        .unwrap();
    reader2
        .cancel(Some("Branch 2 canceled".to_string()))
        .await
        .unwrap();

    // Give coordinator time to process cancellations
    tokio::time::sleep(Duration::from_millis(10)).await;
}

#[tokio_localset_test::localset_test]
async fn handles_empty_source_stream() {
    let data: Vec<i32> = vec![];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let (stream1, stream2) = source_stream.tee().spawn(tokio::task::spawn_local).unwrap();
    let (_, reader1) = stream1.get_reader().unwrap();
    let (_, reader2) = stream2.get_reader().unwrap();

    assert_eq!(reader1.read().await.unwrap(), None);
    assert_eq!(reader2.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn propagates_source_errors_to_both_branches() {
    struct ErrorSource {
        count: i32,
    }

    impl ReadableSource<i32> for ErrorSource {
        async fn pull(
            &mut self,
            controller: &mut ReadableStreamDefaultController<i32>,
        ) -> StreamResult<()> {
            if self.count < 2 {
                controller.enqueue(self.count)?;
                self.count += 1;
                Ok(())
            } else {
                Err("Test error".into())
            }
        }
    }

    // It pulls only for a read, so it does not fail while chunk 1 is still unread.
    let error_stream = ReadableStream::builder(ErrorSource { count: 0 })
        .strategy(CountQueuingStrategy::new(0))
        .spawn(tokio::task::spawn_local);
    let (stream1, stream2) = error_stream.tee().spawn(tokio::task::spawn_local).unwrap();
    let (_, reader1) = stream1.get_reader().unwrap();
    let (_, reader2) = stream2.get_reader().unwrap();

    assert_eq!(reader1.read().await.unwrap(), Some(0));
    assert_eq!(reader2.read().await.unwrap(), Some(0));

    // Reading chunk 1 from branch1 empties it and triggers the source's erroring pull.
    // Erroring a branch discards its queue (spec ResetQueue), so branch2's still-buffered
    // chunk 1 races the error propagation: it may be delivered first or dropped. Both are
    // spec-valid (cf. tee_source_error_propagates_to_both_branches).
    assert_eq!(reader1.read().await.unwrap(), Some(1));
    let err2 = match reader2.read().await {
        Ok(Some(v)) => {
            assert_eq!(v, 1);
            reader2.read().await.unwrap_err()
        }
        Err(e) => e,
        Ok(None) => panic!("expected the source error on branch2, got EOF"),
    };

    let err1 = reader1.read().await.unwrap_err();

    assert_eq!(err1.to_string(), "Test error");
    assert_eq!(err2.to_string(), "Test error");
}

#[tokio_localset_test::localset_test]
async fn supports_nested_tee_operations() {
    let data = vec![1, 2];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let (stream1, stream2) = source_stream.tee().spawn(tokio::task::spawn_local).unwrap();
    let (stream1a, stream1b) = stream1.tee().spawn(tokio::task::spawn_local).unwrap();

    let (_, reader1a) = stream1a.get_reader().unwrap();
    let (_, reader1b) = stream1b.get_reader().unwrap();
    let (_, reader2) = stream2.get_reader().unwrap();

    assert_eq!(reader1a.read().await.unwrap(), Some(1));
    assert_eq!(reader1b.read().await.unwrap(), Some(1));
    assert_eq!(reader2.read().await.unwrap(), Some(1));

    assert_eq!(reader1a.read().await.unwrap(), Some(2));
    assert_eq!(reader1b.read().await.unwrap(), Some(2));
    assert_eq!(reader2.read().await.unwrap(), Some(2));

    assert_eq!(reader1a.read().await.unwrap(), None);
    assert_eq!(reader1b.read().await.unwrap(), None);
    assert_eq!(reader2.read().await.unwrap(), None);
}

#[tokio_localset_test::localset_test]
async fn works_with_different_data_types() {
    let data = vec!["hello".to_string(), "world".to_string()];
    let source_stream =
        ReadableStream::from_iterator(data.into_iter()).spawn(tokio::task::spawn_local);

    let (stream1, stream2) = source_stream.tee().spawn(tokio::task::spawn_local).unwrap();
    let (_, reader1) = stream1.get_reader().unwrap();
    let (_, reader2) = stream2.get_reader().unwrap();

    assert_eq!(reader1.read().await.unwrap(), Some("hello".to_string()));
    assert_eq!(reader2.read().await.unwrap(), Some("hello".to_string()));

    assert_eq!(reader1.read().await.unwrap(), Some("world".to_string()));
    assert_eq!(reader2.read().await.unwrap(), Some("world".to_string()));

    assert_eq!(reader1.read().await.unwrap(), None);
    assert_eq!(reader2.read().await.unwrap(), None);
}
