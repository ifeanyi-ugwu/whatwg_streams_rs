# ADR 0003 — Readers and writers that consume their stream

- Status: Accepted
- Date: 2026-12-25

## Context

In the WHATWG standard a stream is locked while it has a reader or a writer. `getReader()` on a
locked stream throws, and so do `cancel()`, `abort()`, `close()` and `pipeTo()`. JavaScript needs a
flag for that, because any number of variables can refer to one stream.

Rust can express the rule through ownership, but the crate kept the flag. `get_reader()` took
`&self` and returned a `Result` with the reader and a second handle marked `Locked`, while the
first handle stayed usable:

- Every caller handled an error that only its own mistake could produce.
- Every method had to check the flag. `WritableStream::abort()` and `close()` did not, so a stream
  could be aborted behind its writer's back.
- `pipe_to()` consumed the source, so `prevent_cancel` left the source open with nobody able to
  read it.

The handles also carried the type of their source or sink, as in `ReadableStream<T, Source, K>`. Two
streams of `u32` from different sources had different types. They could not share a struct field, a
`Vec` or the arms of a `match`, and code that passed a stream on had to name or stay generic over a
type that it never used.

## Decision

A stream has one handle at a time, and the handle's type says only what comes out or goes in:

```rust
pub struct ReadableStream<T, K = DefaultStream>;   // K is DefaultStream or ByteStream
pub struct WritableStream<T>;

impl<T, K> ReadableStream<T, K> {
    fn get_reader(self) -> ReadableStreamDefaultReader<T, K>;
    async fn pipe_to(
        &mut self,
        destination: &mut WritableStream<T>,
        options: Option<StreamPipeOptions>,
    ) -> StreamResult<()>;
    fn pipe_through<O>(
        self,
        transform: TransformStream<T, O>,
        options: Option<StreamPipeOptions>,
    ) -> PipeBuilder<T, O, K>;
    fn tee(self) -> TeeBuilder<T, K>;
}
impl ReadableStream<Bytes, ByteStream> { fn get_byob_reader(self) -> ReadableStreamBYOBReader; }
impl<T> WritableStream<T> { fn get_writer(self) -> WritableStreamDefaultWriter<T>; }
```

**Taking a reader or a writer moves the stream into it.** `release_lock()` moves it back out. Using a
stream that has a reader or a writer does not compile, so there is no lock flag, no `locked()` and no
error to handle.

**Dropping a reader or a writer drops the stream.** It is the only handle, so its end is the
stream's. `release_lock()` is the way to keep the stream.

**A writer is not `Clone`.** Two writers would be two handles. Its methods take `&self`, so tasks can
share one through an `Arc`, or an `Rc` with the `local` feature. The last owner to go drops the
stream. A reader is shared in the same way.

**A pipe borrows both ends.** Neither can be used while the pipe runs, which is the lock that the
standard puts on them. Both are usable once it returns or is dropped. Dropping it closes, aborts and
cancels nothing, unless it had already begun to shut down. Having the ends back is what gives
`prevent_cancel`, `prevent_abort` and `prevent_close` their purpose: the end that was spared can be
piped again or read by hand.

**A pipe puts back what it has not written.** It can be holding a chunk when it fails or is dropped:
one that it has read, and that the destination has no room for or refuses. While the pipe owned the
source, nobody could have missed that chunk. Now it goes back to the front of the source's queue, and
the next read returns it.

**`pipe_through` owns its ends.** Its caller keeps only the output. If the output is dropped while
`transform()` is stuck, nobody is left who could want the result. The pipe sends its last request to
each end and lets go of the handles, and the transform drops the stuck call. A plain `pipe_to()`
cannot do that, because the destination is the caller's. It waits for the call to return.

**A pipe passes an abort on, even when it is late.** The pipe waits for its last write also when the
destination has failed, and before its close it waits for chunks that were queued there earlier. Such a
write may end only when the sink is told to abort. If the destination has failed, a signal that fires
during the wait reaches the sink, and the pipe still returns the error that it had stopped for.
Section 6 of [the divergences](../explainers/spec-divergences.md) compares this with the standard.

**`desired_size()` of a writer is an `Option<isize>`.** It goes below zero when more is queued than
the high-water mark allows, as in the standard and as on the readable side. `Some(0)` alone does not
tell a full queue from one that is far over its mark.

**The marker trait is sealed.** `StreamTypeMarker` says which of the two kinds a stream is. Its
associated type is internal, so an implementation outside the crate would have no use.

## Consequences

Wins:

- A second reader, a `close()` behind a writer's back and a read during a pipe are compile errors.
- Getters return the reader or the writer, with no `Result` and no spare handle.
- Streams with the same chunk type have the same type, whatever source or sink they were made from. A byte
  stream is the exception: a `ReadableStream<Bytes>` is a default stream, and one from `builder_bytes` is a
  `ReadableStream<Bytes, ByteStream>`.
- A source outlives a pipe that failed, with every unwritten chunk that the pipe held.

Costs:

- Letting a reader or a writer go out of scope ends the stream. Code that relied on the scope to
  unlock it has to call `release_lock()`.
- A stream cannot be closed or aborted from outside while a pipe borrows it. A pipe is stopped with
  the `signal` of its options, or by dropping it. A sink can fail its own stream at any time through
  a controller cloned in `start()`.
- Both ends of a `pipe_to()` have to be `mut`.
- A task that runs a pipe has to own both ends, and return them if they are wanted afterwards.
- Whether a stream is in use cannot be asked at run time. Code that shares one between owners keeps
  an `Option` of the stream behind its own lock.
- A plain `pipe_to()` still waits for a stuck `transform()` or `write()` unless its signal fires.

## Alternatives rejected

- **Keep `&self` getters and the lock flag, and check the flag everywhere.** That is the standard's
  model, and it would have closed the hole in `abort()` and `close()`. Each new method would need the
  same check, and a missing one shows up only when somebody misuses the stream. Every caller would
  keep a `Result` for a mistake that the compiler can find.
- **Keep `Locked` and `Unlocked` handles, with getters that consume.** The locked handle has nothing
  to offer that the reader does not, and it doubles the types that a caller sees.
- **Keep the source and sink parameters, and add an `erase()` method.** Nothing reads them after
  the stream is built, because the task owns the source or the sink. Callers would have to know to
  call `erase()` before they can store a stream, and libraries would disagree on which form to
  return.
- **Give readers a lifetime, as in `get_reader(&mut self) -> Reader<'_>`.** Dropping the reader would
  then unlock the stream. Such a reader cannot move into a spawned task without its stream, and that
  is where most readers and writers are used.
- **Let `pipe_to()` consume both ends and return them.** A dropped pipe would lose them, and dropping
  it is one of the ways to stop it.
- **Drop the stuck call for a plain `pipe_to()` too.** The caller may still read the transform's
  output or write to it after the pipe, so the call may still be wanted.

## Migration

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
| `source.pipe_to(&destination, None).await?;` | `source.pipe_to(&mut destination, None).await?;`, with both `mut` |
| `destination.abort(reason).await?;` during a pipe | `controller.abort(reason);`, with its signal in the pipe's options |
| `let (a, b) = stream.tee().spawn(spawn)?;` | `let (a, b) = stream.tee().spawn(spawn);` |
| `let writable = transform.writable();` and `readable()` | `let (readable, writable) = transform.split();` |
| `let room: Option<usize> = writer.desired_size();` | `let room: Option<isize> = writer.desired_size();` |
| `writer.desired_size() == Some(0)` as a test for a full queue | `writer.desired_size().is_some_and(\|room\| room <= 0)` |

A pipe that runs in a task gives its ends back like this:

```rust
let pipe = tokio::spawn(async move {
    let result = source.pipe_to(&mut destination, Some(options)).await;
    (source, destination, result)
});
```

## Validation

The documentation of `get_reader`, `get_writer`, `pipe_to` and `WritableStreamDefaultWriter` holds a
`compile_fail` example for each misuse, beside one that compiles and differs by a line.

`tests/stream_handles.rs` pins the behaviour:

- `streams_from_different_sources_share_a_type`
- `prevent_cancel_returns_a_usable_source`
- `writer_desired_size_goes_negative`
- `dropped_pipe_returns_its_held_chunk`, `dropped_pipe_returns_its_held_bytes` and
  `a_refused_write_returns_the_chunk_to_the_source`
- `dropped_output_ends_a_pipe_with_a_stuck_transform`,
  `dropped_output_ends_a_pipe_whose_transform_is_stuck_in_start` and
  `a_plain_pipe_waits_for_a_stuck_transform`
- `late_signal_ends_a_stuck_write`, `late_signal_ends_a_write_that_the_pipe_did_not_make` and
  `late_signal_with_prevent_abort_leaves_the_sink_alone`
