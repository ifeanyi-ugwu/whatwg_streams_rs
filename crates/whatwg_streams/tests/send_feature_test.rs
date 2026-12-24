//! Each feature's builder accepts that feature's own spawn function. Under `send`,
//! `support::spawn` requires a `Send` future, and a stream task that lost `Send` would not
//! compile here.

mod support;

use whatwg_streams::ReadableStream;

async fn reads_every_chunk() {
    let stream = ReadableStream::from_vec(vec![1, 2, 3]).spawn(support::spawn);
    let (_, reader) = stream.get_reader().unwrap();

    let mut result = Vec::new();
    while let Some(val) = support::timeout(reader.read()).await.unwrap() {
        result.push(val);
    }

    assert_eq!(result, vec![1, 2, 3]);
}

#[cfg(feature = "send")]
#[test]
fn test_send_feature_with_tokio_spawn() {
    support::run(reads_every_chunk);
}

#[cfg(feature = "local")]
#[test]
fn test_local_feature_with_spawn_local() {
    support::run(reads_every_chunk);
}
