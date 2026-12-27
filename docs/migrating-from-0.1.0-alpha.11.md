# Migrating from 0.1.0-alpha.11

This guide covers the breaking changes between `0.1.0-alpha.11` and `0.1.0-alpha.12`. A requirement of `"0.1.0-alpha.11"` also accepts
later alphas, so `cargo update` can bring them in. `"=0.1.0-alpha.11"` holds them back.

The compiler finds most of what has to change. It does not find the changes in
[the last section](#what-the-compiler-does-not-report). Read that one even if your code still builds.

- [`local` streams](#local-streams)
- [Streams, readers and writers](#streams-readers-and-writers)
- [Pipes and tees](#pipes-and-tees)
- [Sources, sinks and transformers](#sources-sinks-and-transformers)
- [Builders and strategies](#builders-and-strategies)
- [Byte streams](#byte-streams)
- [Errors](#errors)
- [What the compiler does not report](#what-the-compiler-does-not-report)

The [ADRs](adr/) have the reasons. In the tables, `spawn` stands for `tokio::spawn` or any other function that runs a
future.

## `local` streams

The `local` feature no longer replaces the types at the root of the crate. It adds the module `whatwg_streams::local`,
and both features can be on in one build. The dependency line stays as it is.

| Before | After |
| --- | --- |
| `use whatwg_streams::{ReadableStream, StreamResult};` | `use whatwg_streams::local::{ReadableStream, StreamResult};` |

Nothing changes in the imports of code that uses the default features.
[ADR 0005](adr/0005-send-and-local-side-by-side.md)

## Streams, readers and writers

A reader or a writer takes its stream, and `release_lock()` gives the stream back. There is no lock to check, and no
`Result` for a stream that is locked already. The types of the source, the sink and the lock are gone from the
signatures.

```rust
// Before
async fn total<S>(stream: ReadableStream<u32, S, DefaultStream>) -> StreamResult<u32> {
    let (_locked, reader) = stream.get_reader()?;
    let mut total = 0;
    while let Some(n) = reader.read().await? {
        total += n;
    }
    Ok(total)
}

// After
async fn total(stream: ReadableStream<u32>) -> StreamResult<u32> {
    let reader = stream.get_reader();
    let mut total = 0;
    while let Some(n) = reader.read().await? {
        total += n;
    }
    Ok(total)
}
```

| Before | After |
| --- | --- |
| `ReadableStream<T, MySource, DefaultStream>` | `ReadableStream<T>` |
| `ReadableStream<Bytes, MySource, ByteStream>` | `ReadableStream<Bytes, ByteStream>` |
| `WritableStream<T, MySink>` | `WritableStream<T>` |
| `ReadableStreamDefaultReader<T, MySource, DefaultStream, Locked>` | `ReadableStreamDefaultReader<T>` |
| `ReadableStreamBYOBReader<MySource, Locked>` | `ReadableStreamBYOBReader` |
| `WritableStreamDefaultWriter<T, MySink>` | `WritableStreamDefaultWriter<T>` |
| `let (_locked, reader) = stream.get_reader()?;` | `let reader = stream.get_reader();` |
| `let (_locked, reader) = stream.get_byob_reader()?;` | `let reader = stream.get_byob_reader();` |
| `let (_locked, writer) = stream.get_writer()?;` | `let writer = stream.get_writer();` |
| `ReadableStreamDefaultReader::new(stream)` | `stream.get_reader()` |
| `drop(reader); stream.cancel(None).await?;` | `reader.release_lock().cancel(None).await?;` |
| `writer.release_lock()?; stream.close().await?;` | `writer.release_lock().close().await?;` |
| `let other = writer.clone();` | `let writer = Arc::new(writer); let other = Arc::clone(&writer);` |
| `if !stream.locked() { … }` | not needed: a stream that can be named is not locked |
| `let room: Option<usize> = writer.desired_size();` | `let room: Option<isize> = writer.desired_size();` |
| `writer.desired_size() == Some(0)` as a test for a full queue | `writer.desired_size().is_some_and(\|room\| room <= 0)` |
| `whatwg_streams::streams::readable::ReadableStream`, and other paths through modules | `whatwg_streams::ReadableStream` |

[ADR 0003](adr/0003-consuming-readers-and-writers.md)

## Pipes and tees

`pipe_to()` borrows both ends for as long as it runs, and the caller has them back afterwards.

| Before | After |
| --- | --- |
| `source.pipe_to(&destination, None).await?;` | `source.pipe_to(&mut destination, None).await?;`, with both `mut` |
| `destination.abort(reason).await?;` during a pipe | `controller.abort(reason);`, with the signal of that `AbortController` in the pipe's options |
| `StreamPipeOptions { prevent_close: true, ..Default::default() }` | `StreamPipeOptions::new().prevent_close(true)` |
| `StreamPipeOptions { signal: Some(controller.signal()), ..Default::default() }` | `StreamPipeOptions::new().signal(controller.signal())` |
| `PipeBuilder::new(source, transform, options)` | `source.pipe_through(transform, options)` |
| `let (a, b) = stream.tee().spawn(spawn)?;` | `let (a, b) = stream.tee().spawn(spawn);` |
| `match mode { … }` naming every `BackpressureMode` | add a `_` arm |
| `let writable = transform.writable();` and `readable()` | `let (readable, writable) = transform.split();` |

A task that runs a pipe has to own both ends, and returns them if they are wanted later:

```rust
let pipe = tokio::spawn(async move {
    let result = source.pipe_to(&mut destination, None).await;
    (source, destination, result)
});
```

[ADR 0003](adr/0003-consuming-readers-and-writers.md), [ADR 0004](adr/0004-public-surface.md)

## Sources, sinks and transformers

The reason of a cancel or an abort is the error itself, where it was a `String`. `error()` and `terminate()` return
nothing. A sink's controller has one `signal()` in place of four methods.

```rust
// Before
impl WritableSink<Vec<u8>> for Upload {
    async fn write(
        &mut self,
        chunk: Vec<u8>,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        controller.with_abort(send(chunk)).await?
    }

    async fn abort(&mut self, reason: Option<String>) -> StreamResult<()> {
        self.discard(&reason.unwrap_or_default()).await
    }
}

// After
impl WritableSink<Vec<u8>> for Upload {
    async fn write(
        &mut self,
        chunk: Vec<u8>,
        controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        controller.signal().with_abort(send(chunk)).await?
    }

    async fn abort(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        let reason = reason.map(|reason| reason.to_string());
        self.discard(&reason.unwrap_or_default()).await
    }
}
```

| Before | After |
| --- | --- |
| `async fn cancel(&mut self, reason: Option<String>)` | `reason: Option<StreamError>`, and the same for `abort` |
| `reason.as_deref()` | `reason.map(\|r\| r.to_string())`, and `.as_deref()` on that |
| `controller.error(error)?;` | `controller.error(error);` |
| `controller.error(error)` as the last expression of a hook | `controller.error(error); Ok(())` |
| `controller.terminate()` as the last expression of a hook | `controller.terminate(); Ok(())` |
| `controller.is_aborted()` | `controller.signal().aborted()` |
| `controller.abort_future().await` | `controller.signal().aborted_future().await` |
| `controller.abort_reason()` | `controller.signal().reason()` |
| `controller.with_abort(work).await?` | `controller.signal().with_abort(work).await?` |
| `Err(StreamError::Aborted(controller.abort_reason()))` | `Err(controller.signal().reason().unwrap_or(StreamError::Aborted))` |

[ADR 0002](adr/0002-typed-cancel-and-abort-reasons.md), [ADR 0004](adr/0004-public-surface.md)

## Builders and strategies

| Before | After |
| --- | --- |
| `ReadableStreamBuilder::from_vec(items)`, and the other `from_*` | `ReadableStream::from_vec(items)` |
| `fn numbers() -> ReadableStreamBuilder<u32, IteratorSource<…>>` | `fn numbers() -> ReadableStreamBuilder<u32, impl ReadableSource<u32>>` |
| `ReadableStream::from_stream(Box::pin(stream))` | `ReadableStream::from_stream(stream)`. The old form compiles too |
| `builder.spawn_ref(&spawn)` | `builder.spawn(spawn)` |
| `builder.spawn_parts_ref(&a, &b, &c)` | `builder.spawn_parts(a, b, c)` |
| `struct Measured(Cell<usize>)` as a strategy | `struct Measured(AtomicUsize)`. The `Send` streams ask for `Send + Sync`. Those of `local` still take a `Cell` |

[ADR 0004](adr/0004-public-surface.md)

## Byte streams

A byte stream always counts bytes, so its builder takes the mark alone. `read_owned()` returns the buffer cut to the
bytes that were read.

| Before | After |
| --- | --- |
| `ReadableStream::builder_bytes(source).strategy(ByteLengthQueuingStrategy::new(4096))` | `ReadableStream::builder_bytes(source).high_water_mark(4096)` |
| `byte_stream.tee().branch1_strategy(CountQueuingStrategy::new(4096))` | `byte_stream.tee().branch1_high_water_mark(4096)` |
| `let (buffer, n) = reader.read_owned(buffer).await?;` | `let buffer = reader.read_owned(buffer).await?;` and `buffer.len()` |
| `reader.read_owned(buffer)` with the buffer of the read before | `buffer.resize(4096, 0);` first |
| `reader.read_owned(BytesMut::with_capacity(4096))` | `reader.read_owned(BytesMut::zeroed(4096))`. An empty buffer is an error |
| `impl From<&[u8]> for Frame`, to write through `AsyncWrite` | `impl FromByteSlice for Frame`. `Bytes`, `Vec<u8>` and other common types have it |

[ADR 0004](adr/0004-public-surface.md)

## Errors

`StreamError` has a variant for each state that a stream can be in, and an error of your own keeps its type through
pipes and transforms. The enum is `#[non_exhaustive]`.

| Before | After |
| --- | --- |
| `match error { … }` naming every variant | add a `_` arm |
| `abort(Some(text))` with a `String` | `abort(Some(text.into()))` |
| `abort(Some(error.to_string()))` | `abort(Some(StreamError::other(error)))`, or `abort(Some(error))` for a `StreamError` |
| `matches!(error, StreamError::Aborted(_))` | `signal.aborted()`, or a comparison with the reason. `StreamError::Aborted` is an abort without one |
| `StreamError::Other(e) => e.downcast_ref::<E>()` | `error.downcast_ref::<E>()` |
| `StreamError::Other(e.into())` with a boxed error | `StreamError::other_boxed(e)` |
| `stream.flush().await` through `AsyncWriteExt`, as the `io::Result` that a function returns | `Ok(stream.flush().await?)`. The call reaches `WritableStream::flush()`, which returns a `StreamError` |

[ADR 0002](adr/0002-typed-cancel-and-abort-reasons.md)

## What the compiler does not report

### Handles and calls

| Code | `0.1.0-alpha.11` | `0.1.0-alpha.12` |
| --- | --- | --- |
| A reader goes out of scope | the stream is unlocked | the stream ends and its source is dropped. Call `release_lock()` to keep it |
| A writer goes out of scope | the stream is unlocked | the queued chunks are written, and the sink is dropped without a `close()` |
| The last handle of a writable is dropped with chunks queued | the chunks are lost | the chunks are written |
| `close()`, `abort()`, `cancel()` or `flush()` whose future is not polled | does nothing | takes effect at the call. Dropping the future does not take it back |
| `write()` after a `close()` that was not polled | accepted | refused |
| `_ = writer.close(), if done` in `tokio::select!` | closes only if `done` | closes in either case. Write `_ = async { writer.close().await }, if done` |
| `read()` whose future is dropped after its first poll | can lose a chunk | gives the chunk back |
| `read()` that waits when the stream is cancelled | `Err(Canceled)` | `Ok(None)` |
| `closed()` of a writer after an abort | reports at once | waits for the sink to finish. `ready()` reports at once |
| `next()` on a stream that has failed | the error, every time | the error once, then `None` |
| `writer.desired_size()` with more queued than the mark | the last value that was not negative | a negative number |
| `controller.desired_size()` right after `enqueue()` | unchanged | lower by the chunk's size |

[ADR 0003](adr/0003-consuming-readers-and-writers.md), [ADR 0007](adr/0007-calls-take-effect-when-made.md)

### When a source is pulled

| Stream | `0.1.0-alpha.11` | `0.1.0-alpha.12` |
| --- | --- | --- |
| `from_vec`, `from_iterator`, `from_stream` | takes one item before the first read | takes an item when it is read |
| `builder_bytes` | a default mark of 1 byte, so it pulls ahead after the first read | a default mark of 0, so it pulls only while a read waits |
| `from_vec` of an empty `Vec` | closes without a read, so `closed()` resolves | closes when it is read, and `closed()` waits until then |
| The branches of a byte `tee()` | a default mark of 1 byte each, so the source is pulled ahead of the reads | a default mark of 0, so it is pulled only while a branch is read |
| `builder` | pulls once before the first read | unchanged |

`.strategy(CountQueuingStrategy::new(1))` and `.high_water_mark(1)` bring the old marks back.

### Bytes in and out

| Code | `0.1.0-alpha.11` | `0.1.0-alpha.12` |
| --- | --- | --- |
| `AsyncWriteExt::write(&mut stream, ..).await` | waits for the sink and returns its error | returns `Ok` once the chunk is queued. A failure shows up on a later write, `flush()` or `close()`, so call one of the last two to learn the outcome |
| `request.respond(0)` in a source | the read completes with 0 bytes | returns `Err`, and the read goes on waiting. A source that ignores the result hangs its reader. Call `controller.close()` at the end of the data |
| `request.respond(n)` with more than the buffer holds | returns `Err`, and the read fails | returns `Err`, and the read goes on waiting. Pass the error on with `?` to fail the stream |

### Pipes and transforms

| Situation | `0.1.0-alpha.11` | `0.1.0-alpha.12` |
| --- | --- | --- |
| The source of a pipe fails | the sink's `abort` gets the message | it gets the error, and `downcast_ref` finds its type |
| `prevent_close`, and the last write fails | `Ok` | that error |
| The writable side of a transform is dropped without a `close()` | a read of the output waits for ever | `Err(WritableDropped)` after the last chunk |
| The readable side is cancelled during a `transform()` that is stuck | the cancel waits | the call is dropped, and `Transformer::cancel()` runs |
| `desired_size()` of a transform's controller after `terminate()` | `None` | `Some(0)` |

### Errors that code compares

| Situation | `0.1.0-alpha.11` | `0.1.0-alpha.12` |
| --- | --- | --- |
| Any call after `abort(Some(reason))` | `Aborted(Some(text))` | the reason |
| A pipe whose signal fired with a reason | `Aborted(Some(text))` | the reason |
| `with_abort()` when the stream is aborted with a reason | `Aborted(None)` | the reason |
| A pipe into a closed destination | `Other`, with the text `cannot pipe to a closed writable stream` | `DestinationClosed` |
| An `AsyncWrite` close that is refused because the stream is closing | `ErrorKind::Other` | `ErrorKind::BrokenPipe` |
| `AsyncRead` on a stream that failed with an `io::Error`, such as `TimedOut` | `ErrorKind::Other` | the kind of that error |
| A write after `terminate()` | `Other`, with the text `Terminated` | `Terminated` |
| A second `close()` | `Other`, with the text `stream is already closing or closed` | `Closing` or `Closed` |
| `error.source()` of an error of your own | your error | the source of your error. `downcast_ref` returns yours |
| `enqueue()` of an empty chunk on a byte stream | ignored | `Err(InvalidArgument)`. A source that has reached its end calls `close()` |

[ADR 0002](adr/0002-typed-cancel-and-abort-reasons.md), [ADR 0004](adr/0004-public-surface.md)
