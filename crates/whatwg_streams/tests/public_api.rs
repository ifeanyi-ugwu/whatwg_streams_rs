//! Names every item the crate exports, so that one which is renamed or no longer exported fails to
//! compile here.

use std::fmt::Debug;
use whatwg_streams::{
    AbortController, AbortSignal, BackpressureMode, ByobRequest, ByteLengthQueuingStrategy,
    ByteStream, Bytes, BytesMut, CountQueuingStrategy, DefaultStream, FromByteSlice,
    IdentityTransformer, OtherError, PipeBuilder, QueuingStrategy, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamBYOBReader,
    ReadableStreamBuilder, ReadableStreamDefaultController, ReadableStreamDefaultReader,
    StreamError, StreamPipeOptions, StreamResult, StreamTypeMarker, TeeBuilder, TeeCancelReasons,
    TransformStream, TransformStreamBuilder, TransformStreamDefaultController, Transformer,
    TryEnqueueError, WritableSink, WritableStream, WritableStreamBuilder,
    WritableStreamDefaultController, WritableStreamDefaultWriter, impl_stream_error_from,
};

/// Not `Debug`, as chunks, sources and sinks often are not.
#[derive(Clone)]
struct Chunk;

struct Source;

impl ReadableSource<Chunk> for Source {}

impl ReadableByteSource for Source {}

struct Sink;

impl WritableSink<Chunk> for Sink {
    async fn write(
        &mut self,
        _chunk: Chunk,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Ok(())
    }
}

fn is_debug<T: Debug>() {}

#[test]
fn every_type_is_exported_and_debug() {
    is_debug::<ReadableStream<Chunk>>();
    is_debug::<ReadableStream<Bytes, ByteStream>>();
    is_debug::<ReadableStreamBuilder<Chunk, Source>>();
    is_debug::<ReadableStreamBuilder<Bytes, Source, ByteStream>>();
    is_debug::<ReadableStreamDefaultController<Chunk>>();
    is_debug::<ReadableByteStreamController>();
    is_debug::<ReadableStreamDefaultReader<Chunk, DefaultStream>>();
    is_debug::<ReadableStreamBYOBReader>();
    is_debug::<ByobRequest>();
    is_debug::<DefaultStream>();
    is_debug::<ByteStream>();
    is_debug::<PipeBuilder<Chunk, Chunk>>();
    is_debug::<StreamPipeOptions>();
    is_debug::<TeeBuilder<Chunk>>();
    is_debug::<TeeCancelReasons>();
    is_debug::<BackpressureMode>();

    is_debug::<WritableStream<Chunk>>();
    is_debug::<WritableStreamBuilder<Chunk, Sink>>();
    is_debug::<WritableStreamDefaultController>();
    is_debug::<WritableStreamDefaultWriter<Chunk>>();
    is_debug::<TryEnqueueError<Chunk>>();

    is_debug::<TransformStream<Chunk, Chunk>>();
    is_debug::<TransformStreamBuilder<Chunk, Chunk, IdentityTransformer<Chunk>>>();
    is_debug::<TransformStreamDefaultController<Chunk>>();
    is_debug::<IdentityTransformer<Chunk>>();

    is_debug::<CountQueuingStrategy>();
    is_debug::<ByteLengthQueuingStrategy>();
    is_debug::<AbortController>();
    is_debug::<AbortSignal>();
    is_debug::<StreamError>();
    is_debug::<OtherError>();
    is_debug::<BytesMut>();
}

#[test]
fn every_trait_is_exported() {
    fn strategy<T, S: QueuingStrategy<T>>() {}
    fn kind<K: StreamTypeMarker>() {}
    fn from_byte_slice<T: FromByteSlice>() {}
    fn transformer<I, O, X: Transformer<I, O>>()
    where
        I: Send + 'static,
        O: Send + 'static,
    {
    }

    strategy::<Bytes, ByteLengthQueuingStrategy>();
    kind::<ByteStream>();
    from_byte_slice::<Bytes>();
    transformer::<u32, u32, IdentityTransformer<u32>>();
}

#[test]
fn the_bytes_crate_is_exported() {
    let _: whatwg_streams::bytes::Bytes = Bytes::new();
}

#[test]
fn the_error_macro_is_exported() {
    #[derive(Debug)]
    struct ParseError;

    impl std::fmt::Display for ParseError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("not a number")
        }
    }

    impl std::error::Error for ParseError {}

    impl_stream_error_from!(ParseError);

    assert_eq!(StreamError::from(ParseError).to_string(), "not a number");
}
