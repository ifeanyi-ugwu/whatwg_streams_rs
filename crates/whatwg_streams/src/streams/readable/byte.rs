use super::super::byte_state::ByteRead;
use super::super::platform::{PlatformBoxFuture, SharedPtr};
use super::super::shared::{REQUESTS_PER_POLL, StreamResult, debug_by_name};
use super::handle::{LockedHandle, ReadableHandle};
use super::reader::PendingRead;
use super::{
    ByteStream, ByteStreamState, CancelRequest, ReadableByteSource, ReadableStream, StreamCommand,
    StreamError,
};
use bytes::{Bytes, BytesMut};
use futures::{
    channel::{
        mpsc::{UnboundedReceiver, unbounded},
        oneshot,
    },
    future::{Either, poll_fn, select},
    pin_mut,
    stream::StreamExt,
};
use std::{
    future::Future,
    task::{Context, Poll},
};

/// What a [`ReadableHandle`] needs to read from a byte stream's state.
pub(super) struct ByteStreamHandle<T> {
    state: SharedPtr<ByteStreamState>,
    /// A `ReadableStream` is generic over its chunks, but a byte stream's are always `Bytes`.
    into_chunk: fn(Bytes) -> T,
    into_bytes: fn(T) -> Bytes,
}

impl<T> ByteStreamHandle<T> {
    pub(super) fn state(&self) -> &SharedPtr<ByteStreamState> {
        &self.state
    }

    pub(super) fn pending(&self, read: ByteRead) -> PendingRead<T> {
        PendingRead::Byte(read, self.into_chunk)
    }

    pub(super) fn chunk(&self, bytes: Bytes) -> T {
        (self.into_chunk)(bytes)
    }

    pub(super) fn unread(&self, chunk: T) {
        self.state.unread((self.into_bytes)(chunk));
    }
}

/// How a [`ReadableByteSource`] puts bytes into its stream, and closes or errors it.
///
/// Each call takes effect before it returns. A clone can be kept outside the source, to push bytes
/// without waiting for `pull()`.
#[derive(Clone)]
pub struct ReadableByteStreamController {
    byte_state: SharedPtr<ByteStreamState>,
}

debug_by_name!(ReadableByteStreamController);

impl ReadableByteStreamController {
    fn new(byte_state: SharedPtr<ByteStreamState>) -> Self {
        Self { byte_state }
    }

    /// How many more bytes the queue can take before it reaches the high-water mark. Negative when
    /// it is over, `Some(0)` once closed, and `None` once errored.
    ///
    /// Bytes handed to a waiting read never count.
    pub fn desired_size(&self) -> Option<isize> {
        self.byte_state.desired_size()
    }

    /// Whether the stream is closing, closed or errored, so that [`enqueue`](Self::enqueue) fails.
    ///
    /// This includes a stream that has been cancelled. A stream that is dropped, or whose reader is, closes
    /// when its task next runs.
    pub fn is_closed_or_errored(&self) -> bool {
        self.byte_state.is_closed_or_errored()
    }

    /// Ends the stream once the queue is empty.
    ///
    /// Until then the bytes in it can still be read, and [`error`](Self::error) and a reader's
    /// `cancel()` still apply. Fails if the stream is already closing, closed or errored.
    pub fn close(&self) -> StreamResult<()> {
        self.byte_state.close()
    }

    /// Adds bytes to the stream, for a waiting read or for the queue.
    ///
    /// `Bytes`, `Vec<u8>` and `&'static [u8]` move in without a copy. Fails once the stream is
    /// closing, closed or errored. Dropping the stream, or the reader it became, closes it too, which
    /// is how a source that pushes from outside `pull()` finds out that nobody is left to read.
    ///
    /// An empty chunk fails with [`StreamError::InvalidArgument`] and changes nothing. After reading
    /// 0 bytes from a file or a socket, call [`close`](Self::close).
    pub fn enqueue(&self, chunk: impl Into<Bytes>) -> StreamResult<()> {
        self.byte_state.enqueue(chunk.into())
    }

    /// Errors the stream and discards the queue. Does nothing if it has already closed or errored.
    pub fn error(&self, error: StreamError) {
        self.byte_state.error(error);
    }

    /// If a [`read_owned`](ReadableStreamBYOBReader::read_owned) is waiting, returns its buffer for
    /// the source to fill directly. Filling it and calling [`ByobRequest::respond`] delivers the
    /// bytes to the reader with no queue copy. Returns `None` when no such read is next in line, and
    /// the source should then [`enqueue`](Self::enqueue) as usual.
    ///
    /// Under a [`tee`](ReadableStream::tee) the buffer is that of a `read_owned` waiting on one of the
    /// branches, while the tee is asking the source for bytes. A source cannot count on getting one,
    /// and has to handle `None`.
    pub fn byob_request(&self) -> Option<ByobRequest> {
        let (read, buffer) = self.byte_state.lend_buffer()?;
        Some(ByobRequest {
            read,
            buffer: Some(buffer),
            byte_state: self.byte_state.clone(),
        })
    }
}

/// A buffer a BYOB reader transferred into the stream, handed to the source to
/// fill directly. Deref/DerefMut expose the writable byte slice, and [`respond`] hands
/// it back to the reader filled.
///
/// Dropping it without responding gives the buffer back to the waiting read. That is not new
/// demand: `pull()` is not called again until another read, or an enqueue, asks for it. A source
/// with nothing to give yet has to [`enqueue`] when it does.
///
/// Do not hold on to it after closing the stream, because the read ends only once it has its buffer
/// back.
///
/// [`respond`]: ByobRequest::respond
/// [`enqueue`]: ReadableByteStreamController::enqueue
pub struct ByobRequest {
    /// The read the buffer belongs to.
    read: u64,
    buffer: Option<BytesMut>,
    byte_state: SharedPtr<ByteStreamState>,
}

debug_by_name!(ByobRequest);

impl ByobRequest {
    /// Hand the filled buffer back to the waiting reader; `n` is the number of
    /// bytes written into it.
    ///
    /// Fails if `n` is 0 or exceeds the buffer length, and the read then keeps waiting with its
    /// buffer. `respond(0)` does not end the stream:
    /// [`close`](ReadableByteStreamController::close) does. After that call 0 is the only count
    /// accepted.
    pub fn respond(mut self, n: usize) -> StreamResult<()> {
        let buffer = self.buffer.take().expect("respond on an active request");
        self.byte_state.respond(self.read, buffer, n)
    }
}

impl std::ops::Deref for ByobRequest {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.buffer.as_ref().expect("active request")
    }
}

impl std::ops::DerefMut for ByobRequest {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.buffer.as_mut().expect("active request")
    }
}

impl Drop for ByobRequest {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            self.byte_state.return_buffer(self.read, buffer);
        }
    }
}

impl ReadableStream<Bytes, ByteStream> {
    pub(crate) fn new_bytes_inner<Source: ReadableByteSource>(
        source: Source,
        high_water_mark: usize,
    ) -> (Self, impl Future<Output = ()>) {
        let (command_tx, command_rx) = unbounded();
        let state = ByteStreamState::new(high_water_mark);
        let controller = ReadableByteStreamController::new(state.clone());
        let task = ByteStreamTask::new(source, state.clone(), command_rx);

        let stream = Self::from_handle(ReadableHandle {
            command_tx,
            controller: SharedPtr::new(controller),
            byte_state: Some(ByteStreamHandle {
                state,
                into_chunk: std::convert::identity,
                into_bytes: std::convert::identity,
            }),
        });

        (stream, task.run())
    }

    /// Turns the stream into a reader that reads into buffers of the caller's.
    /// [`release_lock`](ReadableStreamBYOBReader::release_lock) gives the stream back.
    pub fn get_byob_reader(self) -> ReadableStreamBYOBReader {
        ReadableStreamBYOBReader(LockedHandle::new(self.into_handle()))
    }
}

/// The one reader of a byte stream, which it holds until [`release_lock`](Self::release_lock). It
/// reads into buffers of the caller's. Dropping the reader drops the stream with it.
pub struct ReadableStreamBYOBReader(LockedHandle<Bytes, ByteStream>);

debug_by_name!(ReadableStreamBYOBReader);

impl ReadableStreamBYOBReader {
    /// Waits until the stream has closed and its queue is empty, or returns the error that ended it.
    ///
    /// The future does not borrow the reader. If the reader is released or dropped before the stream has
    /// ended, the future fails with [`StreamError::ReaderReleased`].
    pub fn closed(&self) -> impl Future<Output = StreamResult<()>> + use<> {
        self.0.closed()
    }

    /// Resolves when the next read does not have to wait for the source, as
    /// [`ReadableStreamDefaultReader::ready`](super::ReadableStreamDefaultReader::ready) does.
    /// Waiting here asks the source for bytes, but lends it no buffer to fill, so it gives
    /// [`byob_request`](ReadableByteStreamController::byob_request) nothing to return.
    pub fn ready(&self) -> impl Future<Output = StreamResult<()>> + use<> {
        self.0.ready()
    }

    /// Cancels the stream, as [`ReadableStream::cancel`] does. A read that is waiting returns 0 bytes.
    pub fn cancel(
        &self,
        reason: Option<StreamError>,
    ) -> impl Future<Output = StreamResult<()>> + use<> {
        self.0.cancel(reason)
    }

    /// Read into the front of `buf`, and return how many bytes were written. With a non-empty
    /// `buf`, 0 is the end of the stream.
    ///
    /// The read takes its turn when this is called, and asks the source for bytes if none are queued,
    /// even if the future is polled later or never. Reads get their bytes in the order of the calls.
    ///
    /// Dropping the future before it resolves loses nothing: the next read gets the bytes. With
    /// several reads in flight, a read that already has later bytes keeps them.
    ///
    /// The future can be pending at first even if bytes are queued, and polling it once is no test for
    /// them. A loop of reads lets other tasks run that way.
    ///
    /// The future does not borrow the reader. If the reader is released or dropped before there are bytes
    /// for the read, the read fails with [`StreamError::ReaderReleased`].
    pub fn read<'a>(
        &self,
        buf: &'a mut [u8],
    ) -> impl Future<Output = StreamResult<usize>> + use<'a> {
        let read = (!buf.is_empty()).then(|| self.0.begin_read_bytes(buf.len()));
        async move {
            match read {
                Some(mut read) => poll_fn(|cx| read.poll_read_into(cx, buf)).await,
                None => Ok(0),
            }
        }
    }

    /// Read by transferring an owned buffer into the stream and getting it back
    /// filled — the zero-copy-capable BYOB read.
    ///
    /// Returns the same buffer, cut to the bytes that were read. An empty one is the end of the
    /// stream. When the queue already holds data, it is filled from the queue (one copy,
    /// preserving FIFO order). When the queue is empty, the buffer is handed to the source: a
    /// source that fills it via [`ReadableByteStreamController::byob_request`] and `respond` writes
    /// its bytes straight into this buffer with **no copy**; a source that `enqueue`s instead falls
    /// back to one copy out of the queue.
    ///
    /// `BytesMut` is the transfer unit — Rust's analog of a transferred
    /// `ArrayBuffer`: ownership leaves the caller for the duration and returns
    /// here, so the source can fill it safely across tasks. `freeze()` turns the result into a
    /// chunk for zero-copy onward use:
    ///
    /// ```
    /// # #[cfg(not(feature = "send"))] use ::whatwg_streams::local as whatwg_streams;
    /// # use whatwg_streams::{
    /// #     Bytes, BytesMut, ReadableStreamBYOBReader, StreamResult, WritableStreamDefaultWriter,
    /// # };
    /// async fn forward(
    ///     reader: &ReadableStreamBYOBReader,
    ///     writer: &WritableStreamDefaultWriter<Bytes>,
    /// ) -> StreamResult<()> {
    ///     loop {
    ///         let read = reader.read_owned(BytesMut::zeroed(4096)).await?;
    ///         if read.is_empty() {
    ///             return writer.close().await;
    ///         }
    ///         writer.write(read.freeze()).await?;
    ///     }
    /// }
    /// ```
    ///
    /// The buffer's length bounds how many bytes a single read takes, and its capacity does not
    /// count. A buffer of length 0, such as `BytesMut::with_capacity(n)` returns, fails with
    /// [`StreamError::InvalidArgument`], because an empty result would read as the end of the stream.
    /// `BytesMut::zeroed(n)` has a length of `n`. To read into the same buffer again, give it its
    /// length back first with `buf.resize(n, 0)`, which does not allocate. The buffer keeps its capacity.
    ///
    /// The read takes its turn when this is called, as [`read`](Self::read) does, and the source can be
    /// lent the buffer from then on.
    ///
    /// Dropping the future before it resolves loses the buffer but no bytes: the next read gets
    /// them. With several reads in flight, a read that already has later bytes keeps them, and the
    /// bytes returned this way then arrive after those.
    ///
    /// If the reader cancels the stream while the source is still holding the buffer outside
    /// `pull`, an empty buffer comes back in its place, whether or not the stream had already
    /// closed. A [`tee`](ReadableStream::tee) branch that is cancelled while the source holds its
    /// buffer gets an empty one back even from inside `pull`.
    pub fn read_owned(
        &self,
        buf: BytesMut,
    ) -> impl Future<Output = StreamResult<BytesMut>> + use<> {
        let read = if buf.is_empty() {
            Err(StreamError::InvalidArgument(
                "read_owned() fills the length of its buffer, which is 0; use BytesMut::zeroed(n)",
            ))
        } else {
            Ok(ByteRead::owned(self.0.byte_stream().clone(), buf))
        };
        async move {
            let mut read = read?;
            poll_fn(|cx| read.poll_read_owned(cx)).await
        }
    }

    /// Gives the stream back, for another reader, a pipe or a tee.
    ///
    /// A read that still waits for bytes fails with [`StreamError::ReaderReleased`], and the bytes go to
    /// whoever has the stream next. One that has its bytes returns them, or puts them back when it is
    /// dropped.
    pub fn release_lock(self) -> ReadableStream<Bytes, ByteStream> {
        ReadableStream::from_handle(self.0.release())
    }
}

/// Drives `start()` or `pull()` until it settles or `cancel` is dropped, whichever is first.
///
/// Returning on cancel drops the source's future, which gives up its borrow of the source. That is
/// what lets the task call `source.cancel()` without waiting for a stuck `start()` or `pull()`.
/// Cancellation is checked first, so a call that fails at the same moment cannot win.
async fn unless_cancelled(
    call: impl Future<Output = StreamResult<()>>,
    cancel: oneshot::Receiver<()>,
) -> StreamResult<()> {
    pin_mut!(call);
    match select(cancel, call).await {
        Either::Left(_) => Ok(()),
        Either::Right((result, _)) => result,
    }
}

/// Owns the source and calls it. Reads and controller calls act on the shared state directly, so
/// they never wait for this task.
struct ByteStreamTask<Source> {
    state: SharedPtr<ByteStreamState>,
    command_rx: UnboundedReceiver<StreamCommand<Bytes>>,

    /// Absent while a `source_call` or the `cancel_call` has it, and once the stream has ended.
    source: Option<Source>,
    /// The `start()` or `pull()` in flight.
    source_call: Option<PlatformBoxFuture<'static, (Source, StreamResult<()>)>>,
    /// Dropping this stops the `source_call`, which then returns the source.
    source_call_guard: Option<oneshot::Sender<()>>,
    /// A cancel waiting for the source to come back.
    cancel_request: Option<CancelRequest>,
    cancel_call: Option<PlatformBoxFuture<'static, ()>>,
    handles_dropped: bool,
}

impl<Source: ReadableByteSource> ByteStreamTask<Source> {
    fn new(
        mut source: Source,
        state: SharedPtr<ByteStreamState>,
        command_rx: UnboundedReceiver<StreamCommand<Bytes>>,
    ) -> Self {
        let (guard, cancelled) = oneshot::channel();
        let mut controller = ReadableByteStreamController::new(state.clone());
        let start = Box::pin(async move {
            let result = unless_cancelled(source.start(&mut controller), cancelled).await;
            (source, result)
        });
        Self {
            state,
            command_rx,
            source: None,
            source_call: Some(start),
            source_call_guard: Some(guard),
            cancel_request: None,
            cancel_call: None,
            handles_dropped: false,
        }
    }

    async fn run(mut self) {
        poll_fn(|cx| self.poll(cx)).await
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.handle_commands(cx);
        if self.is_abandoned() {
            return self.finish();
        }

        self.poll_source_call(cx);
        self.poll_cancel(cx);
        if self.is_abandoned() {
            return self.finish();
        }

        if self.start_pull_if_needed(cx) {
            self.poll_source_call(cx);
            if self.source_call.is_none() {
                // The pull settled at once. Yield before the next one, so that a source which is
                // always ready does not starve the executor.
                cx.waker().wake_by_ref();
            }
        }
        Poll::Pending
    }

    /// Nobody can read any more. A cancel that was requested first still runs to its end.
    fn is_abandoned(&self) -> bool {
        self.handles_dropped && self.cancel_request.is_none() && self.cancel_call.is_none()
    }

    /// Ends the task, which drops the source. Closing tells a controller kept outside it.
    fn finish(&mut self) -> Poll<()> {
        let _ = self.state.cancel();
        Poll::Ready(())
    }

    fn handle_commands(&mut self, cx: &mut Context<'_>) {
        for _ in 0..REQUESTS_PER_POLL {
            if self.handles_dropped {
                return;
            }
            match self.command_rx.poll_next_unpin(cx) {
                Poll::Ready(Some(StreamCommand::CancelBytes { ended, request })) => {
                    match ended {
                        Some(result) => {
                            // The stream can end while a pull is still running. Dropping the pull
                            // gives back a buffer that it holds, and only then is one kept
                            // elsewhere given up.
                            self.source_call_guard = None;
                            self.poll_source_call(cx);
                            self.state.give_up_lent_buffers();
                            let _ = request.completion.send(result);
                        }
                        None => {
                            self.cancel_request = Some(request);
                            self.source_call_guard = None;
                        }
                    }
                }
                Poll::Ready(Some(
                    StreamCommand::Read { .. } | StreamCommand::ReleaseReads { .. },
                )) => {}
                Poll::Ready(None) => self.handles_dropped = true,
                Poll::Pending => return,
            }
        }
        cx.waker().wake_by_ref();
    }

    fn poll_source_call(&mut self, cx: &mut Context<'_>) {
        let Some(call) = self.source_call.as_mut() else {
            return;
        };
        if let Poll::Ready((source, result)) = call.as_mut().poll(cx) {
            self.source_call = None;
            self.source_call_guard = None;
            // Kept even if the call failed: a cancel() on its way here can have come first.
            self.source = Some(source);
            match result {
                Ok(()) => self.state.mark_started(),
                Err(err) => self.state.error(err),
            }
        }
    }

    fn poll_cancel(&mut self, cx: &mut Context<'_>) {
        if self.source_call.is_some() {
            return;
        }
        if let Some(CancelRequest { reason, completion }) = self.cancel_request.take() {
            // The pull has been dropped, along with any request it held. One kept elsewhere may
            // never come back.
            self.state.give_up_lent_buffers();
            let source = self.source.take();
            self.cancel_call = Some(Box::pin(async move {
                let result = match source {
                    Some(mut source) => source.cancel(reason).await,
                    None => Ok(()),
                };
                let _ = completion.send(result);
            }));
        }
        let cancel_call = self.cancel_call.as_mut();
        if cancel_call.is_some_and(|call| call.as_mut().poll(cx).is_ready()) {
            self.cancel_call = None;
        }
    }

    /// Returns whether a pull started.
    fn start_pull_if_needed(&mut self, cx: &mut Context<'_>) -> bool {
        if self.source_call.is_some() {
            return false;
        }
        let pull = self.state.poll_pull(cx.waker());
        // Checked after the waker is in place, so that a stream which ends later wakes this task.
        if self.state.is_done_with_source() {
            self.source = None;
        }
        let Some(mut source) = self.source.take_if(|_| pull) else {
            return false;
        };
        let (guard, cancelled) = oneshot::channel();
        let mut controller = ReadableByteStreamController::new(self.state.clone());
        self.source_call_guard = Some(guard);
        self.source_call = Some(Box::pin(async move {
            let result = unless_cancelled(source.pull(&mut controller), cancelled).await;
            (source, result)
        }));
        true
    }
}

impl<Source> Drop for ByteStreamTask<Source> {
    fn drop(&mut self) {
        // A task that ends with the stream still open died early: it panicked, or its runtime
        // dropped it. Otherwise the error is ignored.
        self.state.error(StreamError::TaskDropped);
        self.state.give_up_lent_buffers();
    }
}
