//! What `streams` needs that differs between the two features. `send/platform.rs` has the same names.

use super::streams::StreamError;
use std::{
    cell::{RefCell, RefMut},
    error::Error,
    fmt,
    future::Future,
    io,
    pin::Pin,
};

pub use futures::future::LocalBoxFuture as PlatformFuture;
pub use std::rc::Rc as SharedPtr;

/// A [`RefCell`] with the `lock` of `send`'s mutex. No second thread can reach the state of these streams, and
/// a call that comes back into a locked one panics instead of hanging.
#[derive(Debug, Default)]
pub struct Mutex<T>(RefCell<T>);

impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Self(RefCell::new(value))
    }

    pub fn lock(&self) -> RefMut<'_, T> {
        self.0.borrow_mut()
    }
}

pub trait MaybeSend {}
impl<T> MaybeSend for T {}

pub trait MaybeSync {}
impl<T> MaybeSync for T {}

pub type PlatformBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
pub type PlatformBoxFutureStatic<T> = PlatformBoxFuture<'static, T>;

pub type BoxedStrategy<T> = Box<dyn crate::common::QueuingStrategy<T>>;

pub type DynError = dyn Error;

/// Turns a `crate::StreamError`, or an `io::Error` that holds one or that [`io_error`] made of a state, into
/// the `StreamError` of these streams. Any other error comes back as it is.
pub fn unwrap_stream_error(e: Box<DynError>) -> Box<DynError> {
    let e = match e.downcast::<io::Error>() {
        Ok(e) => match e.get_ref().and_then(|inner| inner.downcast_ref::<State>()) {
            Some(&state) => return Box::new(StreamError::from(state)),
            None => e,
        },
        Err(e) => e,
    };
    #[cfg(feature = "send")]
    let e = super::from_send::convert(e);
    e
}

/// An `io::Error` that [`unwrap_stream_error`] turns back into the same state. A `StreamError` is not `Send`
/// and cannot go inside, so an [`Other`](StreamError::Other) keeps only its message.
pub fn io_error(kind: io::ErrorKind, e: StreamError) -> io::Error {
    match State::of(&e) {
        Some(state) => io::Error::new(kind, state),
        None => io::Error::new(kind, e.to_string()),
    }
}

/// The error that a caller wrapped, also if it was wrapped as a `crate::StreamError` first.
pub fn wrapped_error(e: &DynError) -> &(dyn Error + 'static) {
    #[cfg(feature = "send")]
    if let Some(e) = e.downcast_ref::<crate::OtherError>() {
        return e.wrapped();
    }
    e
}

/// Defines [`State`], a `Send` copy of each variant of `StreamError` that holds nothing from user code.
/// `State::of` matches every variant, so a new one does not compile until it is listed or excluded.
macro_rules! states {
    ($($name:ident),*) => {
        #[derive(Clone, Copy)]
        enum State {
            $($name,)*
            InvalidArgument(&'static str),
        }

        impl State {
            fn of(e: &StreamError) -> Option<Self> {
                match e {
                    $(StreamError::$name => Some(Self::$name),)*
                    StreamError::InvalidArgument(problem) => Some(Self::InvalidArgument(problem)),
                    StreamError::Other(_) => None,
                }
            }
        }

        impl From<State> for StreamError {
            fn from(state: State) -> Self {
                match state {
                    $(State::$name => Self::$name,)*
                    State::InvalidArgument(problem) => Self::InvalidArgument(problem),
                }
            }
        }
    };
}

states!(
    Canceled,
    Aborted,
    Closing,
    Closed,
    DestinationClosed,
    Errored,
    Terminated,
    WritableDropped,
    ReaderReleased,
    WriterReleased,
    TaskDropped
);

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&StreamError::from(*self), f)
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&StreamError::from(*self), f)
    }
}

impl Error for State {}
