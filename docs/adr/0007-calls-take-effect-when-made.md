# ADR 0007 — Calls take effect when they are made

- Status: Accepted
- Date: 2026-12-26

## Context

In the standard a call on a stream, a reader or a writer takes effect when it is made, and its promise reports
the outcome. Here only `write()` and `enqueue()` did. `close()`, `abort()`, `cancel()`, `flush()` and `read()` were
`async fn`s, which do nothing until their future is first polled:

- A chunk written after `writer.close()` was accepted, if nobody had polled the close yet.
- `let _ = writer.close();` never closed the stream, and `drop(writer.abort(None))` aborted nothing.
- Of two reads, the one polled first got the first chunk, whichever was called first.

The type of a call did not say which kind it was. Both return a future.

## Decision

**`close()`, `abort()`, `cancel()`, `flush()` and `read()` make their request before they return**, on every handle
that has them. That includes both kinds of reader and `read_owned()`. Each is a `fn` that returns
`impl Future + use<..>`, as `write()` is.

**Dropping the future does not take the request back.** The stream still closes, aborts or cancels.

**The stream refuses at once what comes after the end.** After an `abort()` or a controller's `error()`, writes fail
and `desired_size()` is `None`. After a reader's `cancel()`, the controller's `enqueue()` fails and
`is_closed_or_errored()` is true. The sink or the source hears of it when the stream's task runs.

**A read is the exception, and still loses nothing.** Dropping its future gives up its turn, and a chunk that it had
goes back to its place in the queue. A read takes its chunk, or its place in line, at the call.

**The futures borrow nothing but a buffer.** They can move into a task of their own.

**A read that still waits when its reader is released fails with `StreamError::ReaderReleased`.** The standard
rejects it too, and its chunk goes to the next reader. Dropping the reader does the same and ends the stream, which
[ADR 0003](0003-consuming-readers-and-writers.md) decides. Section 12 of
[the divergences](../explainers/spec-divergences.md) compares that with the standard.

**A `ready()` or a `closed()` fails when its reader or its writer goes first**, with `ReaderReleased` or
`WriterReleased`. The standard rejects both promises. One that was over before that reports what it had waited for.
The writes, the flushes, the close and the abort of a writer go on without it. Section 13 of the divergences is about
the writer.

**Four calls stay lazy:**

- `enqueue_when_ready()` does nothing until it is polled, and dropping it before it finds room writes nothing.
  [ADR 0006](0006-enqueue-when-ready.md) gives the reasons: a queue of chunks from futures that nobody polls would
  have no limit.
- `pipe_to()` borrows both ends and is the pipe. Nothing moves unless it is polled.
- `ready()` and `closed()` ask for nothing that has an order. A reader's `ready()` counts as demand while it waits,
  which begins at its first poll.

The `Stream`, `AsyncRead`, `Sink` and `AsyncWrite` implementations are driven by polls, as their traits require.

## Consequences

Wins:

- Calls take effect in the order in which the code makes them, also when their futures are awaited in another order.
- Two reads can be in flight, and each gets the chunk that its place in the code says.
- A close or an abort that nobody waits for needs no task: `drop(writer.close())` is enough.

Costs:

- **A future that is made and not used has an effect.** The compiler still warns that an unused future does
  nothing, which is false for these. `drop(..)` or `let _ = ..` says that it is meant. Clippy's
  `let_underscore_future` objects to the second.
- **`tokio::select!` makes the call of a branch that its `if` turns off.** `_ = writer.close(), if done` closes the
  stream whatever `done` is. An `async` block around the call puts it off.
- **A read that is made and dropped can still have asked the source for a chunk.** It arrives, and stays queued.
- **A task that only watches a stream cannot do it without a share of the reader or the writer.** The share keeps the
  stream open. If the producers drop their shares of a writer without a `close()` or an `abort()`, the task waits for
  ever.
- **A read of a byte stream takes longer than a lazy one.** On an Apple laptop, with one thread, a release build and
  chunks that are already queued, an enqueue and a `read()` take about 170 ns together instead of 125, and four
  enqueues with a BYOB read across them about 255 ns instead of 185. The bytes stay in their chunks until the future is polled, so that they can go back.

## Alternatives rejected

- **Keep them lazy, and say so on each method.** That is what an `async fn` usually does. The writes and the close of
  one stream would still act by different rules, and code translated from JavaScript would compile and act in
  another order.
- **Make `write()` lazy as well.** All the calls would then agree. A write whose future is dropped would be lost, and
  `writer.write(chunk)` without an await, which the standard allows, would do nothing.
- **Copy into the buffer of a BYOB `read()` at the call.** It saves the kept chunks. Bytes that were copied cannot go
  back to the queue in the chunks they came in, and an earlier read that is dropped later could then not find
  their place among its own.
- **Let a read keep its stream alive until it is over.** The stream would then outlast its last handle for as long
  as a forgotten future exists, and a source could wait for a reader that nobody can reach.
- **Let the waits of a writer outlive it.** A dropped writer would then end them with `TaskDropped`, which is also the
  error of a task that panicked, and a released one would leave them to report on whoever writes next.
- **`#[must_use]` with a message of its own.** The compiler gives it beside the warning for the future, which stays.

## Migration

Code that awaits each call where it makes it does not change.

| Before | After |
| --- | --- |
| `let closed = writer.close(); writer.write(last).await?; closed.await?;` | `writer.write(last).await?; writer.close().await?;` |
| `let flushed = writer.flush(); writer.enqueue(chunk)?; flushed.await?;`, to include the chunk | `writer.enqueue(chunk)?; writer.flush().await?;` |
| `let abort = writer.abort(None);`, kept to be awaited if it is needed | `let abort = async { writer.abort(None).await };` |
| `_ = writer.close(), if done => { … }` in `tokio::select!` | `_ = async { writer.close().await }, if done => { … }` |
| `chunk = reader.read(), if wanted => { … }` in `tokio::select!` | unchanged. A read that is not wanted gives its chunk back, but asks the source for one |
| `let _ = writer.close();`, where nothing was to happen | remove it |
| `let (b, a) = (reader.read(), reader.read());`, where `a` is awaited first and wants the first chunk | make the calls in the order of the chunks |
| `let read = reader.read(); drop(reader); read.await?;` | drop the reader after the read is over |
| `tokio::spawn(writer.closed());`, and the writer is released or dropped before the end | keep the writer until the end, share it in an `Arc` with the task, or watch the future of `writer.close()` |
| `Err(StreamError::TaskDropped)` from a writer's `closed()`, for a writer that was dropped | `Err(StreamError::WriterReleased)` |
| `let w = Arc::clone(&writer); tokio::spawn(async move { w.close().await });` | the same, or `tokio::spawn(writer.close());` |

## Validation

`tests/eager_calls.rs` runs on both kinds of stream:

- `writable` covers a write after a close, a close and an abort whose futures are dropped, and what a flush waits for.
- `readable::order` checks for each kind of read that chunks follow the calls when the futures are awaited the other
  way round.
- `a_wait_fails_with_its_writer` and `a_wait_that_was_over_reports_that` cover the waits of a writer.
- `readable::dropped` covers reads that are dropped before and after their first poll.
  `reads_of_every_kind_leave_the_bytes_in_order` makes and drops random reads and compares the bytes that are left.
- `readable::without_the_reader` covers reads whose reader is dropped or released, with and without their chunk.
- `a_dropped_cancel_still_cancels` and `a_read_asks_the_source_before_it_is_polled` cover the source's side.
- `a_write_after_abort_is_refused` and `a_controller_hears_of_a_cancel_at_once` cover what the stream refuses.

`tests/calls_across_threads.rs` makes a call on one thread and acts on its first effect on another. A close, a read or
a failing sink call that follows an abort or a cancel must find it in place.
