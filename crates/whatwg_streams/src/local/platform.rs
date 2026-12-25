//! What `streams` needs that differs between the two features. `send/platform.rs` has the same names.

use super::streams::StreamError;
use std::{error::Error, future::Future, io, pin::Pin};

pub use futures::future::LocalBoxFuture as PlatformFuture;
pub use std::rc::Rc as SharedPtr;

pub trait MaybeSend {}
impl<T> MaybeSend for T {}

pub trait MaybeSync {}
impl<T> MaybeSync for T {}

pub type PlatformBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
pub type PlatformBoxFutureStatic<T> = PlatformBoxFuture<'static, T>;

pub type BoxedStrategy<T> = Box<dyn crate::common::QueuingStrategy<T>>;

pub type DynError = dyn Error;

/// Turns a `crate::StreamError`, or an `io::Error` that holds one, into the `StreamError` of these streams.
/// Any other error comes back as it is. An `io::Error` cannot hold a `StreamError` that is not `Send`.
pub fn unwrap_stream_error(e: Box<DynError>) -> Box<DynError> {
    #[cfg(feature = "send")]
    let e = super::from_send::convert(e);
    e
}

/// An `io::Error` with the message of the error, which is not `Send` and cannot go inside.
pub fn io_error(kind: io::ErrorKind, e: StreamError) -> io::Error {
    io::Error::new(kind, e.to_string())
}

/// The error that a caller wrapped, also if it was wrapped as a `crate::StreamError` first.
pub fn wrapped_error(e: &DynError) -> &(dyn Error + 'static) {
    #[cfg(feature = "send")]
    if let Some(e) = e.downcast_ref::<crate::OtherError>() {
        return e.wrapped();
    }
    e
}
