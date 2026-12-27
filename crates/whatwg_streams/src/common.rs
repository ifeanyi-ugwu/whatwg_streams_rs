//! What the `send` and the `local` types have in common. This module is compiled once, whichever of the
//! two features are on.

use bytes::{Bytes, BytesMut};
use std::{rc::Rc, sync::Arc};

/// Measures the chunks of a stream, and says how much of them its queue should hold.
///
/// A stream that is `Send` takes only strategies that are `Send + Sync`. Whoever enqueues a chunk measures
/// it, and two threads can do that at the same time. State of its own goes in an atomic or a `Mutex`.
/// The streams of `whatwg_streams::local` take any strategy.
///
/// A strategy that is chosen at run time goes in a `Box<dyn QueuingStrategy<T> + Send + Sync>`. An `Arc` or
/// an `Rc` gives one strategy, with its state, to several streams.
pub trait QueuingStrategy<T> {
    /// The size of a chunk that is about to be queued. A writable stream queues every chunk. A readable
    /// stream does not queue, or measure, one that goes straight to a waiting read. It measures a chunk
    /// that a dropped read or a pipe puts back and no other read takes, again if it had been measured
    /// before a pipe read it, unless the stream has ended.
    ///
    /// It only measures: how often it is called depends on the readers, so it must give a chunk the
    /// same size each time and have no side effects. It may use the stream that the chunk is for, or
    /// another one.
    ///
    /// A panic in it errors the stream. It comes out of the call that was measuring, such as
    /// `enqueue()` or `write()`, or ends the stream's task if that was.
    fn size(&self, chunk: &T) -> usize;
    /// The queued size at which the stream asks for no more. Read once, when the stream is built.
    fn high_water_mark(&self) -> usize;
}

impl<T, S: QueuingStrategy<T> + ?Sized> QueuingStrategy<T> for Box<S> {
    fn size(&self, chunk: &T) -> usize {
        (**self).size(chunk)
    }

    fn high_water_mark(&self) -> usize {
        (**self).high_water_mark()
    }
}

impl<T, S: QueuingStrategy<T> + ?Sized> QueuingStrategy<T> for Arc<S> {
    fn size(&self, chunk: &T) -> usize {
        (**self).size(chunk)
    }

    fn high_water_mark(&self) -> usize {
        (**self).high_water_mark()
    }
}

impl<T, S: QueuingStrategy<T> + ?Sized> QueuingStrategy<T> for Rc<S> {
    fn size(&self, chunk: &T) -> usize {
        (**self).size(chunk)
    }

    fn high_water_mark(&self) -> usize {
        (**self).high_water_mark()
    }
}

/// Counts chunks: the size of each is 1.
#[derive(Debug, Clone)]
pub struct CountQueuingStrategy {
    high_water_mark: usize,
}

impl CountQueuingStrategy {
    /// `high_water_mark` is a number of chunks.
    pub const fn new(high_water_mark: usize) -> Self {
        Self { high_water_mark }
    }
}

impl<T> QueuingStrategy<T> for CountQueuingStrategy {
    fn size(&self, _chunk: &T) -> usize {
        1
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}

/// Counts bytes, for any chunk that is `AsRef<[u8]>`: `Bytes`, `BytesMut`, `Vec<u8>`, `String`, and the like.
///
/// A byte stream counts bytes already, and takes a mark through
/// `ReadableStreamBuilder::high_water_mark` instead.
#[derive(Debug, Clone)]
pub struct ByteLengthQueuingStrategy {
    high_water_mark: usize,
}

impl ByteLengthQueuingStrategy {
    /// `high_water_mark` is a number of bytes.
    pub const fn new(high_water_mark: usize) -> Self {
        Self { high_water_mark }
    }
}

impl<T: AsRef<[u8]>> QueuingStrategy<T> for ByteLengthQueuingStrategy {
    fn size(&self, chunk: &T) -> usize {
        chunk.as_ref().len()
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}

/// How the tee decides when to pull, when the two branches consume at different rates.
///
/// The spec tee backpressures to the *faster* branch, so a slower branch buffers
/// without bound (in browsers, a pending slow branch can deadlock the faster one). This
/// is a known, discussed limitation — see whatwg/streams #506 (does teeing assume
/// unlimited internal buffering?), #1235 (backpressure should follow the slowest
/// branch), and #1186 (bounded/realtime buffering). The non-spec modes below address it.
///
/// A branch with a high-water mark of 0 never has buffer space. It has demand while a read or a
/// `ready()` is waiting on it, and that counts as space for one chunk.
///
/// The end of the stream needs no space. Once the source has closed, a branch that has taken every
/// chunk ends even if the other one is full. A source that closes only when it is pulled again
/// after its last chunk has not closed yet, and that pull waits for space like any other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackpressureMode {
    /// Matches the behavior of `ReadableStream.prototype.tee()` in the WHATWG Streams spec.
    ///
    /// - Pulls if *either branch* has demand (the faster consumer drives progress).  
    /// - Every pulled chunk is cloned and enqueued into *both* branches.  
    /// - The slower consumer buffers unboundedly (no backpressure limit applied).  
    /// - ⚠️ This can lead to unbounded memory use if one branch lags indefinitely.
    SpecCompliant,

    /// Always pulls if at least one branch is active, ignoring per-branch limits.  
    /// - Ignores backpressure entirely.  
    /// - Every chunk is cloned and sent to all active branches.  
    /// - Can quickly lead to runaway memory usage if consumers stall.  
    /// - ⚠️ Not part of the WHATWG spec — this is a "push at all costs" mode.
    Unbounded,

    /// Both branches must have buffer space before a pull is made.  
    /// - The slowest consumer throttles the entire stream.  
    /// - Prevents unbounded buffering.  
    /// - Sacrifices throughput if one branch is consistently slower.  
    /// - Useful when strict fairness between consumers is required.
    /// - With high-water marks of 0, a chunk is pulled only while both branches are being read.
    SlowestConsumer,

    /// Pulls based on the *combined demand* of both branches.
    /// - A pull is allowed if the sum of buffered items across both branches
    ///   is less than the sum of their individual high-water marks.
    /// - This adapts to per-branch configuration instead of using a fixed
    ///   multiple of a single buffer size.
    /// - Balances throughput and safety by allowing temporary imbalance,
    ///   while preventing total buffer growth from exceeding the combined limit.
    /// - With high-water marks of 0, a branch that holds an unread chunk holds the other one back
    ///   until it has taken that chunk.
    Aggregate,
}

/// The kind of a stream of any chunks.
#[derive(Debug)]
pub struct DefaultStream;

/// The kind of a stream of bytes, which can be read into buffers of the reader's.
#[derive(Debug)]
pub struct ByteStream;

/// A chunk that can be made by copying bytes.
///
/// A `WritableStream` of such chunks is an [`AsyncWrite`](futures::AsyncWrite), and makes one chunk of each write.
/// Implement it for a chunk type of your own to use a stream of them that way:
///
/// ```
/// use whatwg_streams::{Bytes, FromByteSlice};
///
/// struct Frame {
///     payload: Bytes,
/// }
///
/// impl FromByteSlice for Frame {
///     fn from_byte_slice(bytes: &[u8]) -> Self {
///         Self {
///             payload: Bytes::from_byte_slice(bytes),
///         }
///     }
/// }
/// ```
// A bound of `for<'a> From<&'a [u8]>` would leave out `Bytes`, which has only
// `From<&'static [u8]>`, because it takes such a slice without a copy.
pub trait FromByteSlice {
    /// `bytes` is never empty when the stream calls this.
    fn from_byte_slice(bytes: &[u8]) -> Self;
}

impl FromByteSlice for Vec<u8> {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

impl FromByteSlice for Box<[u8]> {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

impl FromByteSlice for Rc<[u8]> {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

impl FromByteSlice for Arc<[u8]> {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

impl FromByteSlice for Bytes {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        Self::copy_from_slice(bytes)
    }
}

impl FromByteSlice for BytesMut {
    fn from_byte_slice(bytes: &[u8]) -> Self {
        bytes.into()
    }
}

/// Implements `From<E> for StreamError` for each listed error type, so `?` converts
/// it inside a source, sink or transformer.
///
/// `impl_stream_error_from!(E)` is for `whatwg_streams::StreamError`, and
/// `impl_stream_error_from!(local: E)` for `whatwg_streams::local::StreamError`. Each form needs the feature
/// that has the type. A program that uses both kinds of stream calls the macro once in each form.
///
/// It takes only error types of your own crate, because Rust allows this implementation in no other.
/// `std::io::Error` converts already. Convert the other errors of the standard library, and those of
/// other crates, with `StreamError::other`:
///
/// ```
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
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
/// use whatwg_streams::impl_stream_error_from;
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
/// # #[cfg(feature = "send")]
/// impl_stream_error_from!(ParseFailed);
/// # #[cfg(feature = "local")]
/// impl_stream_error_from!(local: ParseFailed);
///
/// # #[cfg(feature = "send")]
/// assert!(whatwg_streams::StreamError::from(ParseFailed).downcast_ref::<ParseFailed>().is_some());
/// # #[cfg(feature = "local")]
/// assert!(whatwg_streams::local::StreamError::from(ParseFailed).downcast_ref::<ParseFailed>().is_some());
/// ```
#[macro_export]
macro_rules! impl_stream_error_from {
    (local: $($error_type:ty),* $(,)?) => {
        $(
            impl From<$error_type> for $crate::local::StreamError {
                fn from(e: $error_type) -> Self {
                    $crate::local::StreamError::other(e)
                }
            }
        )*
    };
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

#[cfg(test)]
mod tests {
    use std::{error::Error, fmt};

    #[derive(Debug)]
    struct UserCustomError(String);

    impl fmt::Display for UserCustomError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "User error: {}", self.0)
        }
    }

    impl Error for UserCustomError {}

    #[cfg(feature = "send")]
    impl_stream_error_from!(UserCustomError);
    #[cfg(feature = "local")]
    impl_stream_error_from!(local: UserCustomError);

    fn might_fail() -> Result<(), UserCustomError> {
        Err(UserCustomError("something went wrong".to_string()))
    }

    #[cfg(feature = "send")]
    #[test]
    fn test_macro_usage_example() {
        fn user_function() -> Result<(), crate::StreamError> {
            might_fail()?; // works via macro
            Ok(())
        }

        assert!(user_function().is_err());
    }

    #[cfg(feature = "local")]
    #[test]
    fn test_macro_usage_example_local() {
        fn user_function() -> Result<(), crate::local::StreamError> {
            might_fail()?; // works via macro
            Ok(())
        }

        assert!(user_function().is_err());
    }
}
