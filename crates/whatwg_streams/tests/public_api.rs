//! Names every item the crate exports, so that one which is renamed or no longer exported fails to
//! compile here.

use whatwg_streams::{
    AbortController, AbortSignal, BackpressureMode, ByobRequest, ByteLengthQueuingStrategy,
    ByteStream, Bytes, BytesMut, CountQueuingStrategy, DefaultStream, FromByteSlice,
    IdentityTransformer, OtherError, PipeBuilder, QueuingStrategy, ReadableByteSource,
    ReadableByteStreamController, ReadableSource, ReadableStream, ReadableStreamBYOBReader,
    ReadableStreamBuilder, ReadableStreamDefaultController, ReadableStreamDefaultReader,
    StreamError, StreamPipeOptions, StreamResult, StreamTypeMarker, TeeBuilder, TransformStream,
    TransformStreamBuilder, TransformStreamDefaultController, Transformer, WritableSink,
    WritableStream, WritableStreamBuilder, WritableStreamDefaultController,
    WritableStreamDefaultWriter,
};

struct Source;

impl ReadableSource<u32> for Source {}

impl ReadableByteSource for Source {}

struct Sink;

impl WritableSink<u32> for Sink {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Ok(())
    }
}

fn is_named<T>() {}

#[test]
fn every_type_is_exported() {
    is_named::<ReadableStream<u32>>();
    is_named::<ReadableStream<Bytes, ByteStream>>();
    is_named::<ReadableStreamBuilder<u32, Source>>();
    is_named::<ReadableStreamBuilder<Bytes, Source, ByteStream>>();
    is_named::<ReadableStreamDefaultController<u32>>();
    is_named::<ReadableByteStreamController>();
    is_named::<ReadableStreamDefaultReader<u32, DefaultStream>>();
    is_named::<ReadableStreamBYOBReader>();
    is_named::<ByobRequest>();
    is_named::<DefaultStream>();
    is_named::<ByteStream>();
    is_named::<PipeBuilder<u32, u32>>();
    is_named::<StreamPipeOptions>();
    is_named::<TeeBuilder<u32>>();
    is_named::<BackpressureMode>();

    is_named::<WritableStream<u32>>();
    is_named::<WritableStreamBuilder<u32, Sink>>();
    is_named::<WritableStreamDefaultController>();
    is_named::<WritableStreamDefaultWriter<u32>>();

    is_named::<TransformStream<u32, u32>>();
    is_named::<TransformStreamBuilder<u32, u32, IdentityTransformer<u32>>>();
    is_named::<TransformStreamDefaultController<u32>>();
    is_named::<IdentityTransformer<u32>>();

    is_named::<CountQueuingStrategy>();
    is_named::<ByteLengthQueuingStrategy>();
    is_named::<AbortController>();
    is_named::<AbortSignal>();
    is_named::<StreamError>();
    is_named::<OtherError>();
    is_named::<BytesMut>();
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
