//! Code that a stream runs for its user, such as a chunk's `Drop`, a waker or `size()`, can call the
//! stream. That holds only while the crate runs none of it under a lock, where the call back would
//! panic with `local` and hang without it.
//!
//! Each seed builds streams and calls them in a random order, and everything the crate runs for the
//! caller may call them again. This test is alone in its file because it sets the panic hook.
//!
//! One thread only: it says nothing about the order in which several threads take the locks.

// `spawn(task)` compiles only with `local`: the future of `send` needs the closure to lose its `Send`.
#![allow(clippy::redundant_closure)]

use futures::{AsyncRead, AsyncWrite, Sink, Stream};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Mutex, mpsc};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::Duration;
use whatwg_streams::*;

const SEEDS: u64 = 3000;
const STEPS: usize = 200;

/// Every kind of user code that has to have called back for a run over [`SEEDS`] to count.
const KINDS: &[&str] = &[
    "bytes-owner.drop",
    "chunk.clone",
    "chunk.drop",
    "chunk.from_byte_slice",
    "error.debug",
    "error.display",
    "error.drop",
    "error.into",
    "error.source",
    "future.drop",
    "future.poll",
    "iterator.drop",
    "iterator.next",
    "sink.abort",
    "sink.close",
    "sink.drop",
    "sink.start",
    "sink.write",
    "source.cancel",
    "source.drop",
    "source.pull",
    "source.start",
    "strategy.drop",
    "strategy.high_water_mark",
    "strategy.size",
    "transformer.cancel",
    "transformer.drop",
    "transformer.flush",
    "transformer.start",
    "transformer.transform",
    "waker.clone",
    "waker.drop",
    "waker.wake",
    "waker.wake_by_ref",
];

type Task = Pin<Box<dyn Future<Output = ()>>>;
type Op = Rc<dyn Fn()>;

thread_local! {
    static OPS: RefCell<Vec<Op>> = RefCell::default();
    static TASKS: RefCell<Vec<Task>> = RefCell::default();
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    static RNG: Cell<u64> = const { Cell::new(1) };
    static CALM: Cell<u64> = const { Cell::new(1) };
    static CALLED_BACK: RefCell<BTreeMap<&'static str, u64>> = RefCell::default();
}

static SEED: AtomicU64 = AtomicU64::new(0);
static PROGRESS: AtomicU64 = AtomicU64::new(0);
static INSIDE: Mutex<&str> = Mutex::new("the test itself");

fn below(n: u64) -> u64 {
    RNG.with(|state| {
        let mut x = state.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        state.set(x);
        (x >> 11) % n
    })
}

/// Whether a call that ends a stream goes ahead. How often depends on the seed, so that some streams
/// live long and others end early.
fn ends() -> bool {
    below(CALM.get()) == 0
}

fn random_op() -> Option<Op> {
    OPS.with_borrow(|ops| (!ops.is_empty()).then(|| ops[below(ops.len() as u64) as usize].clone()))
}

/// Every piece of user code here starts with this.
fn hook(kind: &'static str) {
    PROGRESS.fetch_add(1, SeqCst);
    if DEPTH.get() >= 3 || std::thread::panicking() || below(3) == 0 {
        return;
    }
    let Some(op) = random_op() else { return };
    CALLED_BACK.with_borrow_mut(|counts| *counts.entry(kind).or_default() += 1);
    let outer = std::mem::replace(&mut *INSIDE.lock().unwrap(), kind);
    DEPTH.set(DEPTH.get() + 1);
    op();
    DEPTH.set(DEPTH.get() - 1);
    *INSIDE.lock().unwrap() = outer;
}

fn op(f: impl Fn() + 'static) {
    OPS.with_borrow_mut(|ops| ops.push(Rc::new(f)));
}

fn task(future: Task) {
    TASKS.with_borrow_mut(|tasks| tasks.push(future));
}

fn take_task() -> Option<Task> {
    TASKS.with_borrow_mut(|tasks| {
        (!tasks.is_empty()).then(|| tasks.swap_remove(below(tasks.len() as u64) as usize))
    })
}

fn poll(future: &mut Task) -> Poll<()> {
    let waker = waker();
    future.as_mut().poll(&mut Context::from_waker(&waker))
}

/// Starts a call: drops it unpolled, or polls it once, and then keeps or drops it.
fn go(future: impl Future<Output = ()> + 'static) {
    let mut future: Task = Box::pin(future);
    if below(4) == 0 || (below(4) != 0 && poll(&mut future).is_ready()) {
        return;
    }
    if below(4) != 0 {
        task(future);
    }
}

// `std::task::Wake` cannot see a waker being cloned, so this builds its own table.
static WAKER: RawWakerVTable = RawWakerVTable::new(
    |data| {
        hook("waker.clone");
        RawWaker::new(data, &WAKER)
    },
    |_| {
        hook("waker.wake");
        hook("waker.drop");
    },
    |_| hook("waker.wake_by_ref"),
    |_| hook("waker.drop"),
);

fn waker() -> Waker {
    // A few different addresses, so that `will_wake` is sometimes true and sometimes not.
    let data = std::ptr::without_provenance(below(4) as usize);
    // SAFETY: the pointer is never dereferenced, and the functions in the table use only thread-local
    // and synchronised state, so they are sound on any thread.
    unsafe { Waker::new(data, &WAKER) }
}

struct Chunk;

impl Clone for Chunk {
    fn clone(&self) -> Self {
        hook("chunk.clone");
        Chunk
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        hook("chunk.drop");
    }
}

impl FromByteSlice for Chunk {
    fn from_byte_slice(_: &[u8]) -> Self {
        hook("chunk.from_byte_slice");
        Chunk
    }
}

/// The source of `from_iterator` and `from_stream`.
struct Chunks;

impl Iterator for Chunks {
    type Item = Chunk;

    fn next(&mut self) -> Option<Chunk> {
        hook("iterator.next");
        (below(20) != 0).then_some(Chunk)
    }
}

impl Stream for Chunks {
    type Item = Chunk;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Chunk>> {
        Poll::Ready(self.next())
    }
}

impl Drop for Chunks {
    fn drop(&mut self) {
        hook("iterator.drop");
    }
}

/// The source of `try_from_stream`.
struct Fallible(Chunks);

/// What [`Fallible`] fails with. The stream converts it into a `StreamError`.
struct Failed;

impl From<Failed> for StreamError {
    fn from(_: Failed) -> Self {
        hook("error.into");
        StreamError::other(UserError)
    }
}

impl Stream for Fallible {
    type Item = Result<Chunk, Failed>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if below(8) == 0 {
            return Poll::Ready(Some(Err(Failed)));
        }
        Pin::new(&mut self.0).poll_next(cx).map(|next| next.map(Ok))
    }
}

struct Owner(Vec<u8>);

impl AsRef<[u8]> for Owner {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        hook("bytes-owner.drop");
    }
}

fn bytes() -> Bytes {
    Bytes::from_owner(Owner(vec![1; 1 + below(6) as usize]))
}

struct UserError;

impl Drop for UserError {
    fn drop(&mut self) {
        hook("error.drop");
    }
}

impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        hook("error.display");
        f.write_str("user error")
    }
}

impl std::fmt::Debug for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        hook("error.debug");
        f.write_str("UserError")
    }
}

impl std::error::Error for UserError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        hook("error.source");
        None
    }
}

struct Strategy(usize);

impl<T> QueuingStrategy<T> for Strategy {
    fn size(&self, _: &T) -> usize {
        hook("strategy.size");
        below(3) as usize
    }

    fn high_water_mark(&self) -> usize {
        hook("strategy.high_water_mark");
        self.0
    }
}

impl Drop for Strategy {
    fn drop(&mut self) {
        hook("strategy.drop");
    }
}

fn strategy() -> Strategy {
    Strategy(below(4) as usize)
}

/// A user's future: ready at once, after a poll or two, or almost never.
struct Nap(u64);

impl Nap {
    fn new() -> Self {
        Nap(match below(6) {
            0 if ends() => 1000,
            1 => 2,
            2 => 1,
            _ => 0,
        })
    }
}

impl Future for Nap {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        hook("future.poll");
        if self.0 == 0 {
            return Poll::Ready(());
        }
        self.0 -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl Drop for Nap {
    fn drop(&mut self) {
        hook("future.drop");
    }
}

/// A handle that the random calls share.
struct Shared<T>(Rc<RefCell<Option<T>>>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Shared(self.0.clone())
    }
}

impl<T: 'static> Shared<T> {
    fn new(value: T) -> Self {
        Shared(Rc::new(RefCell::new(Some(value))))
    }

    /// Adds a call on the handle, if it is there.
    fn op(&self, f: impl Fn(&T) + 'static) {
        let shared = self.clone();
        op(move || {
            if let Ok(value) = shared.0.try_borrow()
                && let Some(value) = &*value
            {
                f(value);
            }
        });
    }

    /// Adds a call that takes the handle, so that a call coming back finds none, and puts back what
    /// `f` returns.
    fn swap(&self, f: impl Fn(T) -> Option<T> + 'static) {
        let shared = self.clone();
        op(move || {
            let taken = shared.0.try_borrow_mut().ok().and_then(|mut v| v.take());
            if let Some(value) = taken.and_then(&f) {
                let previous = shared.0.replace(Some(value));
                drop(previous);
            }
        });
    }
}

fn error() -> StreamError {
    if below(5) == 0 {
        StreamError::Aborted
    } else {
        StreamError::other(UserError)
    }
}

fn reason() -> Option<StreamError> {
    (below(4) != 0).then(error)
}

fn result() -> StreamResult<()> {
    if ends() && below(8) == 0 {
        Err(error())
    } else {
        Ok(())
    }
}

/// Starts a call whose error, if it has one, is looked at as a caller would.
fn call<T: 'static>(future: impl Future<Output = StreamResult<T>> + 'static) {
    go(async move {
        let Err(e) = future.await else { return };
        match below(4) {
            0 => drop(format!("{e}")),
            1 => drop(format!("{e:?}")),
            2 => drop(std::error::Error::source(&e).map(ToString::to_string)),
            _ => drop(std::io::Error::from(e)),
        }
    });
}

fn use_default(c: &ReadableStreamDefaultController<Chunk>) {
    match below(12) {
        0 if ends() => c.error(error()),
        1 if ends() => drop(c.close()),
        2 => {
            c.desired_size();
            c.is_closed_or_errored();
        }
        _ => drop(c.enqueue(Chunk)),
    }
}

fn use_bytes(c: &ReadableByteStreamController) {
    match below(14) {
        0 if ends() => c.error(error()),
        1 if ends() => drop(c.close()),
        2 => {
            c.desired_size();
        }
        3..=6 => {
            let Some(mut request) = c.byob_request() else {
                return;
            };
            match below(4) {
                0 => {}
                1 => drop(request.respond(1000)),
                2 => Shared::new(request).swap(|request| {
                    if below(2) == 0 {
                        drop(request.respond(1));
                    }
                    None
                }),
                _ => {
                    request[0] = 1;
                    let filled = 1 + below(request.len() as u64) as usize;
                    drop(request.respond(filled));
                }
            }
        }
        _ => drop(c.enqueue(bytes())),
    }
}

fn use_transform(c: &TransformStreamDefaultController<Chunk>) {
    match below(14) {
        0 if ends() => c.error(error()),
        1 if ends() => c.terminate(),
        2 => {
            c.desired_size();
        }
        _ => drop(c.enqueue(Chunk)),
    }
}

fn use_signal(signal: AbortSignal) {
    match below(4) {
        0 => drop(signal.reason()),
        1 => drop(format!("{signal:?}")),
        2 => go(async move { signal.aborted_future().await }),
        _ => go(async move { drop(signal.with_abort(Nap::new()).await) }),
    }
}

fn use_writable(c: &WritableStreamDefaultController) {
    if ends() && below(8) == 0 {
        c.error(error());
    } else {
        use_signal(c.signal());
    }
}

struct Source;

impl Drop for Source {
    fn drop(&mut self) {
        hook("source.drop");
    }
}

impl ReadableSource<Chunk> for Source {
    async fn start(
        &mut self,
        controller: &mut ReadableStreamDefaultController<Chunk>,
    ) -> StreamResult<()> {
        let kept = controller.clone();
        op(move || use_default(&kept));
        hook("source.start");
        Nap::new().await;
        result()
    }

    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<Chunk>,
    ) -> StreamResult<()> {
        hook("source.pull");
        Nap::new().await;
        for _ in 0..below(3) {
            use_default(controller);
        }
        result()
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        hook("source.cancel");
        Nap::new().await;
        drop(reason);
        result()
    }
}

impl ReadableByteSource for Source {
    async fn start(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        let kept = controller.clone();
        op(move || use_bytes(&kept));
        hook("source.start");
        Nap::new().await;
        result()
    }

    async fn pull(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        hook("source.pull");
        Nap::new().await;
        for _ in 0..below(3) {
            use_bytes(controller);
        }
        result()
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        hook("source.cancel");
        Nap::new().await;
        drop(reason);
        result()
    }
}

struct TestSink(Option<WritableStreamDefaultController>);

impl Drop for TestSink {
    fn drop(&mut self) {
        hook("sink.drop");
    }
}

impl WritableSink<Chunk> for TestSink {
    async fn start(
        &mut self,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        let kept = controller.clone();
        op(move || use_writable(&kept));
        self.0 = Some(controller.clone());
        hook("sink.start");
        Nap::new().await;
        result()
    }

    async fn write(
        &mut self,
        chunk: Chunk,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        hook("sink.write");
        Nap::new().await;
        drop(chunk);
        if below(6) == 0 {
            use_writable(controller);
        }
        result()
    }

    async fn close(self) -> StreamResult<()> {
        hook("sink.close");
        if below(2) == 0 {
            self.0.as_ref().unwrap().error(error());
        }
        Nap::new().await;
        result()
    }

    async fn abort(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        hook("sink.abort");
        Nap::new().await;
        drop(reason);
        result()
    }
}

struct Echo;

impl Drop for Echo {
    fn drop(&mut self) {
        hook("transformer.drop");
    }
}

impl Transformer<Chunk, Chunk> for Echo {
    async fn start(
        &mut self,
        controller: &mut TransformStreamDefaultController<Chunk>,
    ) -> StreamResult<()> {
        let kept = controller.clone();
        op(move || use_transform(&kept));
        hook("transformer.start");
        Nap::new().await;
        result()
    }

    async fn transform(
        &mut self,
        chunk: Chunk,
        controller: &mut TransformStreamDefaultController<Chunk>,
    ) -> StreamResult<()> {
        hook("transformer.transform");
        Nap::new().await;
        for _ in 0..below(3) {
            use_transform(controller);
        }
        drop(controller.enqueue(chunk));
        result()
    }

    async fn flush(
        &mut self,
        controller: &mut TransformStreamDefaultController<Chunk>,
    ) -> StreamResult<()> {
        hook("transformer.flush");
        Nap::new().await;
        if below(3) == 0 {
            use_transform(controller);
        }
        result()
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        hook("transformer.cancel");
        Nap::new().await;
        drop(reason);
        result()
    }
}

/// Adds the calls of a default reader, for a stream of either kind.
macro_rules! reader_ops {
    ($stream:expr) => {{
        let reader = Shared::new($stream.get_reader());
        for _ in 0..3 {
            reader.op(|r| call(r.read()));
        }
        reader.op(|r| call(r.closed()));
        reader.op(|r| call(r.ready()));
        reader.op(|r| {
            if ends() && below(5) == 0 {
                call(r.cancel(reason()));
            }
        });
        reader.swap(|r| {
            let mut stream = r.release_lock();
            if below(2) == 0 {
                let waker = waker();
                drop(Pin::new(&mut stream).poll_next(&mut Context::from_waker(&waker)));
            }
            (!ends() || below(25) != 0).then(|| stream.get_reader())
        });
    }};
}

fn readable_ops(stream: ReadableStream<Chunk>) {
    reader_ops!(stream);
}

fn byte_ops(stream: ReadableStream<Bytes, ByteStream>) {
    if below(3) == 0 {
        reader_ops!(stream);
        return;
    }
    let reader = Shared::new(stream.get_byob_reader());
    for _ in 0..3 {
        reader.op(|r| call(r.read_owned(BytesMut::zeroed(1 + below(5) as usize))));
    }
    reader.op(|r| {
        let buffer = Box::leak(vec![0; 1 + below(4) as usize].into_boxed_slice());
        call(r.read(buffer));
    });
    reader.op(|r| call(r.closed()));
    reader.op(|r| call(r.ready()));
    reader.op(|r| {
        if ends() && below(5) == 0 {
            call(r.cancel(reason()));
        }
    });
    reader.swap(|r| {
        let mut stream = r.release_lock();
        if below(2) == 0 {
            let waker = waker();
            let mut cx = Context::from_waker(&waker);
            drop(Pin::new(&mut stream).poll_read(&mut cx, &mut [0; 3]));
        }
        (!ends() || below(25) != 0).then(|| stream.get_byob_reader())
    });
}

fn writable_ops(stream: WritableStream<Chunk>) {
    let writer = Shared::new(stream.get_writer());
    if below(2) == 0 {
        writer.op(|w| {
            if below(8) == 0 {
                call(w.close());
            }
        });
    }
    for _ in 0..2 {
        writer.op(|w| call(w.write(Chunk)));
    }
    writer.op(|w| {
        drop(w.enqueue(Chunk));
        w.desired_size();
    });
    writer.op(|w| {
        if let Err(e) = w.try_enqueue(Chunk) {
            drop(format!("{e} {e:?}"));
        }
    });
    writer.op(|w| call(w.closed()));
    writer.op(|w| call(w.ready()));
    writer.op(|w| call(w.flush()));
    writer.op(|w| {
        if below(6) == 0 {
            call(w.close());
        }
    });
    writer.op(|w| {
        if ends() && below(6) == 0 {
            call(w.abort(reason()));
        }
    });

    // `enqueue_when_ready` borrows the writer for as long as it waits.
    let waiting = writer.clone();
    op(move || {
        let Some(writer) = waiting.0.try_borrow_mut().ok().and_then(|mut w| w.take()) else {
            return;
        };
        let waiting = waiting.clone();
        go(async move {
            drop(writer.enqueue_when_ready(Chunk).await);
            let previous = waiting.0.replace(Some(writer));
            drop(previous);
        });
    });

    writer.swap(|w| {
        let mut stream = w.release_lock();
        let waker = waker();
        let mut cx = Context::from_waker(&waker);
        match below(6) {
            0 | 1 => {
                if let Poll::Ready(Ok(())) = Pin::new(&mut stream).poll_ready(&mut cx) {
                    drop(Pin::new(&mut stream).start_send(Chunk));
                }
            }
            2 => drop(Sink::poll_flush(Pin::new(&mut stream), &mut cx)),
            3 => {
                if ends() && below(4) == 0 {
                    drop(Sink::poll_close(Pin::new(&mut stream), &mut cx));
                }
            }
            4 => drop(AsyncWrite::poll_write(
                Pin::new(&mut stream),
                &mut cx,
                &[1, 2],
            )),
            _ => {}
        }
        (!ends() || below(25) != 0).then(|| stream.get_writer())
    });
}

fn readable() -> ReadableStream<Chunk> {
    match below(10) {
        0 => ReadableStream::from_iterator(Chunks)
            .strategy(strategy())
            .spawn(|f| task(f)),
        1 => ReadableStream::from_stream(Chunks)
            .strategy(strategy())
            .spawn(|f| task(f)),
        2 => ReadableStream::try_from_stream(Fallible(Chunks))
            .strategy(strategy())
            .spawn(|f| task(f)),
        _ => ReadableStream::builder(Source)
            .strategy(strategy())
            .spawn(|f| task(f)),
    }
}

fn byte_stream() -> ReadableStream<Bytes, ByteStream> {
    ReadableStream::builder_bytes(Source)
        .high_water_mark(below(8) as usize)
        .spawn(|f| task(f))
}

fn writable() -> WritableStream<Chunk> {
    WritableStream::builder(TestSink(None))
        .strategy(strategy())
        .spawn(|f| task(f))
}

fn transform() -> TransformStream<Chunk, Chunk> {
    let builder = TransformStream::builder(Echo)
        .writable_strategy(strategy())
        .readable_strategy(strategy());
    if below(2) == 0 {
        builder.spawn(|f| task(f))
    } else {
        builder.spawn_parts(|f| task(f), |f| task(f), |f| task(f))
    }
}

fn mode() -> BackpressureMode {
    match below(3) {
        0 => BackpressureMode::SpecCompliant,
        1 => BackpressureMode::SlowestConsumer,
        _ => BackpressureMode::Aggregate,
    }
}

fn pipe_options() -> StreamPipeOptions {
    let abort = AbortController::new();
    let options = StreamPipeOptions::new()
        .signal(abort.signal())
        .prevent_close(below(3) == 0)
        .prevent_abort(below(3) == 0)
        .prevent_cancel(below(3) == 0);
    op(move || match below(8) {
        0 if ends() => abort.abort(reason()),
        _ => use_signal(abort.signal()),
    });
    options
}

fn build() {
    match below(8) {
        0 => readable_ops(readable()),
        1 => byte_ops(byte_stream()),
        2 => writable_ops(writable()),
        3 => {
            let (from, into) = transform().split();
            readable_ops(from);
            writable_ops(into);
        }
        4 => {
            let (a, b) = readable()
                .tee()
                .backpressure_mode(mode())
                .branch1_strategy(strategy())
                .branch2_strategy(strategy())
                .spawn(|f| task(f));
            readable_ops(a);
            readable_ops(b);
        }
        5 => {
            let (a, b) = byte_stream()
                .tee()
                .backpressure_mode(mode())
                .high_water_mark(below(4) as usize)
                .spawn_parts(|f| task(f), |f| task(f), |f| task(f));
            byte_ops(a);
            byte_ops(b);
        }
        6 => {
            let (mut source, mut destination) = (readable(), writable());
            let options = pipe_options();
            task(Box::pin(async move {
                drop(source.pipe_to(&mut destination, Some(options)).await);
                readable_ops(source);
                writable_ops(destination);
            }));
        }
        _ => readable_ops(
            readable()
                .pipe_through(transform(), Some(pipe_options()))
                .spawn(|pipe| {
                    task(Box::pin(async move {
                        let _ = pipe.await;
                    }))
                }),
        ),
    }
}

fn run(seed: u64) {
    SEED.store(seed, SeqCst);
    // The multiplier spreads small seeds over the generator's state, which must not be zero.
    RNG.set(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    CALM.set([1, 6, 40, 250][below(4) as usize]);

    for _ in 0..1 + below(2) {
        build();
    }
    for _ in 0..STEPS {
        PROGRESS.fetch_add(1, SeqCst);
        match below(5) {
            0 | 1 => {
                if let Some(op) = random_op() {
                    op();
                }
            }
            2 if ends() && below(12) == 0 => drop(take_task()),
            _ => {
                if let Some(mut future) = take_task()
                    && poll(&mut future).is_pending()
                {
                    task(future);
                }
            }
        }
    }

    // Dropping what is left runs user code too, which can leave more behind.
    for _ in 0..5 {
        while let Some(future) = take_task() {
            drop(future);
        }
        let ops = OPS.take();
        drop(ops);
    }
}

/// Says which seed failed. It writes past the test harness, which loses what it has captured when a
/// panic in a destructor aborts the process.
fn report_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let seed = SEED.load(SeqCst);
        let inside = *INSIDE.lock().unwrap_or_else(|e| e.into_inner());
        let package = if cfg!(feature = "send") {
            "whatwg_streams"
        } else {
            "whatwg_streams_local_tests"
        };
        let _lost = writeln!(
            std::io::stderr(),
            "reentrancy: panic at seed {seed}, calling back from {inside}:\n{info}\n\
             Replay: REENTRANCY_SEED={seed} cargo test -p {package} --test reentrancy -- --nocapture"
        );
        previous(info);
    }));
}

#[test]
fn user_code_can_call_back_into_a_stream() {
    let replay: Option<u64> = std::env::var("REENTRANCY_SEED")
        .ok()
        .map(|seed| seed.parse().expect("REENTRANCY_SEED is a number"));
    report_panics();

    let (finished, results) = mpsc::channel();
    let search = std::thread::spawn(move || {
        match replay {
            Some(seed) => run(seed),
            None => (0..SEEDS).for_each(run),
        }
        finished.send(CALLED_BACK.take()).unwrap();
    });

    // A call back under a lock never returns without `local`, so a search that stops is a failure.
    let mut last = 0;
    let called_back = loop {
        match results.recv_timeout(Duration::from_secs(30)) {
            Ok(counts) => break counts,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                std::panic::resume_unwind(search.join().unwrap_err())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = PROGRESS.load(SeqCst);
                // The panic hook locks this too, so the guard must not live into the assertion.
                let inside = *INSIDE.lock().unwrap();
                assert_ne!(
                    now,
                    last,
                    "no progress at seed {}, calling back from {inside}",
                    SEED.load(SeqCst)
                );
                last = now;
            }
        }
    };

    if replay.is_none() {
        let missed: Vec<_> = KINDS
            .iter()
            .filter(|kind| !called_back.contains_key(*kind))
            .collect();
        assert!(missed.is_empty(), "never called back from {missed:?}");
        println!("{called_back:?}");
    }
}
