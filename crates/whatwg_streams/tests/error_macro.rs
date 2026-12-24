//! `impl_stream_error_from!` expands in this crate, which sees only the public API, as a
//! downstream crate does.

use std::{error::Error, fmt};
use whatwg_streams::{StreamError, impl_stream_error_from};

#[derive(Debug)]
struct ParseFailed;

impl fmt::Display for ParseFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("parse failed")
    }
}

impl Error for ParseFailed {}

impl_stream_error_from!(ParseFailed);

#[test]
fn macro_impl_converts_through_question_mark() {
    fn parse() -> Result<(), StreamError> {
        Err(ParseFailed)?;
        Ok(())
    }

    let error = parse().unwrap_err();

    assert_eq!(error.to_string(), "parse failed");
    let source = error.source().expect("the wrapped error is the source");
    assert!(source.is::<ParseFailed>(), "source: {source:?}");
}
