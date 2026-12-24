mod support;

use futures::stream;
use std::io;
use support::{run, spawn, timeout};
use whatwg_streams::{ReadableStream, StreamError};

#[test]
fn io_error_conversion_keeps_kind_and_message() {
    let original = io::Error::new(io::ErrorKind::UnexpectedEof, "truncated frame");

    let converted = io::Error::from(StreamError::from(original));

    assert_eq!(converted.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(converted.to_string(), "truncated frame");
}

#[cfg(feature = "send")]
#[test]
fn io_error_conversion_keeps_the_source() {
    use std::error::Error;

    let original = io::Error::new(io::ErrorKind::UnexpectedEof, "truncated frame");

    let converted = io::Error::from(StreamError::from(original));

    let source = converted.source().expect("the wrapped error is the source");
    let source = source
        .downcast_ref::<io::Error>()
        .expect("the source is the original io::Error");
    assert_eq!(source.kind(), io::ErrorKind::UnexpectedEof);
    let stream_error = converted
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<StreamError>());
    assert!(stream_error.is_some(), "inner: {:?}", converted.get_ref());
}

#[test]
fn io_error_from_a_stream_state_has_kind_other() {
    let converted = io::Error::from(StreamError::TaskDropped);

    assert_eq!(converted.kind(), io::ErrorKind::Other);
    assert_eq!(converted.to_string(), StreamError::TaskDropped.to_string());
}

#[test]
fn io_error_conversion_drops_retryable_kinds() {
    for kind in [io::ErrorKind::Interrupted, io::ErrorKind::WouldBlock] {
        let original = io::Error::new(kind, "stream failed");

        let converted = io::Error::from(StreamError::from(original));

        assert_eq!(converted.kind(), io::ErrorKind::Other);
    }
}

#[test]
fn try_from_stream_errors_stream() {
    run(|| async {
        let items = stream::iter([
            Ok(1),
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "peer reset")),
            Ok(2),
        ]);
        let stream = ReadableStream::try_from_stream(items).spawn(spawn);
        let (_lock, reader) = stream.get_reader().unwrap();

        assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
        let error = timeout(reader.read()).await.unwrap_err();
        assert_eq!(error.to_string(), "peer reset");
        assert_eq!(timeout(reader.read()).await, Err(error.clone()));
        assert_eq!(timeout(reader.closed()).await, Err(error));
    });
}

#[test]
fn try_from_stream_closes_when_the_stream_ends() {
    run(|| async {
        let items = stream::iter([Ok::<_, StreamError>(1), Ok(2)]);
        let stream = ReadableStream::try_from_stream(items).spawn(spawn);
        let (_lock, reader) = stream.get_reader().unwrap();

        assert_eq!(timeout(reader.read()).await, Ok(Some(1)));
        assert_eq!(timeout(reader.read()).await, Ok(Some(2)));
        assert_eq!(timeout(reader.read()).await, Ok(None));
    });
}
