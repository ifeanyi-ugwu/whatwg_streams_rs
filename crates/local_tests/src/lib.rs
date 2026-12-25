//! `whatwg_streams::local` under the name `whatwg_streams`, for tests and examples that import from the root
//! of the crate.

pub use streams::local::*;

/// The macro in its form for `local`.
#[macro_export]
macro_rules! impl_stream_error_from {
    ($($error_type:ty),* $(,)?) => {
        $crate::__streams::impl_stream_error_from!(local: $($error_type),*);
    };
}

#[doc(hidden)]
pub use streams as __streams;

#[cfg(doctest)]
#[doc = include_str!("../../whatwg_streams/README.md")]
struct ReadmeDoctests;
