# ADR 0004 — The public surface

- Status: Accepted
- Date: 2026-12-25

## Context

The crate exported whatever its modules contained. `pub mod streams` and `pub use streams::*` made
every internal type that happened to be `pub` part of the interface, and each item had two paths.
Changing one of those types was a breaking change, whether or not anybody could have a use for it.

Inside that surface, several signatures promised something that did not hold:

- `.strategy()` on a byte stream took any strategy and never called its `size()`, so
  `CountQueuingStrategy::new(4)` meant four bytes.
- `error()` and `terminate()` returned a `Result` that was always `Ok`.
- An empty chunk on a byte stream was accepted and dropped. A pull that enqueued nothing else is not
  repeated, so the waiting read hung.
- `read_owned()` with a buffer of length 0 returned a count of 0, which means the end of the stream.
  `BytesMut::with_capacity(n)` is such a buffer.
- `AsyncWrite` covered any chunk with `for<'a> From<&'a [u8]>`. `Bytes`, the crate's own chunk type,
  has only `From<&'static [u8]>`.

A strategy was called under a lock. Two strategies that enqueued on each other's stream from two
threads waited for each other forever.

The standard gives a sink an `AbortSignal` as `controller.signal`. Here the controller had its own
`is_aborted`, `abort_future`, `abort_reason` and `with_abort`, beside an `AbortSignal` type with the
same state under other names. A sink could not pass its abort on to a pipe.

## Decision

**The root of the crate is the only path.** Every module is private, and `lib.rs` lists each export by
name. `tests/public_api.rs` names them all again, so an item cannot leave the list unnoticed. The
modules stay free to change.

[ADR 0005](0005-send-and-local-side-by-side.md) adds one public module, `whatwg_streams::local`, and moves the
list of what both kinds of stream export to `streams/mod.rs`.

**Nothing public names a type that a caller cannot use.** `ReadableStream::from_vec`, `from_iterator`,
`from_stream` and `try_from_stream` return `ReadableStreamBuilder<T, impl ReadableSource<T>>`. The
sources behind them, those of a tee and both ends of a transform are private. `PipeBuilder::new` and
`ReadableByteStreamController::new` are private too, because `pipe_through` and the stream make
those.

**`from_iterator` takes `IntoIterator`, and `from_stream` any `Stream`.** The source holds the stream in
a pinned box, so the result of `stream::unfold` or of an `async` block needs no pinning first.

**Options and modes can grow.** `StreamPipeOptions` and `BackpressureMode` are `#[non_exhaustive]`.
The options are set through methods:

```rust
let options = StreamPipeOptions::new().prevent_close(true).signal(signal);
```

**A strategy is called without a lock, and is `Send + Sync` under the `send` feature.** Any thread that
enqueues can call it, at the same time as another. It can use a stream, its own included.

**A sink gets the stream's `AbortSignal`.** `WritableStreamDefaultController::signal()` returns it, and
the four methods on the controller are gone. `with_abort` moved to `AbortSignal`, where a source, a
transformer or any other code can use it as well.

**Calls that cannot fail return nothing.** `error()` and `terminate()` do nothing on a stream that has
ended, as in the standard. The writable controller's `error()` already returned nothing.

**A byte stream takes a number of bytes.** `.high_water_mark(bytes)` replaces `.strategy()` on the byte
builder. A byte tee has `high_water_mark`, `branch1_high_water_mark` and `branch2_high_water_mark`.

**What would hang or mislead is an error.** Enqueueing an empty chunk on a byte stream and calling
`read_owned()` with a buffer of length 0 return `StreamError::InvalidArgument`. The standard throws a
`TypeError` for both, and checks the argument before the state of the stream, as here.
`read(&mut [])` keeps returning `Ok(0)`, which is what `std::io::Read` does.

**`read_owned()` returns the buffer cut to the bytes it read.** It is empty at the end of the stream. A count
beside a buffer of its first length let `buffer.freeze()` pass on the zeros after the bytes.

**`FromByteSlice` says which chunks `AsyncWrite` can make.** It is implemented for `Bytes`, `BytesMut`,
`Vec<u8>`, `Box<[u8]>`, `Arc<[u8]>` and `Rc<[u8]>`. Other crates implement it for their own chunks.

**`WritableStream::flush(&self)` is a method of the stream.** `SinkExt` and `AsyncWriteExt` both add one,
and with both imported a plain `stream.flush()` did not compile. `close()` already had a method of its
own.

**Every public type is `Debug`, and every builder is `#[must_use]`.** `Debug` prints the name of the type
and asks nothing of the chunk, the source or the sink. `AbortSignal` prints whether it has fired, and
its reason.

**`spawn_ref`, `spawn_parts_ref` and `TeeConfig` are gone.** `spawn` takes any `FnOnce`, and a
reference to a function is one. Nothing read a `TeeConfig`.

## Consequences

Wins:

- Internal types can change without a breaking release, and so can the list of pipe options.
- The mistakes listed above are compile errors, or errors at the call that makes them.
- A sink can stop a pipe of its own with the abort that stops the sink.
- Two threads can measure chunks at the same time, and a strategy cannot deadlock on the crate's lock.

Costs:

- The builder that a `from_*` constructor returns has no name to put in a struct field. The stream it
  makes has one.
- Under `send`, a strategy with a `Cell` does not compile. It needs an atomic or a `Mutex`, and one that
  updates several values together has to order that itself.
- `controller.error(e)` cannot be the last expression of a hook, which returns a `StreamResult`.
- A source that passes on an empty read with `controller.enqueue(chunk)?` now fails its stream. It has
  to close the stream instead, or skip the chunk.
- A chunk type of another crate, such as a `SmallVec<[u8; 64]>`, was writable through `AsyncWrite` if it had
  the `From`. It now needs a newtype.
- `stream.flush()` returns a `StreamError` where a file imports only `AsyncWriteExt` and used to get an
  `io::Error`. `?` converts it, and a function that returned the call's result needs
  `Ok(stream.flush().await?)`. A plain call on a stream reaches this method and not the trait's.
- The future of `stream.flush()` is not `Unpin`, which `SinkExt::flush` was. A caller that passes it
  to `futures::future::select`, or to anything else that needs `Unpin`, pins it with `pin!` or calls
  `SinkExt::flush(&mut stream)`.
- Each new export is added by hand to `streams/mod.rs`, or to `lib.rs`, and to the export test. A type without
  `Debug` fails a lint.

## Alternatives rejected

- **Keep `pub mod streams`, with `#[doc(hidden)]` on the internals.** Hidden items can still be named, so
  somebody will depend on them.
- **Export the ready-made sources by name.** `ReadableStreamBuilder<T, IteratorSource<I>>` can be put in a
  field. It also fixes how each source is built, and the box in `from_stream` could not have been added
  without a breaking change.
- **Keep the strategy lock and document the deadlock.** It needs two strategies that use each other's
  streams, which is rare, and then hangs a program with no message. The lock also cost every enqueue
  something, for state that hardly any strategy has.
- **Rename the controller's abort methods to match `AbortSignal`.** The two would then agree, and a sink
  still could not give its abort to anything that takes a signal.
- **Keep the `Result` of `error()`, and return `Err` when the stream has already ended.** The standard
  ignores such a call. A source that fails because its stream was cancelled would have to handle an error
  about its error.
- **Accept only `ByteLengthQueuingStrategy` on a byte stream.** The mark is the one thing in it that a byte
  stream uses.
- **Keep ignoring an empty chunk, and pull again.** A source at the end of its file would then be pulled
  in a loop, with nothing to stop it.
- **Return the empty buffer and 0 from `read_owned()`, and document it.** `with_capacity` is how buffers for
  reading are usually made, and a read loop cannot tell the result from the end of the stream.
- **A bound of `From<Vec<u8>>` for `AsyncWrite`.** `Bytes` has it and `BytesMut` does not. It would also make
  each write allocate a `Vec` even where the chunk is built in another way.
- **Implement `FromByteSlice` for every `T: for<'a> From<&'a [u8]>`.** That would spare own chunk types a
  migration. Rust then refuses the one for `Bytes`, because the `bytes` crate could add that `From` later.
- **A derived `Debug`.** It would exist only for chunks, sources and sinks that are `Debug`, so generic code
  could not count on it.

## Migration

| Before | After |
| --- | --- |
| `whatwg_streams::streams::readable::ReadableStream` | `whatwg_streams::ReadableStream` |
| `ReadableStreamBuilder::from_vec(items)`, and the other `from_*` | `ReadableStream::from_vec(items)` |
| `fn numbers() -> ReadableStreamBuilder<u32, IteratorSource<…>>` | `fn numbers() -> ReadableStreamBuilder<u32, impl ReadableSource<u32>>` |
| `PipeBuilder::new(source, transform, options)` | `source.pipe_through(transform, options)` |
| `builder.spawn_ref(&spawner)` | `builder.spawn(spawner)` |
| `builder.spawn_parts_ref(&a, &b, &c)` | `builder.spawn_parts(a, b, c)` |
| `ReadableStream::from_stream(Box::pin(stream))` | `ReadableStream::from_stream(stream)`. The old form compiles too |
| `StreamPipeOptions { prevent_close: true, ..Default::default() }` | `StreamPipeOptions::new().prevent_close(true)` |
| `StreamPipeOptions { signal: Some(controller.signal()), ..Default::default() }` | `StreamPipeOptions::new().signal(controller.signal())` |
| `match mode { … }` naming every `BackpressureMode` | add a `_` arm |
| `struct Measured(Cell<usize>)` as a strategy under `send` | `struct Measured(AtomicUsize)` |
| `controller.is_aborted()` | `controller.signal().aborted()` |
| `controller.abort_future().await` | `controller.signal().aborted_future().await` |
| `controller.abort_reason()` | `controller.signal().reason()` |
| `controller.with_abort(work).await?` | `controller.signal().with_abort(work).await?` |
| `controller.error(error)?;` | `controller.error(error);` |
| `controller.terminate()` as the last expression of a hook | `controller.terminate(); Ok(())` |
| `ReadableStream::builder_bytes(source).strategy(ByteLengthQueuingStrategy::new(4096))` | `ReadableStream::builder_bytes(source).high_water_mark(4096)` |
| `byte_stream.tee().branch1_strategy(CountQueuingStrategy::new(4096))` | `byte_stream.tee().branch1_high_water_mark(4096)` |
| `reader.read_owned(BytesMut::with_capacity(4096)).await?` | `reader.read_owned(BytesMut::zeroed(4096)).await?` |
| `let (buffer, n) = reader.read_owned(buffer).await?;` | `let buffer = reader.read_owned(buffer).await?;` and `buffer.len()` |
| `reader.read_owned(buffer)` with the buffer of the read before | `buffer.resize(4096, 0);` first |
| `controller.enqueue(bytes)?;` with bytes that may be empty at the end | `if bytes.is_empty() { controller.close()?; } else { controller.enqueue(bytes)?; }` |
| `impl From<&[u8]> for Frame`, for `AsyncWrite` | `impl FromByteSlice for Frame` |

A source that has nothing to pass on for now, and is not at its end, waits for the next chunk inside
`pull()`. Returning from it without an enqueue leaves the read waiting.

## Validation

`tests/public_api.rs` names every export, and asks `Debug` of every type with a chunk that has none.

`tests/public_surface.rs` pins the behaviour:

- `from_iterator_accepts_a_collection`, `from_stream_accepts_unfold` and
  `try_from_stream_accepts_try_unfold`
- `strategies_on_two_threads_do_not_deadlock` and `writers_on_two_threads_do_not_deadlock`
- `a_sink_passes_its_signal_to_a_pipe` and `with_abort_returns_the_reason_or_the_result`
- `byte_hwm_is_bytes`, `a_byte_tee_takes_a_mark_for_each_branch` and
  `a_byte_tee_gives_each_branch_its_own_mark`
- `empty_enqueue_is_an_error`, `empty_read_owned_is_an_error` and `read_owned_returns_only_the_bytes_read`
- `bytes_stream_is_async_write` and `a_stream_flushes_with_both_extension_traits_in_scope`
- `error_and_terminate_return_nothing` and `a_builder_dropped_unused_is_a_warning`

`lib.rs` and the documentation of `StreamPipeOptions` hold a `compile_fail` example for the private
modules, the types that can grow, a strategy that is not `Sync`, an unused builder and the error macro.
Each stands beside one that compiles and differs by a line.
