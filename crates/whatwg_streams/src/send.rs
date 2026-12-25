//! The streams on `Arc`, for any runtime. The crate exports them at its root.

mod platform;
#[path = "streams/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod streams;

pub use streams::*;
