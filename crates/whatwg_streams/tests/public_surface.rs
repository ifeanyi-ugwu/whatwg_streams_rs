//! How the public types behave where their signatures alone do not tell.

mod support;

use support::{run, spawn, timeout};
use whatwg_streams::{ReadableStream, StreamError, StreamResult};

async fn read_all<T: Send + 'static>(stream: ReadableStream<T>) -> StreamResult<Vec<T>> {
    let reader = stream.get_reader();
    let mut chunks = Vec::new();
    while let Some(chunk) = timeout(reader.read()).await? {
        chunks.push(chunk);
    }
    Ok(chunks)
}

mod ready_made_sources {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn from_iterator_accepts_a_collection() {
        run(|| async {
            let set = BTreeSet::from([3, 1, 2]);

            let stream = ReadableStream::from_iterator(set).spawn(spawn);

            assert_eq!(read_all(stream).await, Ok(vec![1, 2, 3]));
        });
    }

    #[test]
    fn from_stream_accepts_unfold() {
        run(|| async {
            let numbers =
                futures::stream::unfold(0, |n| async move { (n < 3).then_some((n, n + 1)) });

            let stream = ReadableStream::from_stream(numbers).spawn(spawn);

            assert_eq!(read_all(stream).await, Ok(vec![0, 1, 2]));
        });
    }

    #[test]
    fn try_from_stream_accepts_try_unfold() {
        run(|| async {
            let numbers = futures::stream::try_unfold(0, |n| async move {
                if n == 2 {
                    return Err(StreamError::from("no more"));
                }
                Ok(Some((n, n + 1)))
            });
            let reader = ReadableStream::try_from_stream(numbers)
                .spawn(spawn)
                .get_reader();

            assert_eq!(timeout(reader.read()).await, Ok(Some(0)));
            assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
            let error = timeout(reader.read()).await.unwrap_err();
            assert_eq!(error.to_string(), "no more");
        });
    }
}
