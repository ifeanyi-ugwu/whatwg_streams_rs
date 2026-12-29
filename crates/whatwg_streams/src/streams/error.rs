use super::platform::{
    DynError, MaybeSend, MaybeSync, SharedPtr, io_error, unwrap_stream_error, wrapped_error,
};
use std::{error::Error, fmt};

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
    /// A pipe stopped because its destination is closing or closed. The pipe returns this, and cancels
    /// its source with it. A transform whose readable side was that source passes it on to its writer.
    DestinationClosed,
    /// The stream failed earlier. A controller's calls return this. The error it failed with is what
    /// the reader or the writer gets.
    Errored,
    /// The writable side of a transform fails with this once the transformer has called
    /// [`terminate`](super::TransformStreamDefaultController::terminate).
    Terminated,
    /// The readable side of a transform ends with this if the writable side was
    /// dropped without a `close()`.
    WritableDropped,
    /// The reader was released or dropped while the call was waiting. A read that fails with this has taken
    /// nothing: the chunk goes to whoever reads the stream next.
    ReaderReleased,
    /// The writer was released or dropped during a wait of its `ready()` or `closed()`. The stream goes on
    /// with the writes it has accepted.
    WriterReleased,
    /// A call was given a value it cannot take. The text says which and why.
    InvalidArgument(&'static str),
    /// The task that drives the stream ended early: it panicked, or it was dropped by its runtime or by
    /// the function given to `spawn`. A stream that had already failed keeps its earlier error.
    ///
    /// A panic gives this error only where panics unwind. With `panic = "abort"`, a native program
    /// ends instead. `wasm32-unknown-unknown` aborts by default, and there a call waiting on the
    /// stream never finishes.
    TaskDropped,
    /// An error from a source, a sink, a transformer or a caller.
    /// [`downcast_ref`](Self::downcast_ref) returns it with its own type.
    Other(OtherError),
}

/// The error inside [`StreamError::Other`].
///
/// It displays, and reports a [`source`](Error::source), exactly as the wrapped error does.
#[derive(Clone)]
pub struct OtherError(pub(crate) SharedPtr<DynError>);

impl OtherError {
    /// The wrapped error, if it is an `E`. [`StreamError::downcast_ref`] does the same without a match.
    pub fn downcast_ref<E: Error + 'static>(&self) -> Option<&E> {
        self.wrapped().downcast_ref()
    }

    pub(crate) fn wrapped(&self) -> &(dyn Error + 'static) {
        wrapped_error(&*self.0)
    }
}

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
        std::ptr::addr_eq(self.wrapped(), other.wrapped())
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
    pub fn other_boxed(e: Box<DynError>) -> Self {
        match unwrap_stream_error(e).downcast::<StreamError>() {
            Ok(e) => *e,
            Err(e) => match e.downcast::<OtherError>() {
                Ok(e) => StreamError::Other(*e),
                Err(e) => StreamError::Other(OtherError(e.into())),
            },
        }
    }

    /// The error inside [`Other`](Self::Other), if it is an `E`.
    ///
    /// Pipes, tees and transforms pass errors on as they are, so this finds a source's error at the
    /// far end of a pipeline. It looks at the wrapped error alone and not at its
    /// [`source`](Error::source).
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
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
            StreamError::Other(e) => e.downcast_ref(),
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

/// `Canceled`, `Closing`, `Closed`, `DestinationClosed` and `TaskDropped` become
/// [`ErrorKind::BrokenPipe`](std::io::ErrorKind::BrokenPipe). A wrapped `io::Error` keeps its
/// [`ErrorKind`](std::io::ErrorKind), and every other `StreamError` becomes
/// [`ErrorKind::Other`](std::io::ErrorKind::Other).
///
/// The kind does not say which end failed. `AsyncRead` also gives `BrokenPipe` when the task of the
/// stream it reads ended early, and the data is then incomplete.
///
/// `Interrupted` and `WouldBlock` become `Other`: a stream stays errored, so a caller
/// that retries on either would never stop.
///
/// The result holds a `whatwg_streams::StreamError`, which
/// [`get_ref`](std::io::Error::get_ref) returns, and converting it back gives that same
/// error.
///
/// A `whatwg_streams::local::StreamError` is not `Send`, which `io::Error` requires. A state,
/// such as `Closed`, still converts back into the same state of a
/// `local::StreamError`. An `Other` keeps only its kind and message.
impl From<StreamError> for std::io::Error {
    fn from(e: StreamError) -> Self {
        use std::io::ErrorKind;

        let kind = match &e {
            StreamError::Canceled
            | StreamError::Closing
            | StreamError::Closed
            | StreamError::DestinationClosed
            | StreamError::TaskDropped => ErrorKind::BrokenPipe,
            _ => match e.downcast_ref::<std::io::Error>().map(Self::kind) {
                None | Some(ErrorKind::Interrupted | ErrorKind::WouldBlock) => ErrorKind::Other,
                Some(kind) => kind,
            },
        };
        io_error(kind, e)
    }
}

impl From<Box<DynError>> for StreamError {
    fn from(e: Box<DynError>) -> Self {
        StreamError::other_boxed(e)
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Canceled => write!(f, "Stream operation was canceled"),
            StreamError::Aborted => write!(f, "Stream was aborted"),
            StreamError::Closing => write!(f, "Stream is closing"),
            StreamError::Closed => write!(f, "Stream is closed"),
            StreamError::DestinationClosed => {
                write!(f, "The destination of the pipe is closing or closed")
            }
            StreamError::Errored => write!(f, "Stream has failed"),
            StreamError::Terminated => write!(f, "Transform stream was terminated"),
            StreamError::WritableDropped => write!(
                f,
                "The writable side of the transform stream was dropped without being closed"
            ),
            StreamError::ReaderReleased => {
                write!(f, "The reader was released before the call was over")
            }
            StreamError::WriterReleased => {
                write!(f, "The writer was released before the wait was over")
            }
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
    fn test_mixed_error_handling() {
        fn might_fail_json() -> Result<(), Box<DynError>> {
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
