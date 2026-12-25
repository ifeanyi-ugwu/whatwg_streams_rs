//! The sources behind the `from_*` constructors of a `ReadableStream`.

use super::{ReadableSource, ReadableStreamDefaultController, StreamError};
use crate::platform::MaybeSend;
use crate::streams::shared::StreamResult;
use futures::stream::{Stream, StreamExt, TryStream, TryStreamExt};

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

pub(super) struct AsyncStreamSource<S: MaybeSend + 'static> {
    pub(super) stream: S,
}

impl<S: MaybeSend + 'static, T: MaybeSend + 'static> ReadableSource<T> for AsyncStreamSource<S>
where
    S: Stream<Item = T> + Unpin + MaybeSend + 'static,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<T>,
    ) -> StreamResult<()> {
        if let Some(item) = self.stream.next().await {
            controller.enqueue(item)?;
        } else {
            controller.close()?;
        }
        Ok(())
    }
}

pub(super) struct TryAsyncStreamSource<S: MaybeSend + 'static> {
    pub(super) stream: S,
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
