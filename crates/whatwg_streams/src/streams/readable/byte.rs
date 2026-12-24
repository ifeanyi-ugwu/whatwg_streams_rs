use super::{
    ByteStream, ByteStreamState, ByteStreamStateInterface, ReadableByteSource, ReadableStream,
    StreamCommand, StreamError,
};
use crate::platform::SharedPtr;
use crate::streams::byte_state::{PendingPullInto, PullIntoOutcome};
use crate::streams::shared::StreamResult;
use crate::streams::{Locked, QueuingStrategy, Unlocked};
use bytes::{Bytes, BytesMut};
use futures::{
    FutureExt,
    channel::{
        mpsc::{UnboundedReceiver, unbounded},
        oneshot,
    },
    future::poll_fn,
    stream::StreamExt,
};
use parking_lot::RwLock;
use std::{
    collections::VecDeque,
    future::Future,
    marker::PhantomData,
    sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering},
};

pub struct ReadableByteStreamController {
    byte_state: SharedPtr<dyn ByteStreamStateInterface>,
}

impl ReadableByteStreamController {
    pub fn new<Source>(byte_state: SharedPtr<ByteStreamState<Source>>) -> Self
    where
        Source: ReadableByteSource,
    {
        Self {
            byte_state: byte_state as SharedPtr<dyn ByteStreamStateInterface>,
        }
    }

    pub fn desired_size(&self) -> Option<isize> {
        self.byte_state.desired_size()
    }

    // enqueue/close/error take &self: they only touch the shared `byte_state`, so a
    // captured clone (e.g. the tee coordinator's branch handle) can drive the stream
    // without exclusive access. A source's `&mut controller` still calls them via reborrow.
    pub fn close(&self) -> StreamResult<()> {
        if self.byte_state.is_closed() {
            return Err("Stream is already closed".into());
        }
        if self.byte_state.is_errored() {
            return Err("Stream is errored".into());
        }
        self.byte_state.close();
        Ok(())
    }

    pub fn enqueue(&self, chunk: impl Into<Bytes>) -> StreamResult<()> {
        if self.byte_state.is_closed() {
            return Err("Stream is closed".into());
        }
        if self.byte_state.is_errored() {
            return Err("Stream is errored".into());
        }

        // A caller already holding Bytes transfers it in with no byte copy; owned
        // buffers (Vec<u8>, &'static [u8]) convert at the boundary.
        self.byte_state.enqueue_bytes(chunk.into());
        Ok(())
    }

    pub fn error(&self, error: StreamError) -> StreamResult<()> {
        self.byte_state.error(error);
        Ok(())
    }

    /// If a BYOB owned-buffer read is waiting, returns its buffer for the source
    /// to fill directly. Filling it and calling [`ByobRequest::respond`] delivers
    /// the bytes to the reader with no queue copy. Returns `None` when no such
    /// read is pending — the source should then [`enqueue`](Self::enqueue) as
    /// usual.
    pub fn byob_request(&mut self) -> Option<ByobRequest> {
        self.byte_state.take_pull_into().map(|pending| ByobRequest {
            pending: Some(pending),
            byte_state: self.byte_state.clone(),
        })
    }
}

impl Clone for ReadableByteStreamController {
    fn clone(&self) -> Self {
        Self {
            byte_state: self.byte_state.clone(),
        }
    }
}

/// A buffer a BYOB reader transferred into the stream, handed to the source to
/// fill directly. Deref/DerefMut expose the writable byte slice; [`respond`] hands
/// it back to the reader filled. Dropping without responding returns the buffer so
/// the next pull retries.
///
/// [`respond`]: ByobRequest::respond
pub struct ByobRequest {
    pending: Option<PendingPullInto>,
    byte_state: SharedPtr<dyn ByteStreamStateInterface>,
}

impl ByobRequest {
    /// Hand the filled buffer back to the waiting reader; `n` is the number of
    /// bytes written into it. Errors (and rejects the reader) if `n` exceeds the
    /// buffer length.
    pub fn respond(mut self, n: usize) -> StreamResult<()> {
        let pending = self.pending.take().expect("respond on an active request");
        if n > pending.buf_len() {
            let err = StreamError::from("respond() byte count exceeds the request buffer");
            pending.complete_err(err.clone());
            return Err(err);
        }
        pending.complete(n);
        Ok(())
    }
}

impl std::ops::Deref for ByobRequest {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.pending.as_ref().expect("active request").buf()
    }
}

impl std::ops::DerefMut for ByobRequest {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.pending.as_mut().expect("active request").buf_mut()
    }
}

impl Drop for ByobRequest {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.byte_state.return_pull_into(pending);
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
        let desired_size = SharedPtr::new(AtomicIsize::new(strategy.high_water_mark() as isize));

        let byte_state = ByteStreamState::new(source, strategy.high_water_mark());
        let controller = ReadableByteStreamController::new(byte_state.clone());

        let task_state = byte_state.clone();
        let task_fut = readable_byte_stream_task(task_state, command_rx, controller.clone());

        let stream = Self {
            command_tx,
            queue_total_size,
            high_water_mark,
            desired_size,
            closed,
            errored,
            locked,
            stored_error,
            controller: SharedPtr::new(controller),
            byte_state: Some(byte_state),
            poll_read_rx: None,
            _phantom: PhantomData,
        };

        (stream, task_fut)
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

        let locked_stream = ReadableStream {
            command_tx: self.command_tx.clone(),
            queue_total_size: SharedPtr::clone(&self.queue_total_size),
            high_water_mark: SharedPtr::clone(&self.high_water_mark),
            desired_size: SharedPtr::clone(&self.desired_size),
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
            desired_size: self.desired_size.clone(),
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
        self.0.controller.byte_state.closed().await
    }

    pub async fn cancel(&self, reason: Option<String>) -> Result<(), StreamError> {
        // Route through the byte task's Cancel handler, which runs after start_source
        // has completed — cancelling the source directly here can race task startup and
        // leave a read gated on start-ready forever.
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

    pub async fn read(&self, buf: &mut [u8]) -> StreamResult<usize> {
        poll_fn(|cx| self.0.byte_state.as_ref().unwrap().poll_read_into(cx, buf)).await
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
    pub async fn read_owned(&self, buf: BytesMut) -> StreamResult<(BytesMut, usize)> {
        match self.0.byte_state.as_ref().unwrap().begin_pull_into(buf) {
            PullIntoOutcome::Ready(buf, n) => Ok((buf, n)),
            PullIntoOutcome::Errored(err) => Err(err),
            PullIntoOutcome::Registered(rx) => rx.await.unwrap_or_else(|_canceled| {
                Err(StreamError::from(
                    "stream dropped before the read completed",
                ))
            }),
        }
    }

    pub fn release_lock(self) -> ReadableStream<Bytes, Source, ByteStream, Unlocked> {
        self.0.locked.store(false, Ordering::Release);
        ReadableStream {
            command_tx: self.0.command_tx.clone(),
            queue_total_size: self.0.queue_total_size.clone(),
            high_water_mark: self.0.high_water_mark.clone(),
            desired_size: self.0.desired_size.clone(),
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
async fn readable_byte_stream_task<Source>(
    byte_state: SharedPtr<ByteStreamState<Source>>,
    mut command_rx: UnboundedReceiver<StreamCommand<Bytes>>,
    mut controller: ReadableByteStreamController,
) where
    Source: ReadableByteSource,
{
    let _ = byte_state.start_source(&controller).await;

    // Pending read requests queued while no data is available
    let mut pending_reads: VecDeque<oneshot::Sender<StreamResult<Option<Bytes>>>> = VecDeque::new();
    let mut cancelled = false;

    loop {
        let pull_fut = poll_fn(|cx| byte_state.poll_pull_needed(cx)).fuse();
        let serve_fut = poll_fn(|cx| byte_state.poll_serve_needed(cx)).fuse();
        let cmd_fut = command_rx.next().fuse();
        futures::pin_mut!(pull_fut, serve_fut, cmd_fut);

        futures::select! {
            // 1️⃣ Pull data from source if needed
            _ = pull_fut => {
                if byte_state.closed.load(std::sync::atomic::Ordering::Acquire)
                    || byte_state.errored.load(std::sync::atomic::Ordering::Acquire)
                {
                    // Don't break immediately - continue to process pending reads
                    continue;
                }

                let mut source = match byte_state.source.lock().take() {
                    Some(s) => s,
                    None => {
                        // No source available, but continue to handle commands
                        continue;
                    }
                };

                byte_state.mark_pull_started();

                let size_before = byte_state.buffer_size();

                let made_progress = match source.pull(&mut controller).await {
                    Ok(()) => {
                        // The source produces by enqueueing into the controller; a grown buffer is
                        // the spec's [[pullAgain]] edge (see mark_pull_completed). Capture it before
                        // draining reads, which shrink the buffer back.
                        let made_progress = byte_state.buffer_size() > size_before;
                        if made_progress {
                            while let Some(completion) = pending_reads.pop_front() {
                                match poll_fn(|cx| byte_state.poll_read_chunk(cx)).now_or_never() {
                                    Some(Ok(None)) => {
                                        let _ = completion.send(Ok(None));
                                    }
                                    Some(Ok(Some(chunk))) => {
                                        let _ = completion.send(Ok(Some(chunk)));
                                        break; // Only fulfill one read per pull
                                    }
                                    Some(Err(err)) => {
                                        let _ = completion.send(Err(err));
                                    }
                                    None => {
                                        pending_reads.push_front(completion);
                                        break;
                                    }
                                }
                            }
                        }

                        // EOF is explicit: the source signals it with controller.close().
                        if byte_state.is_closed() {
                            while let Some(completion) = pending_reads.pop_front() {
                                let _ = completion.send(Ok(None));
                            }
                        }

                        // The source may error via controller.error() while pull() still returns
                        // Ok. That doesn't hit the Err arm below, so parked reads must be rejected
                        // here or they strand forever.
                        if byte_state.errored.load(std::sync::atomic::Ordering::Acquire) {
                            let error = byte_state
                                .error
                                .lock()
                                .clone()
                                .unwrap_or_else(|| "Stream errored".into());
                            while let Some(completion) = pending_reads.pop_front() {
                                let _ = completion.send(Err(error.clone()));
                            }
                        }

                        made_progress
                    }
                    Err(err) => {
                        byte_state.error(err.clone());
                        while let Some(completion) = pending_reads.pop_front() {
                            let _ = completion.send(Err(err.clone()));
                        }
                        false
                    }
                };

                byte_state.mark_pull_completed(made_progress);

                // Return source to state if still open and no error
                if !byte_state.closed.load(std::sync::atomic::Ordering::Acquire)
                    && !byte_state.errored.load(std::sync::atomic::Ordering::Acquire)
                {
                    *byte_state.source.lock() = Some(source);
                }
                // Note: Don't break here even if closed/errored - continue to handle commands
            }

            // 2️⃣ Serve parked reads from an out-of-band enqueue/close/error. The pull branch only
            // drains pending_reads after a pull that grew the buffer; a push-model source produces
            // outside any pull, so its enqueue (or terminal close/error) must be able to hand data
            // — or EOF/error — to a read already parked here. Mirrors the cmd branch's immediate
            // read, popping FIFO until the buffer runs dry (then the read stays parked).
            _ = serve_fut => {
                while let Some(completion) = pending_reads.pop_front() {
                    match poll_fn(|cx| byte_state.poll_read_chunk(cx)).now_or_never() {
                        Some(Ok(Some(chunk))) => {
                            let _ = completion.send(Ok(Some(chunk)));
                        }
                        Some(Ok(None)) => {
                            let _ = completion.send(Ok(None));
                        }
                        Some(Err(err)) => {
                            let _ = completion.send(Err(err));
                        }
                        None => {
                            pending_reads.push_front(completion);
                            break;
                        }
                    }
                }
            }

            // 3️⃣ Handle Read commands
            cmd = cmd_fut => {
                match cmd {
                    Some(StreamCommand::Read { completion }) => {
                        // Error state
                        if byte_state.errored.load(Ordering::Acquire) {
                            let error = byte_state.error.lock()
                                .clone()
                                .unwrap_or_else(|| "Stream errored".into());
                            let _ = completion.send(Err(error));
                            continue;
                        }

                        // Closed and no data
                        if byte_state.closed.load(Ordering::Acquire) && byte_state.is_buffer_empty() {
                            let _ = completion.send(Ok(None));
                            continue;
                        }

                        // Attempt immediate read
                        match poll_fn(|cx| byte_state.poll_read_chunk(cx)).now_or_never() {
                            Some(Ok(None)) => {
                                let _ = completion.send(Ok(None));
                            }
                            Some(Ok(Some(chunk))) => {
                                let _ = completion.send(Ok(Some(chunk)));
                            }
                            Some(Err(err)) => {
                                let _ = completion.send(Err(err));
                            }
                            None => {
                                // No data available
                                if byte_state.closed.load(Ordering::Acquire) {
                                    // Stream is closed and no data - return EOF
                                    let _ = completion.send(Ok(None));
                                } else {
                                    // Queue read and trigger pull immediately
                                    pending_reads.push_back(completion);
                                    if !byte_state.errored.load(Ordering::Acquire) {
                                        byte_state.maybe_trigger_pull();
                                    }
                                }
                            }
                        }
                    }
                    Some(StreamCommand::Cancel { reason, completion }) => {
                        cancelled = true;
                        // A closed stream can still hold a chunk that an abandoned read gave
                        // back, and cancel_source leaves a closed stream alone.
                        if byte_state.is_closed() {
                            while let Some(Ok(Some(_))) =
                                poll_fn(|cx| byte_state.poll_read_chunk(cx)).now_or_never()
                            {}
                        }
                        let cancel_result = byte_state.cancel_source(reason).await;
                        // cancel_source closed the stream; resolve reads already queued
                        // in this task with EOF, and keep the task alive so later reads
                        // also get EOF rather than a dropped-task error.
                        while let Some(tx) = pending_reads.pop_front() {
                            let _ = tx.send(Ok(None));
                        }
                        let _ = completion.send(cancel_result);
                    }
                    // cancel() discards the queue, and this chunk belongs to it.
                    Some(StreamCommand::Unread { .. }) if cancelled => {}
                    Some(StreamCommand::Unread { chunk }) => {
                        // The queue only takes chunks at the back, so what is queued goes back in
                        // behind this one.
                        let mut queued = Vec::new();
                        while !byte_state.is_buffer_empty() {
                            match poll_fn(|cx| byte_state.poll_read_chunk(cx)).now_or_never() {
                                Some(Ok(Some(next))) => queued.push(next),
                                _ => break,
                            }
                        }
                        byte_state.enqueue_bytes(chunk);
                        for next in queued {
                            byte_state.enqueue_bytes(next);
                        }
                    }
                    None => {
                        // Command channel closed - exit only if no pending reads
                        if pending_reads.is_empty() {
                            break;
                        }
                        // If we have pending reads but stream is closed, fulfill them with EOF
                        if byte_state.closed.load(Ordering::Acquire) {
                            while let Some(completion) = pending_reads.pop_front() {
                                let _ = completion.send(Ok(None));
                            }
                            break;
                        }
                    }
                }
            }
        }
    }
}
