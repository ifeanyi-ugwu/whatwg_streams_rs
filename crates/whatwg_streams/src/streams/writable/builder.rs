use super::super::platform::{BoxedStrategy, MaybeSend, MaybeSync, PlatformFuture};
use super::super::shared::debug_by_name;
use super::{WritableSink, WritableStream};
use crate::common::{CountQueuingStrategy, QueuingStrategy};
use std::future::Future;
use std::marker::PhantomData;

/// Sets up a [`WritableStream`], which [`spawn`](Self::spawn) or [`prepare`](Self::prepare) makes.
/// [`WritableStream::builder`] returns it.
#[must_use = "the stream does not exist until `spawn` or `prepare` makes it"]
pub struct WritableStreamBuilder<T, Sink>
where
    T: MaybeSend + 'static,
    Sink: WritableSink<T> + 'static,
{
    sink: Sink,
    strategy: BoxedStrategy<T>,
    _phantom: PhantomData<fn() -> T>,
}

debug_by_name!([T: MaybeSend + 'static, Sink: WritableSink<T> + 'static] WritableStreamBuilder<T, Sink>);

impl<T: MaybeSend + 'static, Sink> WritableStreamBuilder<T, Sink>
where
    Sink: WritableSink<T> + 'static,
{
    fn new(sink: Sink) -> Self {
        Self {
            sink,
            strategy: Box::new(CountQueuingStrategy::new(1)),
            _phantom: PhantomData,
        }
    }

    /// Sets how much a writer can write ahead of the sink. The default is one chunk.
    pub fn strategy<S: QueuingStrategy<T> + MaybeSend + MaybeSync + 'static>(
        mut self,
        s: S,
    ) -> Self {
        self.strategy = Box::new(s);
        self
    }

    /// Return stream + future without spawning
    pub fn prepare(self) -> (WritableStream<T>, impl Future<Output = ()>) {
        WritableStream::new_inner(self.sink, self.strategy)
    }

    /// Hands the stream's task to `spawn_fn` and returns the stream.
    ///
    /// Whatever `spawn_fn` returns is dropped. A spawner whose handle cancels the task on
    /// drop, such as `smol::spawn`, has to detach it:
    /// `.spawn(|task| smol::spawn(task).detach())`.
    ///
    /// The task is a `Pin<Box<dyn Future<Output = ()> + Send>>`, without the `Send` for the streams
    /// of `local`.
    pub fn spawn<F, R>(self, spawn_fn: F) -> WritableStream<T>
    where
        F: FnOnce(PlatformFuture<'static, ()>) -> R,
    {
        let (stream, fut) = self.prepare();
        spawn_fn(Box::pin(fut));
        stream
    }
}

impl<T: MaybeSend + 'static> WritableStream<T> {
    /// Returns a builder for this writable stream
    pub fn builder<Sink: WritableSink<T>>(sink: Sink) -> WritableStreamBuilder<T, Sink> {
        WritableStreamBuilder::new(sink)
    }
}
