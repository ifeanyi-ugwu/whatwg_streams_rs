//! WHATWG Streams implementation for Rust
//!
//! This crate provides an implementation of the WHATWG Streams Standard in Rust.
//!
//! ## Features
//!
//! - **`send` (default)**: Multi-threaded streams using `Arc` (sources, sinks and chunks must be `Send`)
//! - **`local`**: Single-threaded streams using `Rc` (no `Send + Sync` required)
//!
//! ## Spawning
//!
//! Each stream is driven by a task, which `spawn` hands to a function of your
//! choice. The function's return value is dropped: a handle that cancels its task
//! on drop, such as `smol::Task`, has to be detached.
//!
//! ## Examples
//!
//! ### Multi-threaded (default)
//!
//! ```toml
//! [dependencies]
//! whatwg_streams = "0.1.0-alpha.11"
//! ```
//!
//! ### Single-threaded (WASM or LocalSet)
//!
//! ```toml
//! [dependencies]
//! whatwg_streams = { version = "0.1.0-alpha.11", default-features = false, features = ["local"] }
//! ```

#![warn(missing_debug_implementations)]

// Ensure mutual exclusion of features
#[cfg(all(feature = "send", feature = "local"))]
compile_error!(
    "Features 'send' and 'local' are mutually exclusive.\n\
     For multi-threaded: cargo build --features send\n\
     For single-threaded: cargo build --no-default-features --features local"
);

// Ensure at least one feature is enabled
#[cfg(not(any(feature = "send", feature = "local")))]
compile_error!(
    "Must enable either 'send' or 'local' feature.\n\
     For multi-threaded (default): cargo build\n\
     For single-threaded: cargo build --no-default-features --features local"
);

mod platform;
mod streams;

pub use streams::{
    ByteLengthQueuingStrategy, CountQueuingStrategy, QueuingStrategy,
    byte_source_trait::ReadableByteSource,
    error::{OtherError, StreamError},
    readable::{
        BackpressureMode, ByobRequest, ByteStream, DefaultStream, PipeBuilder,
        ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamBYOBReader,
        ReadableStreamBuilder, ReadableStreamDefaultController, ReadableStreamDefaultReader,
        StreamPipeOptions, StreamTypeMarker, TeeBuilder,
    },
    shared::{AbortController, AbortSignal, StreamResult},
    transform::{
        IdentityTransformer, TransformStream, TransformStreamBuilder,
        TransformStreamDefaultController, Transformer,
    },
    writable::{
        FromByteSlice, WritableSink, WritableStream, WritableStreamBuilder,
        WritableStreamDefaultController, WritableStreamDefaultWriter,
    },
};

// Byte streams surface `Bytes`/`BytesMut` in their public API (reads yield `Bytes`,
// enqueue takes `impl Into<Bytes>`, `read_owned` transfers a `BytesMut`). Re-exporting
// the crate lets downstream code name those types without taking a separate,
// version-matched dependency on `bytes`.
pub use bytes::{self, Bytes, BytesMut};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// The items are at the root of the crate:
///
/// ```
/// use whatwg_streams::ReadableStream;
/// ```
///
/// The module that defines them is private:
///
/// ```compile_fail,E0603
/// use whatwg_streams::streams::readable::ReadableStream;
/// ```
#[cfg(doctest)]
struct ModulesArePrivate;

/// A `match` on a mode needs an arm for the modes that may be added:
///
/// ```
/// fn is_bounded(mode: whatwg_streams::BackpressureMode) -> bool {
///     use whatwg_streams::BackpressureMode::*;
///     match mode {
///         SpecCompliant | Unbounded => false,
///         SlowestConsumer | Aggregate => true,
///         _ => unimplemented!(),
///     }
/// }
/// ```
///
/// ```compile_fail,E0004
/// fn is_bounded(mode: whatwg_streams::BackpressureMode) -> bool {
///     use whatwg_streams::BackpressureMode::*;
///     match mode {
///         SpecCompliant | Unbounded => false,
///         SlowestConsumer | Aggregate => true,
///     }
/// }
/// ```
#[cfg(doctest)]
struct BackpressureModeCanGrow;

/// A builder that is dropped makes no stream, and gives a warning:
///
/// ```
/// #![deny(unused_must_use)]
/// # use whatwg_streams::ReadableStream;
/// ReadableStream::from_vec(vec![1]).spawn(drop);
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// # use whatwg_streams::ReadableStream;
/// ReadableStream::from_vec(vec![1]);
/// ```
#[cfg(doctest)]
struct BuildersMustBeUsed;

/// The macro takes an error type of the crate that calls it, and no other:
///
/// ```
/// # use whatwg_streams::impl_stream_error_from;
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
/// ```
///
/// ```compile_fail,E0117
/// # use whatwg_streams::impl_stream_error_from;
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
/// impl_stream_error_from!(std::num::ParseIntError);
/// ```
#[cfg(doctest)]
struct ErrorMacroTakesOwnTypes;

/// Two threads can measure at the same time, so a strategy that counts does it with an atomic:
///
/// ```
/// # use whatwg_streams::{QueuingStrategy, ReadableStream};
/// type Counter = std::sync::atomic::AtomicUsize;
///
/// struct Measured(Counter);
///
/// impl QueuingStrategy<u32> for Measured {
///     fn size(&self, _chunk: &u32) -> usize { 1 }
///     fn high_water_mark(&self) -> usize { 1 }
/// }
///
/// let builder = ReadableStream::from_vec(vec![1]).strategy(Measured(Counter::new(0)));
/// ```
///
/// ```compile_fail,E0277
/// # use whatwg_streams::{QueuingStrategy, ReadableStream};
/// type Counter = std::cell::Cell<usize>;
///
/// struct Measured(Counter);
///
/// impl QueuingStrategy<u32> for Measured {
///     fn size(&self, _chunk: &u32) -> usize { 1 }
///     fn high_water_mark(&self) -> usize { 1 }
/// }
///
/// let builder = ReadableStream::from_vec(vec![1]).strategy(Measured(Counter::new(0)));
/// ```
#[cfg(all(doctest, feature = "send"))]
struct StrategiesAreSync;
