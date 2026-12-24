mod support;

use std::{error::Error, io};
use whatwg_streams::StreamError;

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
