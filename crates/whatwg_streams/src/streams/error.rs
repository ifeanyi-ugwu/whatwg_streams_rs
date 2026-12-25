use crate::platform::{MaybeSend, MaybeSync, SharedPtr};
use std::{error::Error, fmt};

#[cfg(feature = "send")]
type DynError = dyn Error + Send + Sync;
#[cfg(feature = "local")]
type DynError = dyn Error;

/// Why a stream, or a call on one, failed.
///
/// A stream keeps the first error it fails with, and later reads, writes and `closed()` return a
/// clone of it. Two [`Other`](Self::Other) errors are equal only if they are clones of the same one,
/// whatever their messages say.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamError {
    /// The readable side of a transform was cancelled without a reason, or dropped. Its writable
    /// side fails with this.
    Canceled,
    /// The stream or the pipe was aborted, and no reason was given. An abort with a reason fails
    /// with that reason instead.
    Aborted,
    /// The stream takes nothing more, because its `close()` has been called.
    Closing,
    /// The stream has closed.
    Closed,
    /// The stream failed earlier. A controller's calls return this. The error it failed with is what
    /// the reader or the writer gets.
    Errored,
    /// The writable side of a transform fails with this once the transformer has called
    /// [`terminate`](crate::TransformStreamDefaultController::terminate).
    Terminated,
    /// The readable side of a transform ends with this if the writable side was
    /// dropped without a `close()`.
    WritableDropped,
    /// A call was given a value it cannot take. The text says which and why.
    InvalidArgument(&'static str),
    /// The task that drives the stream panicked, or its runtime dropped it.
    TaskDropped,
    /// An error from a source, a sink, a transformer or a caller.
    /// [`downcast_ref`](Self::downcast_ref) returns it with its own type.
    Other(OtherError),
}

/// The error inside [`StreamError::Other`].
///
/// It displays, and reports a [`source`](Error::source), exactly as the wrapped error does.
#[derive(Clone)]
pub struct OtherError(SharedPtr<DynError>);

impl fmt::Debug for OtherError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for OtherError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Error for OtherError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.source()
    }
}

impl PartialEq for OtherError {
    fn eq(&self, other: &Self) -> bool {
        // Comparing messages would make different errors equal when they read the same.
        SharedPtr::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for OtherError {}

impl StreamError {
    /// Wrap any error type into `StreamError`
    ///
    /// A `StreamError` comes back as it is, also from inside an [`io::Error`](std::io::Error).
    /// Any kind that the `io::Error` had of its own is then lost.
    pub fn other<E>(e: E) -> Self
    where
        E: Error + MaybeSend + MaybeSync + 'static,
    {
        Self::other_boxed(Box::new(e))
    }

    /// Wrap a boxed error. Treats a `StreamError` as [`other`](Self::other) does.
    #[cfg(feature = "send")]
    pub fn other_boxed(e: Box<dyn Error + Send + Sync>) -> Self {
        let e = match e.downcast::<std::io::Error>() {
            Ok(e) if e.get_ref().is_some_and(|inner| inner.is::<StreamError>()) => {
                match e.into_inner() {
                    Some(inner) => inner,
                    None => unreachable!("get_ref() returned the inner error"),
                }
            }
            Ok(e) => e,
            Err(e) => e,
        };
        match e.downcast::<StreamError>() {
            Ok(e) => *e,
            Err(e) => match e.downcast::<OtherError>() {
                Ok(e) => StreamError::Other(*e),
                Err(e) => StreamError::Other(OtherError(e.into())),
            },
        }
    }

    /// Wrap a boxed error. Treats a `StreamError` as [`other`](Self::other) does.
    #[cfg(feature = "local")]
    pub fn other_boxed(e: Box<dyn Error>) -> Self {
        match e.downcast::<StreamError>() {
            Ok(e) => *e,
            Err(e) => match e.downcast::<OtherError>() {
                Ok(e) => StreamError::Other(*e),
                Err(e) => StreamError::Other(OtherError(e.into())),
            },
        }
    }

    /// An `io::Error` of the given kind that holds this error, or its message under `local`.
    pub(crate) fn into_io_error(self, kind: std::io::ErrorKind) -> std::io::Error {
        #[cfg(feature = "send")]
        let payload = self;
        #[cfg(feature = "local")]
        let payload = self.to_string();
        std::io::Error::new(kind, payload)
    }

    /// The error inside [`Other`](Self::Other), if it is an `E`.
    ///
    /// Pipes, tees and transforms pass errors on as they are, so this finds a source's error at the
    /// far end of a pipeline. It looks at the wrapped error alone and not at its
    /// [`source`](Error::source).
    ///
    /// ```
    /// use std::io;
    /// use whatwg_streams::StreamError;
    ///
    /// let error = StreamError::from(io::Error::from(io::ErrorKind::TimedOut));
    ///
    /// let retry = error
    ///     .downcast_ref::<io::Error>()
    ///     .is_some_and(|error| error.kind() == io::ErrorKind::TimedOut);
    /// assert!(retry);
    /// ```
    pub fn downcast_ref<E: Error + 'static>(&self) -> Option<&E> {
        match self {
            StreamError::Other(OtherError(inner)) => inner.downcast_ref(),
            _ => None,
        }
    }
}

impl From<&str> for StreamError {
    fn from(s: &str) -> Self {
        #[derive(Debug)]
        struct SimpleError(String);
        impl fmt::Display for SimpleError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
        impl Error for SimpleError {}
        StreamError::other(SimpleError(s.to_string()))
    }
}

impl From<String> for StreamError {
    fn from(s: String) -> Self {
        StreamError::from(s.as_str())
    }
}

impl From<std::io::Error> for StreamError {
    fn from(e: std::io::Error) -> Self {
        StreamError::other(e)
    }
}

/// Keeps the [`ErrorKind`](std::io::ErrorKind) of a wrapped `io::Error`; every other
/// `StreamError` becomes [`ErrorKind::Other`](std::io::ErrorKind::Other).
///
/// `Interrupted` and `WouldBlock` become `Other`: a stream stays errored, so a caller
/// that retries on either would never stop.
///
/// Under `send` the result holds the `StreamError`, which
/// [`get_ref`](std::io::Error::get_ref) returns, and converting it back gives that same
/// error. Under `local` a `StreamError` is not `Send`, which `io::Error` requires, so only
/// the kind and the message are kept.
impl From<StreamError> for std::io::Error {
    fn from(e: StreamError) -> Self {
        let kind = e
            .downcast_ref::<std::io::Error>()
            .map_or(std::io::ErrorKind::Other, std::io::Error::kind);
        let kind = match kind {
            std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock => {
                std::io::ErrorKind::Other
            }
            kind => kind,
        };
        e.into_io_error(kind)
    }
}

#[cfg(feature = "send")]
impl From<Box<dyn Error + Send + Sync>> for StreamError {
    fn from(e: Box<dyn Error + Send + Sync>) -> Self {
        StreamError::other_boxed(e)
    }
}

#[cfg(feature = "local")]
impl From<Box<dyn Error>> for StreamError {
    fn from(e: Box<dyn Error>) -> Self {
        StreamError::other_boxed(e)
    }
}

/// Implements `From<E> for StreamError` for each listed error type, so `?` converts
/// it inside a source, sink or transformer.
///
/// It takes only error types of your own crate, because Rust allows this implementation in no other.
/// `std::io::Error` converts already. Convert the other errors of the standard library, and those of
/// other crates, with [`StreamError::other`]:
///
/// ```
/// use whatwg_streams::{StreamError, StreamResult};
///
/// fn parse(text: &str) -> StreamResult<u32> {
///     text.parse().map_err(StreamError::other)
/// }
/// ```
///
/// With a type of your own:
///
/// ```
/// use whatwg_streams::{StreamError, impl_stream_error_from};
///
/// #[derive(Debug)]
/// struct ParseFailed;
///
/// impl std::fmt::Display for ParseFailed {
///     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
///         f.write_str("parse failed")
///     }
/// }
///
/// impl std::error::Error for ParseFailed {}
///
/// impl_stream_error_from!(ParseFailed);
///
/// let error = StreamError::from(ParseFailed);
/// assert_eq!(error.to_string(), "parse failed");
/// ```
#[macro_export]
macro_rules! impl_stream_error_from {
    ($($error_type:ty),* $(,)?) => {
        $(
            impl From<$error_type> for $crate::StreamError {
                fn from(e: $error_type) -> Self {
                    $crate::StreamError::other(e)
                }
            }
        )*
    };
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Canceled => write!(f, "Stream operation was canceled"),
            StreamError::Aborted => write!(f, "Stream was aborted"),
            StreamError::Closing => write!(f, "Stream is closing"),
            StreamError::Closed => write!(f, "Stream is closed"),
            StreamError::Errored => write!(f, "Stream has failed"),
            StreamError::Terminated => write!(f, "Transform stream was terminated"),
            StreamError::WritableDropped => write!(
                f,
                "The writable side of the transform stream was dropped without being closed"
            ),
            StreamError::InvalidArgument(problem) => f.write_str(problem),
            StreamError::TaskDropped => write!(f, "Stream task was dropped"),
            StreamError::Other(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl Error for StreamError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            StreamError::Other(err) => err.source(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_conversions_work() {
        let _: StreamError = "error message".into();
        let _: StreamError = String::from("error").into();

        let io_err = std::io::Error::other("io error");
        let _: StreamError = io_err.into();

        #[derive(Debug)]
        struct CustomError;
        impl fmt::Display for CustomError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "custom error")
            }
        }
        impl Error for CustomError {}

        let _: StreamError = StreamError::other(CustomError);
    }

    #[test]
    fn test_question_mark_propagates() {
        fn returns_stream_error() -> Result<(), StreamError> {
            Err("stream error".into())
        }

        // Verify that `?` propagates StreamError through Box<dyn Error>
        fn propagate() -> Result<(), Box<dyn Error>> {
            returns_stream_error()?;
            Ok(())
        }

        let result = propagate();
        assert!(result.is_err(), "StreamError should propagate via ?");
    }

    #[test]
    fn test_macro_usage_example() -> Result<(), Box<dyn Error>> {
        #[derive(Debug)]
        struct UserCustomError(String);
        impl fmt::Display for UserCustomError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "User error: {}", self.0)
            }
        }
        impl Error for UserCustomError {}

        impl_stream_error_from!(UserCustomError);

        fn user_function() -> Result<(), StreamError> {
            fn might_fail() -> Result<(), UserCustomError> {
                Err(UserCustomError("something went wrong".to_string()))
            }
            might_fail()?; // works via macro
            Ok(())
        }

        assert!(user_function().is_err());
        Ok(())
    }

    #[test]
    fn test_mixed_error_handling() {
        #[cfg(feature = "local")]
        fn might_fail_json() -> Result<(), Box<dyn Error>> {
            Err("json parse error".into())
        }

        #[cfg(feature = "send")]
        fn might_fail_json() -> Result<(), Box<dyn Error + Send + Sync>> {
            Err("json parse error".into())
        }

        #[derive(Debug)]
        struct CustomError(String);
        impl fmt::Display for CustomError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
        impl Error for CustomError {}

        fn might_fail_custom() -> Result<(), CustomError> {
            Err(CustomError("custom failure".to_string()))
        }

        // Verify all conversion paths produce StreamError
        fn propagate_all() -> Result<(), StreamError> {
            might_fail_json().map_err(StreamError::other_boxed)?;
            might_fail_custom().map_err(StreamError::other)?;
            might_fail_json()?; // via From<Box<dyn Error>>
            Ok(())
        }

        // The first map_err should convert and propagate
        let result = propagate_all();
        assert!(result.is_err(), "mixed error handling should propagate");
    }
}
