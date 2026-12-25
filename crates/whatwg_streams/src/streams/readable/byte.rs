use super::reader::PendingRead;
use super::{
    ByteStream, ByteStreamState, ReadableByteSource, ReadableStream, StreamCommand, StreamError,
};
use crate::platform::{PlatformBoxFuture, SharedPtr};
use crate::streams::byte_state::ByteRead;
use crate::streams::shared::StreamResult;
use crate::streams::{Locked, QueuingStrategy, Unlocked};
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
use parking_lot::RwLock;
use std::{
    future::Future,
    marker::PhantomData,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll},
};

// ----------- Stream Handle -----------
/// What a stream handle needs to read from a byte stream's state.
pub(super) struct ByteStreamHandle<T> {
    state: SharedPtr<ByteStreamState>,
    /// A `ReadableStream` is generic over its chunks, but a byte stream's are always `Bytes`.
    into_chunk: fn(Bytes) -> T,
}

impl<T> ByteStreamHandle<T> {
    pub(super) fn state(&self) -> &SharedPtr<ByteStreamState> {
        &self.state
    }

    pub(super) fn begin_read(&self) -> PendingRead<T> {
        PendingRead::Byte(ByteRead::new(self.state.clone()), self.into_chunk)
    }
}

impl<T> Clone for ByteStreamHandle<T> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            into_chunk: self.into_chunk,
        }
    }
}

// ----------- Controller -----------
/// How a [`ReadableByteSource`] puts bytes into its stream, and closes or errors it.
///
/// Each call takes effect before it returns. A clone can be kept outside the source, to push bytes
/// without waiting for `pull()`.
#[derive(Clone)]
pub struct ReadableByteStreamController {
    byte_state: SharedPtr<ByteStreamState>,
}

impl ReadableByteStreamController {
    pub fn new(byte_state: SharedPtr<ByteStreamState>) -> Self {
        Self { byte_state }
    }

    /// How many more bytes the queue can take before it reaches the high-water mark. Negative when
    /// it is over, `Some(0)` once closed, and `None` once errored.
    ///
    /// Bytes handed to a waiting read never count.
    pub fn desired_size(&self) -> Option<isize> {
        self.byte_state.desired_size()
    }

    /// Ends the stream once the queue is empty.
    ///
    /// Until then the bytes in it can still be read, and [`error`](Self::error) and a reader's
    /// `cancel()` still apply. Fails if the stream is already closing, closed or errored.
    pub fn close(&self) -> StreamResult<()> {
        self.byte_state.close()
    }

    /// Adds bytes to the stream, for a waiting read or for the queue. An empty chunk is ignored.
    ///
    /// `Bytes`, `Vec<u8>` and `&'static [u8]` move in without a copy. Fails once the stream is
    /// closing, closed or errored. Dropping the reader and every stream handle closes it too, which
    /// is how a source that pushes from outside `pull()` finds out that nobody is left to read.
    pub fn enqueue(&self, chunk: impl Into<Bytes>) -> StreamResult<()> {
        self.byte_state.enqueue(chunk.into())
    }

    /// Errors the stream and discards the queue. Does nothing if it has already closed or errored.
    pub fn error(&self, error: StreamError) -> StreamResult<()> {
        self.byte_state.error(error);
        Ok(())
    }

    /// If a [`read_owned`](ReadableStreamBYOBReader::read_owned) is waiting, returns its buffer for
    /// the source to fill directly. Filling it and calling [`ByobRequest::respond`] delivers the
    /// bytes to the reader with no queue copy. Returns `None` when no such read is next in line, and
    /// the source should then [`enqueue`](Self::enqueue) as usual.
    pub fn byob_request(&mut self) -> Option<ByobRequest> {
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

// ----------- Constructor Implementation  -----------

impl<Source> ReadableStream<Bytes, Source, ByteStream, Unlocked>
where
    Source: ReadableByteSource,
{
    pub(crate) fn new_bytes_inner(
        source: Source,
        strategy: Box<dyn QueuingStrategy<Bytes> + 'static>,
    ) -> (Self, impl Future<Output = ()>) {
        let (command_tx, command_rx) = unbounded();
        let queue_total_size = SharedPtr::new(AtomicUsize::new(0));
        let closed = SharedPtr::new(AtomicBool::new(false));
        let errored = SharedPtr::new(AtomicBool::new(false));
        let locked = SharedPtr::new(AtomicBool::new(false));
        let stored_error = SharedPtr::new(RwLock::new(None));

        let high_water_mark = SharedPtr::new(AtomicUsize::new(strategy.high_water_mark()));

        let state = ByteStreamState::new(strategy.high_water_mark());
        let controller = ReadableByteStreamController::new(state.clone());
        let task = ByteStreamTask::new(source, state.clone(), command_rx);

        let stream = Self {
            command_tx,
            queue_total_size,
            high_water_mark,
            closed,
            errored,
            locked,
            stored_error,
            controller: SharedPtr::new(controller),
            byte_state: Some(ByteStreamHandle {
                state,
                into_chunk: std::convert::identity,
            }),
            poll_read_rx: None,
            _phantom: PhantomData,
        };

        (stream, task.run())
    }
}

// ----------- Reader Methods for Byte Streams -----------
impl<Source> ReadableStream<Bytes, Source, ByteStream, Unlocked>
where
    Source: ReadableByteSource,
{
    #[allow(clippy::type_complexity)]
    pub fn get_byob_reader(
        &self,
    ) -> Result<
        (
            ReadableStream<Bytes, Source, ByteStream, Locked>,
            ReadableStreamBYOBReader<Source, Locked>,
        ),
        StreamError,
    > {
        if self
            .locked
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(StreamError::from("Stream already locked"));
        }
        self.abandon_poll_read();

        let locked_stream = ReadableStream {
            command_tx: self.command_tx.clone(),
            queue_total_size: SharedPtr::clone(&self.queue_total_size),
            high_water_mark: SharedPtr::clone(&self.high_water_mark),
            closed: SharedPtr::clone(&self.closed),
            errored: SharedPtr::clone(&self.errored),
            locked: SharedPtr::clone(&self.locked),
            stored_error: SharedPtr::clone(&self.stored_error),
            controller: self.controller.clone(),
            byte_state: self.byte_state.clone(),
            poll_read_rx: None,
            _phantom: PhantomData,
        };

        let reader = ReadableStreamBYOBReader::new(ReadableStream {
            command_tx: self.command_tx.clone(),
            queue_total_size: self.queue_total_size.clone(),
            high_water_mark: self.high_water_mark.clone(),
            closed: self.closed.clone(),
            errored: self.errored.clone(),
            locked: self.locked.clone(),
            stored_error: self.stored_error.clone(),
            controller: self.controller.clone(),
            byte_state: self.byte_state.clone(),
            poll_read_rx: None,
            _phantom: PhantomData,
        });

        Ok((locked_stream, reader))
    }
}

// ----------- BYOB Reader (preserving original structure) -----------
pub struct ReadableStreamBYOBReader<Source, LockState>(
    ReadableStream<Bytes, Source, ByteStream, LockState>,
);

impl<Source, LockState> ReadableStreamBYOBReader<Source, LockState>
where
    Source: ReadableByteSource,
{
    pub fn new(stream: ReadableStream<Bytes, Source, ByteStream, LockState>) -> Self {
        ReadableStreamBYOBReader(stream)
    }

    pub async fn closed(&self) -> Result<(), StreamError> {
        self.0.byte_stream().closed().await
    }

    pub async fn cancel(&self, reason: Option<StreamError>) -> Result<(), StreamError> {
        let (tx, rx) = oneshot::channel();
        self.0
            .command_tx
            .unbounded_send(StreamCommand::Cancel {
                reason,
                completion: tx,
            })
            .map_err(|_| StreamError::TaskDropped)?;
        rx.await.unwrap_or_else(|_| Err(StreamError::TaskDropped))
    }

    /// Read into the front of `buf`, and return how many bytes were written. With a non-empty
    /// `buf`, 0 is the end of the stream.
    ///
    /// Dropping the future before it resolves loses nothing: the next read gets the bytes. With
    /// several reads in flight, a read that already has later bytes keeps them.
    pub async fn read(&self, buf: &mut [u8]) -> StreamResult<usize> {
        self.0.byte_stream().read_into(buf).await
    }

    /// Read by transferring an owned buffer into the stream and getting it back
    /// filled — the zero-copy-capable BYOB read.
    ///
    /// Returns the same buffer with the bytes in `[..n]` (`n == 0` is EOF). When
    /// the queue already holds data, it is filled from the queue (one copy,
    /// preserving FIFO order). When the queue is empty, the buffer is handed to
    /// the source: a source that fills it via [`ReadableByteStreamController::byob_request`]
    /// and `respond` writes its bytes straight into this buffer with **no copy**;
    /// a source that `enqueue`s instead falls back to one copy out of the queue.
    ///
    /// `BytesMut` is the transfer unit — Rust's analog of a transferred
    /// `ArrayBuffer`: ownership leaves the caller for the duration and returns
    /// here, so the source can fill it safely across tasks. The buffer's length
    /// bounds how many bytes a single read takes; `freeze()` the result for
    /// zero-copy onward use, or reuse the buffer across reads.
    ///
    /// Dropping the future before it resolves loses the buffer but no bytes: the next read gets
    /// them. With several reads in flight, a read that already has later bytes keeps them, and the
    /// bytes returned this way then arrive after those.
    ///
    /// If the reader cancels the stream while the source is still holding the buffer outside
    /// `pull`, an empty buffer comes back in its place, whether or not the stream had already
    /// closed.
    pub async fn read_owned(&self, buf: BytesMut) -> StreamResult<(BytesMut, usize)> {
        self.0.byte_stream().read_owned(buf).await
    }

    pub fn release_lock(self) -> ReadableStream<Bytes, Source, ByteStream, Unlocked> {
        self.0.locked.store(false, Ordering::Release);
        ReadableStream {
            command_tx: self.0.command_tx.clone(),
            queue_total_size: self.0.queue_total_size.clone(),
            high_water_mark: self.0.high_water_mark.clone(),
            closed: self.0.closed.clone(),
            errored: self.0.errored.clone(),
            locked: self.0.locked.clone(),
            stored_error: self.0.stored_error.clone(),
            controller: self.0.controller.clone(),
            byte_state: self.0.byte_state.clone(),
            poll_read_rx: None,
            _phantom: PhantomData,
        }
    }
}

impl<Source, LockState> Drop for ReadableStreamBYOBReader<Source, LockState> {
    fn drop(&mut self) {
        self.0.locked.store(false, Ordering::Release);
    }
}

// ----------- Byte Stream Task Implementation -----------
struct CancelRequest {
    reason: Option<StreamError>,
    completion: oneshot::Sender<StreamResult<()>>,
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
        while !self.handles_dropped {
            match self.command_rx.poll_next_unpin(cx) {
                Poll::Ready(Some(StreamCommand::Cancel { reason, completion })) => {
                    match self.state.cancel() {
                        Some(result) => {
                            // The stream can end while a pull is still running. Dropping the pull
                            // gives back a buffer that it holds, and only then is one kept
                            // elsewhere given up.
                            self.source_call_guard = None;
                            self.poll_source_call(cx);
                            self.state.give_up_lent_buffers();
                            let _ = completion.send(result);
                        }
                        None => {
                            self.cancel_request = Some(CancelRequest { reason, completion });
                            self.source_call_guard = None;
                        }
                    }
                }
                // Only a default stream's reads go through its task.
                Poll::Ready(Some(StreamCommand::Read { .. } | StreamCommand::Unread { .. })) => {}
                Poll::Ready(None) => self.handles_dropped = true,
                Poll::Pending => break,
            }
        }
    }

    fn poll_source_call(&mut self, cx: &mut Context<'_>) {
        let Some(call) = self.source_call.as_mut() else {
            return;
        };
        if let Poll::Ready((source, result)) = call.as_mut().poll(cx) {
            self.source_call = None;
            self.source_call_guard = None;
            match result {
                Ok(()) => {
                    self.source = Some(source);
                    self.state.mark_started();
                }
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
        if self.state.has_ended() {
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
