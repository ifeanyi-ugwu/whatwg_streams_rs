use std::{error::Error, fmt};
use whatwg_streams::{StreamError, impl_stream_error_from};

#[derive(Debug)]
struct Timeout;

impl fmt::Display for Timeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("timed out")
    }
}

impl Error for Timeout {}

#[derive(Debug, PartialEq)]
struct BadRecord(u32);

impl fmt::Display for BadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bad record {}", self.0)
    }
}

impl Error for BadRecord {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&Timeout)
    }
}

impl_stream_error_from!(BadRecord);

/// The error and its sources, as error reporters print them.
fn chain(error: &dyn Error) -> Vec<String> {
    std::iter::successors(Some(error), |&error| error.source())
        .map(ToString::to_string)
        .collect()
}

#[test]
fn error_chain_prints_once() {
    let error = StreamError::from(BadRecord(2));

    assert_eq!(chain(&error), ["bad record 2", "timed out"]);
    let StreamError::Other(wrapped) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(chain(wrapped), ["bad record 2", "timed out"]);
}

#[test]
fn downcast_finds_the_wrapped_error_only() {
    let boxed = StreamError::other_boxed(Box::new(BadRecord(2)));

    assert_eq!(boxed.downcast_ref(), Some(&BadRecord(2)));
    assert!(boxed.downcast_ref::<Timeout>().is_none());
    assert!(StreamError::Closed.downcast_ref::<BadRecord>().is_none());
}
