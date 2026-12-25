//! Streams for one thread. They share their state through an [`Rc`](std::rc::Rc), and nothing in them has
//! to be `Send`: not the chunks, the sources, the sinks or the transformers, nor their futures.
//!
//! The module has every name that the root of the crate has, except the macro. A program that uses only
//! these streams imports from here:
//!
//! ```
//! use std::rc::Rc;
//! use whatwg_streams::local::ReadableStream;
//!
//! # use tokio::task::{LocalSet, spawn_local};
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! # LocalSet::new().run_until(async {
//! let stream = ReadableStream::from_vec(vec![Rc::new(1)]).spawn(spawn_local);
//!
//! assert_eq!(stream.get_reader().read().await, Ok(Some(Rc::new(1))));
//! # }).await;
//! # }
//! ```
//!
//! The examples in the documentation of the items below import from the root of the crate. They work here
//! with `whatwg_streams::local` in its place.
//!
//! Import the names one by one, or import the module and write `local::ReadableStream`. A file with both
//! `use whatwg_streams::*` and `use whatwg_streams::local::*` compiles only until another crate in the
//! build turns on `send`: the root then has the same names, and each use of one is ambiguous. Import the
//! macro, which is at the root, by its name.
//!
//! # With both features on
//!
//! The strategies, [`BackpressureMode`], [`DefaultStream`], [`ByteStream`] and [`FromByteSlice`] are the
//! same items as at the root. All the others are types and traits of their own, and a function
//! that takes a `whatwg_streams::ReadableStream` does not take a `whatwg_streams::local::ReadableStream`.
//!
//! A `whatwg_streams::StreamError` converts into the [`StreamError`] of this module, so `?` works on it in
//! a local source, sink or transformer. [`downcast_ref`](StreamError::downcast_ref) still finds the error
//! inside. There is no conversion the other way, because the error inside may not be `Send`.

#[cfg(feature = "send")]
mod from_send;
mod platform;
#[path = "streams/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod streams;

pub use streams::*;

pub use crate::{
    BackpressureMode, ByteLengthQueuingStrategy, ByteStream, Bytes, BytesMut, CountQueuingStrategy,
    DefaultStream, FromByteSlice, QueuingStrategy, bytes,
};
