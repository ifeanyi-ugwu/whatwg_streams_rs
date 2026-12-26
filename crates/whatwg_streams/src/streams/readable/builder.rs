use super::super::platform::{BoxedStrategy, MaybeSend, MaybeSync, PlatformFuture};
use super::super::shared::debug_by_name;
use super::{
    ByteStream, DefaultStream, ReadableByteSource, ReadableSource, ReadableStream, StreamError,
    StreamTypeMarker,
    sources::{AsyncStreamSource, IteratorSource, TryAsyncStreamSource},
};
use crate::common::{ByteLengthQueuingStrategy, CountQueuingStrategy, QueuingStrategy};
use bytes::Bytes;
use futures::stream::{Stream, TryStream};
use std::{future::Future, marker::PhantomData};

/// Sets up a [`ReadableStream`], which [`spawn`](Self::spawn) or [`prepare`](Self::prepare) makes.
///
/// [`ReadableStream::builder`], [`ReadableStream::builder_bytes`] and the `from_*` constructors return
/// it.
#[must_use = "the stream does not exist until `spawn` or `prepare` makes it"]
pub struct ReadableStreamBuilder<T, Source, StreamType = DefaultStream>
where
    T: MaybeSend + 'static,
    StreamType: StreamTypeMarker,
{
    source: Source,
    strategy: BoxedStrategy<T>,
    _phantom: PhantomData<fn() -> (T, StreamType)>,
}

debug_by_name!([T: MaybeSend + 'static, Source, K: StreamTypeMarker] ReadableStreamBuilder<T, Source, K>);

impl<T: MaybeSend + 'static, Source> ReadableStreamBuilder<T, Source, DefaultStream>
where
    Source: ReadableSource<T>,
{
    fn new(source: Source) -> Self {
        Self {
            source,
            strategy: Box::new(CountQueuingStrategy::new(1)),
            _phantom: PhantomData,
        }
    }

    /// For the ready-made sources. As with the spec's `ReadableStream.from`, the mark is 0.
    fn on_demand(source: Source) -> Self {
        Self::new(source).strategy(CountQueuingStrategy::new(0))
    }

    /// Sets the high-water mark and how chunks are measured against it.
    ///
    /// The default counts chunks. Its mark is 1 for [`builder`](ReadableStream::builder), and 0 for
    /// the `from_*` and `try_from_*` constructors.
    pub fn strategy<S: QueuingStrategy<T> + MaybeSend + MaybeSync + 'static>(
        mut self,
        s: S,
    ) -> Self {
        self.strategy = Box::new(s);
        self
    }

    /// Return stream + future without spawning
    pub fn prepare(self) -> (ReadableStream<T>, impl Future<Output = ()>) {
        ReadableStream::new_inner(self.source, self.strategy)
    }

    /// Hands the stream's task to `spawn_fn` and returns the stream.
    ///
    /// Whatever `spawn_fn` returns is dropped. A spawner whose handle cancels the task on
    /// drop, such as `smol::spawn`, has to detach it:
    /// `.spawn(|task| smol::spawn(task).detach())`.
    ///
    /// The task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn<F, R>(self, spawn_fn: F) -> ReadableStream<T>
    where
        F: FnOnce(PlatformFuture<'static, ()>) -> R,
    {
        let (stream, fut) = self.prepare();
        spawn_fn(Box::pin(fut));
        stream
    }
}

// Byte stream builder - specialized for Bytes
impl<Source> ReadableStreamBuilder<Bytes, Source, ByteStream>
where
    Source: ReadableByteSource,
{
    fn new_bytes(source: Source) -> Self {
        Self {
            source,
            strategy: Box::new(ByteLengthQueuingStrategy::new(0)),
            _phantom: PhantomData,
        }
    }

    /// Sets the high-water mark, in bytes. A byte stream takes this in place of a strategy, because it
    /// always counts bytes.
    ///
    /// The default is 0, which pulls only while a read or a `ready()` is waiting. Above that, the
    /// stream pulls ahead of its reads from `start()` on, until that many bytes are queued.
    pub fn high_water_mark(mut self, bytes: usize) -> Self {
        self.strategy = Box::new(ByteLengthQueuingStrategy::new(bytes));
        self
    }

    /// Return stream + future without spawning
    pub fn prepare(self) -> (ReadableStream<Bytes, ByteStream>, impl Future<Output = ()>) {
        ReadableStream::new_bytes_inner(self.source, self.strategy.high_water_mark())
    }

    /// Hands the stream's task to `spawn_fn` and returns the stream.
    ///
    /// Whatever `spawn_fn` returns is dropped. A spawner whose handle cancels the task on
    /// drop, such as `smol::spawn`, has to detach it:
    /// `.spawn(|task| smol::spawn(task).detach())`.
    ///
    /// The task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn<F, R>(self, spawn_fn: F) -> ReadableStream<Bytes, ByteStream>
    where
        F: FnOnce(PlatformFuture<'static, ()>) -> R,
    {
        let (stream, fut) = self.prepare();
        spawn_fn(Box::pin(fut));
        stream
    }
}

// Main ReadableStream impl - default streams
impl<T: MaybeSend + 'static> ReadableStream<T> {
    /// Returns a builder for this readable stream
    pub fn builder<Source: ReadableSource<T>>(source: Source) -> ReadableStreamBuilder<T, Source> {
        ReadableStreamBuilder::new(source)
    }

    /// Returns a builder for a stream of the items of a `Vec`.
    ///
    /// Items are taken only while a read or a `ready()` is waiting.
    /// [`strategy`](ReadableStreamBuilder::strategy) can set a high-water mark above 0, which takes
    /// that many ahead of the reads.
    ///
    /// The stream closes along with its last item. The stream of an empty `Vec` closes only when it is
    /// read, or when a `ready()` waits. A [`pipe_to`](ReadableStream::pipe_to) into a destination that
    /// never has room does neither, and stays pending.
    pub fn from_vec(vec: Vec<T>) -> ReadableStreamBuilder<T, impl ReadableSource<T>> {
        ReadableStreamBuilder::on_demand(IteratorSource {
            iter: vec.into_iter(),
        })
    }

    /// Returns a builder for a stream of the items of an iterator, or of anything that turns into
    /// one, such as a collection or a range.
    ///
    /// Items are taken only while a read or a `ready()` is waiting.
    /// [`strategy`](ReadableStreamBuilder::strategy) can set a high-water mark above 0, which takes
    /// that many ahead of the reads.
    ///
    /// The stream closes along with its last item if the iterator's `size_hint()` then says that none
    /// are left. Otherwise the read after the last item finds the end. `next()` is not called to find
    /// out early, because it may block or have effects. A stream of nothing closes only when it is read,
    /// or when a `ready()` waits.
    pub fn from_iterator<I>(iter: I) -> ReadableStreamBuilder<T, impl ReadableSource<T>>
    where
        I: IntoIterator<Item = T>,
        I::IntoIter: MaybeSend + 'static,
    {
        ReadableStreamBuilder::on_demand(IteratorSource {
            iter: iter.into_iter(),
        })
    }

    /// Returns a builder for a stream of the items of a [`Stream`].
    ///
    /// Items are taken only while a read or a `ready()` is waiting.
    /// [`strategy`](ReadableStreamBuilder::strategy) can set a high-water mark above 0, which takes
    /// that many ahead of the reads.
    pub fn from_stream<S>(stream: S) -> ReadableStreamBuilder<T, impl ReadableSource<T>>
    where
        S: Stream<Item = T> + MaybeSend + 'static,
    {
        ReadableStreamBuilder::on_demand(AsyncStreamSource::new(stream))
    }

    /// Returns a builder for a stream of the `Ok` items of a fallible stream. The first `Err` item
    /// errors the stream with that error, and chunks still queued are discarded.
    ///
    /// [`from_stream`](Self::from_stream) passes each item through as a chunk, `Err` items included.
    ///
    /// Items are taken only while a read or a `ready()` is waiting.
    /// [`strategy`](ReadableStreamBuilder::strategy) can set a high-water mark above 0, which takes
    /// that many ahead of the reads.
    pub fn try_from_stream<S>(stream: S) -> ReadableStreamBuilder<T, impl ReadableSource<T>>
    where
        S: TryStream<Ok = T> + MaybeSend + 'static,
        S::Error: Into<StreamError>,
    {
        ReadableStreamBuilder::on_demand(TryAsyncStreamSource::new(stream))
    }
}

// Byte streams
impl ReadableStream<Bytes, ByteStream> {
    /// Returns a builder for byte streams. The source is not pulled until a reader asks, unless
    /// [`high_water_mark`](ReadableStreamBuilder::high_water_mark) says otherwise.
    pub fn builder_bytes<Source: ReadableByteSource>(
        source: Source,
    ) -> ReadableStreamBuilder<Bytes, Source, ByteStream> {
        ReadableStreamBuilder::new_bytes(source)
    }
}
