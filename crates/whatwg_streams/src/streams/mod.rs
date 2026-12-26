//! The streams. `send.rs` and `local.rs` each compile this module, beside a `platform` of their own, so a path
//! out of it is relative. Only `crate::common` is the same for both.

use super::platform;

mod byte_source_trait;
mod byte_state;
mod error;
mod readable;
mod shared;
mod transform;
mod writable;

pub use self::{
    byte_source_trait::ReadableByteSource,
    error::{OtherError, StreamError},
    readable::{
        ByobRequest, PipeBuilder, ReadableByteStreamController, ReadableSource, ReadableStream,
        ReadableStreamBYOBReader, ReadableStreamBuilder, ReadableStreamDefaultController,
        ReadableStreamDefaultReader, StreamPipeOptions, StreamTypeMarker, TeeBuilder,
        TeeCancelReasons,
    },
    shared::{AbortController, AbortSignal, StreamResult},
    transform::{
        IdentityTransformer, TransformStream, TransformStreamBuilder,
        TransformStreamDefaultController, Transformer,
    },
    writable::{
        TryEnqueueError, WritableSink, WritableStream, WritableStreamBuilder,
        WritableStreamDefaultController, WritableStreamDefaultWriter,
    },
};
