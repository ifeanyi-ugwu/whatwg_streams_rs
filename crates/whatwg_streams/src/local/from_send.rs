use super::streams::{OtherError, StreamError};
use std::{error::Error, io, rc::Rc};

/// Each state becomes the state of the same name, and an error from user code keeps its type and its
/// identity.
impl From<crate::StreamError> for StreamError {
    fn from(e: crate::StreamError) -> Self {
        match e {
            crate::StreamError::Canceled => Self::Canceled,
            crate::StreamError::Aborted => Self::Aborted,
            crate::StreamError::Closing => Self::Closing,
            crate::StreamError::Closed => Self::Closed,
            crate::StreamError::DestinationClosed => Self::DestinationClosed,
            crate::StreamError::Errored => Self::Errored,
            crate::StreamError::Terminated => Self::Terminated,
            crate::StreamError::WritableDropped => Self::WritableDropped,
            crate::StreamError::ReaderReleased => Self::ReaderReleased,
            crate::StreamError::WriterReleased => Self::WriterReleased,
            crate::StreamError::InvalidArgument(problem) => Self::InvalidArgument(problem),
            crate::StreamError::TaskDropped => Self::TaskDropped,
            crate::StreamError::Other(e) => Self::Other(OtherError(Rc::new(e))),
        }
    }
}

/// See [`unwrap_stream_error`](super::platform::unwrap_stream_error).
pub fn convert(e: Box<dyn Error>) -> Box<dyn Error> {
    let e: Box<dyn Error> = match e.downcast::<io::Error>() {
        Ok(e) if e.get_ref().is_some_and(|e| e.is::<crate::StreamError>()) => {
            Box::new(crate::StreamError::from(*e))
        }
        Ok(e) => e,
        Err(e) => e,
    };
    match e.downcast::<crate::StreamError>() {
        Ok(e) => Box::new(StreamError::from(*e)),
        Err(e) => e,
    }
}
