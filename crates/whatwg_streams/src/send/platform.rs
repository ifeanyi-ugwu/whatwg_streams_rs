//! What `streams` needs that differs between the two features. `local/platform.rs` has the same names.

use super::streams::StreamError;
use std::{error::Error, future::Future, io, pin::Pin};

pub use futures::future::BoxFuture as PlatformFuture;
pub use parking_lot::Mutex;
pub use std::sync::Arc as SharedPtr;

pub trait MaybeSend: Send {}
impl<T: Send> MaybeSend for T {}

pub trait MaybeSync: Sync {}
impl<T: Sync> MaybeSync for T {}

pub type PlatformBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type PlatformBoxFutureStatic<T> = PlatformBoxFuture<'static, T>;

pub type BoxedStrategy<T> = Box<dyn crate::common::QueuingStrategy<T> + Send + Sync>;

pub type DynError = dyn Error + Send + Sync;

/// Takes a `StreamError` out of an `io::Error` that holds one. Any other error comes back as it is.
pub fn unwrap_stream_error(e: Box<DynError>) -> Box<DynError> {
    match e.downcast::<io::Error>() {
        Ok(e) if e.get_ref().is_some_and(|inner| inner.is::<StreamError>()) => {
            match e.into_inner() {
                Some(inner) => inner,
                None => unreachable!("get_ref() returned the inner error"),
            }
        }
        Ok(e) => e,
        Err(e) => e,
    }
}

/// An `io::Error` that holds the error itself, so that [`unwrap_stream_error`] finds it.
pub fn io_error(kind: io::ErrorKind, e: StreamError) -> io::Error {
    io::Error::new(kind, e)
}

/// The error that a caller wrapped.
pub fn wrapped_error(e: &DynError) -> &(dyn Error + 'static) {
    e
}
