//! WHATWG Streams implementation for Rust
//!
//! This crate provides an implementation of the WHATWG Streams Standard in Rust.
//!
//! ## Features
//!
//! | Feature | Streams | What they hold |
//! |---|---|---|
//! | `send` (default) | at the root of the crate | state in an `Arc`; sources, sinks and chunks are `Send` |
//! | `local` | in `whatwg_streams::local` | state in an `Rc`; nothing has to be `Send` |
//!
//! The features do not exclude each other. With both on, a program has both kinds of stream, and
//! the documentation of `whatwg_streams::local` says which types they share. With neither on, the
//! crate does not compile.
//!
//! ## Spawning
//!
//! Each stream is driven by a task, which `spawn` hands to a function of your
//! choice. The function's return value is dropped: a handle that cancels its task
//! on drop, such as `smol::Task`, has to be detached.
//!
//! ## Setup
//!
//! For streams that can move between threads:
//!
//! ```toml
//! [dependencies]
//! whatwg_streams = "0.1.0-alpha.12"
//! ```
//!
//! For streams that stay on one thread, as in WebAssembly or a `LocalSet`:
//!
//! ```toml
//! [dependencies]
//! whatwg_streams = { version = "0.1.0-alpha.12", default-features = false, features = ["local"] }
//! ```

#![warn(missing_debug_implementations)]

#[cfg(not(any(feature = "send", feature = "local")))]
compile_error!(
    "whatwg_streams has no streams without a feature. Enable `send` (the default) for \
     `whatwg_streams::ReadableStream`, or `local` for `whatwg_streams::local::ReadableStream`."
);

mod common;
#[cfg(feature = "local")]
pub mod local;
#[cfg(feature = "send")]
mod send;

pub use common::{
    BackpressureMode, ByteLengthQueuingStrategy, ByteStream, CountQueuingStrategy, DefaultStream,
    FromByteSlice, QueuingStrategy,
};
#[cfg(feature = "send")]
pub use send::*;

// Byte streams surface `Bytes`/`BytesMut` in their public API (reads yield `Bytes`,
// enqueue takes `impl Into<Bytes>`, `read_owned` transfers a `BytesMut`). Re-exporting
// the crate lets downstream code name those types without taking a separate,
// version-matched dependency on `bytes`.
pub use bytes::{self, Bytes, BytesMut};

// The examples in the crate name the root types. With `local` alone there are none, and a hidden line
// gives the name `whatwg_streams` to `whatwg_streams::local`. The README cannot hide a line, so
// `crates/local_tests` runs its examples on the `local` types.

#[cfg(all(doctest, feature = "send"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// The items are at the root of the crate:
///
/// ```
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
/// use whatwg_streams::ReadableStream;
/// ```
///
/// The modules that define them are private:
///
/// ```compile_fail,E0603
/// use whatwg_streams::send::ReadableStream;
/// ```
#[cfg(doctest)]
struct ModulesArePrivate;

/// The streams at the root hold only chunks that are `Send`:
///
/// ```compile_fail,E0277
/// # use std::rc::Rc;
/// use whatwg_streams::ReadableStream;
///
/// let stream = ReadableStream::from_vec(vec![Rc::new(1)]).prepare();
/// ```
///
/// Those of `local` hold any chunk:
///
/// ```
/// # use std::rc::Rc;
/// use whatwg_streams::local::ReadableStream;
///
/// let stream = ReadableStream::from_vec(vec![Rc::new(1)]).prepare();
/// ```
///
/// They stay on one thread, whatever the chunk:
///
/// ```compile_fail,E0277
/// use whatwg_streams::local::ReadableStream;
///
/// let (stream, _task) = ReadableStream::from_vec(vec![1]).prepare();
/// std::thread::spawn(move || drop(stream));
/// ```
///
/// ```
/// use whatwg_streams::ReadableStream;
///
/// let (stream, _task) = ReadableStream::from_vec(vec![1]).prepare();
/// std::thread::spawn(move || drop(stream));
/// ```
#[cfg(all(doctest, feature = "send", feature = "local"))]
struct FlavoursDifferInSend;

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
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
/// # use whatwg_streams::ReadableStream;
/// ReadableStream::from_vec(vec![1]).spawn(drop);
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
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
#[cfg(all(doctest, feature = "send"))]
struct ErrorMacroTakesOwnTypes;

/// The same holds for the form for `local`:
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
/// impl_stream_error_from!(local: ParseFailed);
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
/// impl_stream_error_from!(local: std::num::ParseIntError);
/// ```
#[cfg(all(doctest, feature = "local"))]
struct LocalErrorMacroTakesOwnTypes;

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
