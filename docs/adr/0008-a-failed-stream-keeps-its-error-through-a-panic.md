# ADR 0008 — A failed stream keeps its error through a panic

- Status: Accepted
- Date: 2026-12-27

## Context

A source, sink, transformer or strategy is user code, and it can panic. The standard has no panics. Its nearest
case is a call that throws.

A panic inside a source, sink or transformer call ends the task that drives the stream, and so does a runtime that
drops the task. Calls that the task has not answered then have nobody to answer them. The stream can have failed
before that, through `controller.error()`, an `abort()`, or a `size()` that panicked.

## Decision

**A `size()` that panics errors the stream, and the panic goes on.** A `size()` that throws errors the stream in the
standard. The panic still comes out of the call that measured, so the bug stays visible. A chunk that a dropped read
gave back is measured by the stream's task, which the panic then ends. On a transform's readable side it errors both
sides with that error, as in the standard. On the writable side the writable gets that error, and the readable returns
what it has queued and then fails with it too. The standard leaves that readable side open, and a read that finds
nothing queued then waits for ever.

**A call that a dead task cannot answer fails with the error that had already failed the stream**, and with
`StreamError::TaskDropped` if nothing had. This covers calls that were waiting and calls made afterwards, on the
writable side, on a transform, and `cancel()` on a byte stream.

**The call that the sink was running follows the same rule.** `closed()`, the queued calls and the running call all
report one error.

**The `abort()` whose reason failed the stream returns `TaskDropped`.** The sink never reported on it. A later
`abort()` returns the reason, as the other calls do.

**Each call reads the error itself when no answer comes.** The task puts the stream in its final state before it
lets go of what it had to answer, so the error is there to read.

## Consequences

Wins:

- A caller learns why the stream failed from whichever call it was waiting on.
- A call made while the task is dying, or after it, finds the same error. The task does not have to know about it.

Costs:

- **The running call does not show that its task died.** Its chunk may or may not have reached its destination. A
  panic is reported by the process's panic hook, and by the task's join handle if the runtime has one.
- **Which error a running call reports depends on how the sink failed.** A sink that calls `controller.error()` and
  then returns `Err` gives the running `write()` its own error. One that calls `controller.error()` and then panics
  gives it the controller's.
- **An `abort()` on an errored stream fails after the task has died.** While the task lives it succeeds, as in the
  standard. It follows the rule for every other call here, even if the sink's `abort()` had already run.
- **Each `write()` holds one more reference to the stream's state until its future finishes or is dropped.** On one
  thread the benchmark showed no measurable difference, at about 4,850 instructions per awaited write. The cost with
  writers on several threads is not measured.

## Alternatives rejected

- **Leave the stream as it was after a `size()` panic.** A stream that lost a chunk would go on as if it had not, and
  inside a source or sink call it ended with `TaskDropped`.
- **Catch a `size()` panic and return it as an error.** It hides a bug in the strategy behind an ordinary failure.
- **Give the running call `TaskDropped` whatever had failed the stream.** It says that the task died during the call.
  The `write()` then disagrees with `closed()` and with the writes queued behind it, and a `size()` that panics inside
  `transform()` is reported to the write that caused it as a lost task, where the standard gives it the `size()`
  error unless the transformer catches it.
- **Hand the aborting `abort()` its own reason.** It cannot be told apart from a sink's `abort()` that ran and failed.
- **Have the dying task answer every call it holds.** It cannot answer a call made after it has gone, or one sent as
  its queue closes. Those calls would have to read the error themselves anyway.

## Validation

- `tests/regress25_writable.rs`, `erroring`: waiting, queued, running and later calls, both kinds of `abort()`, and the
  `AsyncWrite` waits.
- `tests/regress25_transform.rs`, `the_task_dies_under_a_call`: transforms with one task and with a task for each part.
- `tests/regress25_readable.rs`: `cancel()` on a byte stream, accepted before the task died and made after it.
- `a_chunk_that_cannot_be_sent_comes_back_with_the_streams_error` and
  `a_command_that_cannot_be_sent_fails_with_the_writable_sides_error`, unit tests for a send to a task that has gone.
- `a_panic_in_the_readable_size_fails_a_write_that_waits`, in `tests/regress25_transform.rs`.
- `tests/regress25_transform.rs`, `writable_size_panic`: what a transform's reader gets after its writable `size()`
  panics.
