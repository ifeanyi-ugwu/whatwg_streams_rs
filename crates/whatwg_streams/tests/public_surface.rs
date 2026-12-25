//! How the public types behave where their signatures alone do not tell.

mod support;

use support::{run, spawn, timeout};
use whatwg_streams::{ReadableStream, StreamResult};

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
}
