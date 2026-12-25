//! The sources behind the `from_*` constructors of a `ReadableStream`.

use super::super::platform::MaybeSend;
use super::super::shared::StreamResult;
use super::{ReadableSource, ReadableStreamDefaultController, StreamError};
use futures::{
    future::poll_fn,
    stream::{Stream, StreamExt, TryStream},
};
use std::pin::Pin;

pub(super) struct IteratorSource<I: MaybeSend + 'static> {
    pub(super) iter: I,
}

impl<I: MaybeSend + 'static, T: MaybeSend + 'static> ReadableSource<T> for IteratorSource<I>
where
    I: Iterator<Item = T> + MaybeSend + 'static,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<T>,
    ) -> StreamResult<()> {
        let Some(item) = self.iter.next() else {
            return controller.close();
        };
        controller.enqueue(item)?;
        // Closing now, if the iterator can tell, spares the reader another read to find the end.
        // Calling `next()` to find out could block, with this item still undelivered.
        if self.iter.size_hint().1 == Some(0) {
            controller.close()?;
        }
        Ok(())
    }
}

/// Boxed because the source moves in and out of its calls, which a stream that is not `Unpin` cannot do
/// once it has been polled.
pub(super) struct AsyncStreamSource<S>(Pin<Box<S>>);

impl<S> AsyncStreamSource<S> {
    pub(super) fn new(stream: S) -> Self {
        Self(Box::pin(stream))
    }
}

impl<S, T: MaybeSend + 'static> ReadableSource<T> for AsyncStreamSource<S>
where
    S: Stream<Item = T> + MaybeSend + 'static,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<T>,
    ) -> StreamResult<()> {
        match self.0.next().await {
            Some(item) => controller.enqueue(item),
            None => controller.close(),
        }
    }
}

/// Boxed for the same reason as an [`AsyncStreamSource`].
pub(super) struct TryAsyncStreamSource<S>(Pin<Box<S>>);

impl<S> TryAsyncStreamSource<S> {
    pub(super) fn new(stream: S) -> Self {
        Self(Box::pin(stream))
    }
}

impl<S, T: MaybeSend + 'static> ReadableSource<T> for TryAsyncStreamSource<S>
where
    S: TryStream<Ok = T> + MaybeSend + 'static,
    S::Error: Into<StreamError>,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<T>,
    ) -> StreamResult<()> {
        let next = poll_fn(|cx| self.0.as_mut().try_poll_next(cx)).await;
        match next.transpose().map_err(Into::into)? {
            Some(item) => controller.enqueue(item),
            None => controller.close(),
        }
    }
}
