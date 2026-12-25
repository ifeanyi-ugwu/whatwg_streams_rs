use super::{
    AsyncStreamSource, ByteStream, DefaultStream, IteratorSource, ReadableByteSource,
    ReadableSource, ReadableStream, ReadableStreamDefaultController, StreamError, StreamTypeMarker,
};
use crate::platform::MaybeSend;
use crate::streams::shared::StreamResult;
use crate::streams::{CountQueuingStrategy, QueuingStrategy, Unlocked};
use bytes::Bytes;
use futures::stream::{Stream, TryStream, TryStreamExt};
use std::{future::Future, marker::PhantomData};

// ----------- Builder Pattern Implementation -----------
pub struct ReadableStreamBuilder<T, Source, StreamType = DefaultStream>
where
    T: MaybeSend + 'static,
    StreamType: StreamTypeMarker,
{
    source: Source,
    strategy: crate::platform::BoxedStrategyStatic<T>,
    _phantom: PhantomData<fn() -> (T, StreamType)>,
}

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
    pub fn strategy<S: QueuingStrategy<T> + MaybeSend + 'static>(mut self, s: S) -> Self {
        self.strategy = Box::new(s);
        self
    }

    /// Return stream + future without spawning
    pub fn prepare(
        self,
    ) -> (
        ReadableStream<T, Source, DefaultStream, Unlocked>,
        impl Future<Output = ()>,
    ) {
        ReadableStream::new_inner(self.source, self.strategy)
    }

    /// Hands the stream's task to `spawn_fn` and returns the stream.
    ///
    /// Whatever `spawn_fn` returns is dropped. A spawner whose handle cancels the task on
    /// drop, such as `smol::spawn`, has to detach it:
    /// `.spawn(|task| smol::spawn(task).detach())`.
    pub fn spawn<F, R>(self, spawn_fn: F) -> ReadableStream<T, Source, DefaultStream, Unlocked>
    where
        F: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream, fut) = self.prepare();
        spawn_fn(Box::pin(fut));
        stream
    }

    /// Spawn using a static function reference
    pub fn spawn_ref<F, R>(
        self,
        spawn_fn: &'static F,
    ) -> ReadableStream<T, Source, DefaultStream, Unlocked>
    where
        F: Fn(crate::platform::PlatformFuture<'static, ()>) -> R,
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
            strategy: Box::new(CountQueuingStrategy::new(0)),
            _phantom: PhantomData,
        }
    }

    /// Sets the high-water mark, in bytes. A byte stream always counts bytes, and does not call
    /// the strategy's `size()`.
    ///
    /// The default is 0, which pulls only while a read or a `ready()` is waiting. Above that, the
    /// stream pulls ahead of its reads from `start()` on, until that many bytes are queued.
    pub fn strategy<S: QueuingStrategy<Bytes> + MaybeSend + 'static>(mut self, s: S) -> Self {
        self.strategy = Box::new(s);
        self
    }

    /// Return stream + future without spawning
    pub fn prepare(
        self,
    ) -> (
        ReadableStream<Bytes, Source, ByteStream, Unlocked>,
        impl Future<Output = ()>,
    ) {
        ReadableStream::new_bytes_inner(self.source, self.strategy)
    }

    /// Hands the stream's task to `spawn_fn` and returns the stream.
    ///
    /// Whatever `spawn_fn` returns is dropped. A spawner whose handle cancels the task on
    /// drop, such as `smol::spawn`, has to detach it:
    /// `.spawn(|task| smol::spawn(task).detach())`.
    pub fn spawn<F, R>(self, spawn_fn: F) -> ReadableStream<Bytes, Source, ByteStream, Unlocked>
    where
        F: FnOnce(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream, fut) = self.prepare();
        spawn_fn(Box::pin(fut));
        stream
    }

    /// Spawn using a static spawner function reference
    pub fn spawn_ref<F, R>(
        self,
        spawn_fn: &'static F,
    ) -> ReadableStream<Bytes, Source, ByteStream, Unlocked>
    where
        F: Fn(crate::platform::PlatformFuture<'static, ()>) -> R,
    {
        let (stream, fut) = self.prepare();
        spawn_fn(Box::pin(fut));
        stream
    }
}

// Main ReadableStream impl - default streams
impl<T: MaybeSend + 'static, Source> ReadableStream<T, Source, DefaultStream, Unlocked>
where
    Source: ReadableSource<T>,
{
    /// Returns a builder for this readable stream
    pub fn builder(source: Source) -> ReadableStreamBuilder<T, Source, DefaultStream> {
        ReadableStreamBuilder::new(source)
    }
}

// Shortcut methods on ReadableStream for common cases
impl<T: MaybeSend + 'static>
    ReadableStream<T, IteratorSource<std::vec::IntoIter<T>>, DefaultStream, Unlocked>
{
    /// Create from Vec - shortcut for ReadableStreamBuilder::from_vec()
    pub fn from_vec(
        vec: Vec<T>,
    ) -> ReadableStreamBuilder<T, IteratorSource<std::vec::IntoIter<T>>, DefaultStream> {
        ReadableStreamBuilder::from_vec(vec)
    }
}

impl<T: MaybeSend + 'static, I> ReadableStream<T, IteratorSource<I>, DefaultStream, Unlocked>
where
    I: Iterator<Item = T> + MaybeSend + 'static,
{
    /// Create from Iterator - shortcut for ReadableStreamBuilder::from_iterator()
    pub fn from_iterator(iter: I) -> ReadableStreamBuilder<T, IteratorSource<I>, DefaultStream> {
        ReadableStreamBuilder::from_iterator(iter)
    }
}

impl<T: MaybeSend + 'static, S> ReadableStream<T, AsyncStreamSource<S>, DefaultStream, Unlocked>
where
    S: Stream<Item = T> + Unpin + MaybeSend + 'static,
{
    /// Create from Stream - shortcut for ReadableStreamBuilder::from_stream()
    pub fn from_stream(stream: S) -> ReadableStreamBuilder<T, AsyncStreamSource<S>, DefaultStream> {
        ReadableStreamBuilder::from_stream(stream)
    }
}

impl<T: MaybeSend + 'static, S> ReadableStream<T, TryAsyncStreamSource<S>, DefaultStream, Unlocked>
where
    S: TryStream<Ok = T> + Unpin + MaybeSend + 'static,
    S::Error: Into<StreamError>,
{
    /// Create from a fallible stream - shortcut for
    /// [`ReadableStreamBuilder::try_from_stream`]
    pub fn try_from_stream(
        stream: S,
    ) -> ReadableStreamBuilder<T, TryAsyncStreamSource<S>, DefaultStream> {
        ReadableStreamBuilder::try_from_stream(stream)
    }
}

// Byte streams
impl<Source> ReadableStream<Bytes, Source, ByteStream, Unlocked>
where
    Source: ReadableByteSource,
{
    /// Returns a builder for byte streams. The source is not pulled until a reader asks, unless
    /// [`strategy`](ReadableStreamBuilder::strategy) sets a high-water mark.
    pub fn builder_bytes(source: Source) -> ReadableStreamBuilder<Bytes, Source, ByteStream> {
        ReadableStreamBuilder::new_bytes(source)
    }
}

// Convenience constructors as static methods on the builder
impl<T: MaybeSend + 'static>
    ReadableStreamBuilder<T, IteratorSource<std::vec::IntoIter<T>>, DefaultStream>
{
    /// Create a builder from a Vec
    ///
    /// Items are taken only while a read or a `ready()` is waiting. [`strategy`](Self::strategy)
    /// can set a high-water mark above 0, which takes that many ahead of the reads.
    ///
    /// The stream closes along with its last item.
    pub fn from_vec(vec: Vec<T>) -> Self {
        Self::on_demand(IteratorSource {
            iter: vec.into_iter(),
        })
    }
}

impl<T: MaybeSend + 'static, I> ReadableStreamBuilder<T, IteratorSource<I>, DefaultStream>
where
    I: Iterator<Item = T> + MaybeSend + 'static,
{
    /// Create a builder from an Iterator
    ///
    /// Items are taken only while a read or a `ready()` is waiting. [`strategy`](Self::strategy)
    /// can set a high-water mark above 0, which takes that many ahead of the reads.
    ///
    /// The stream closes along with its last item if the iterator's `size_hint()` then says that none
    /// are left. Otherwise the read after the last item finds the end. `next()` is not called to find
    /// out early, because it may block or have effects.
    pub fn from_iterator(iter: I) -> Self {
        Self::on_demand(IteratorSource { iter })
    }
}

impl<T: MaybeSend + 'static, S> ReadableStreamBuilder<T, AsyncStreamSource<S>, DefaultStream>
where
    S: Stream<Item = T> + Unpin + MaybeSend + 'static,
{
    /// Create a builder from a Stream
    ///
    /// Items are taken only while a read or a `ready()` is waiting. [`strategy`](Self::strategy)
    /// can set a high-water mark above 0, which takes that many ahead of the reads.
    pub fn from_stream(stream: S) -> Self {
        Self::on_demand(AsyncStreamSource { stream })
    }
}

impl<T: MaybeSend + 'static, S> ReadableStreamBuilder<T, TryAsyncStreamSource<S>, DefaultStream>
where
    S: TryStream<Ok = T> + Unpin + MaybeSend + 'static,
    S::Error: Into<StreamError>,
{
    /// Create a builder from a fallible stream. `Ok` items become chunks. The first
    /// `Err` item errors the stream with that error, and chunks still queued are
    /// discarded.
    ///
    /// [`from_stream`](Self::from_stream) passes each item through as a chunk, `Err`
    /// items included.
    ///
    /// Items are taken only while a read or a `ready()` is waiting. [`strategy`](Self::strategy)
    /// can set a high-water mark above 0, which takes that many ahead of the reads.
    pub fn try_from_stream(stream: S) -> Self {
        Self::on_demand(TryAsyncStreamSource { stream })
    }
}

/// The source behind [`ReadableStream::try_from_stream`].
pub struct TryAsyncStreamSource<S: MaybeSend + 'static> {
    stream: S,
}

impl<S, T: MaybeSend + 'static> ReadableSource<T> for TryAsyncStreamSource<S>
where
    S: TryStream<Ok = T> + Unpin + MaybeSend + 'static,
    S::Error: Into<StreamError>,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<T>,
    ) -> StreamResult<()> {
        match self.stream.try_next().await.map_err(Into::into)? {
            Some(item) => controller.enqueue(item),
            None => controller.close(),
        }
    }
}
