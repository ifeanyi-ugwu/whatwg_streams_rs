# ADR 0002 — Typed cancel and abort reasons

- Status: Accepted
- Date: 2026-12-25

## Context

Cancelling a readable stream and aborting a writable one both take a reason, and a pipe
passes the error that broke one end to the other end as that reason. The reason was an
`Option<String>`, so a pipe called `to_string()` on the error first.

Everything but the text was lost at that point. With a source that fails with a `BadRecord(2)`:

- A reader after one `pipe_through` got `Aborted(Some("bad record 2"))`.
- After a second one it got `Aborted(Some("Stream was aborted: bad record 2"))`.

Code that retries a timeout and gives up on a bad record could tell them apart only by
matching the message. That is the case streams are composed for: the error is raised at one
end of a pipeline and handled at the other.

In the WHATWG standard a reason is any value, and it is passed on unchanged:

- `WritableStreamAbort(stream, reason)` makes `reason` the stream's stored error. Queued
  writes and later calls reject with it.
- `ReadableStreamPipeTo` aborts the destination with the source's stored error, cancels the
  source with the destination's, and rejects with the same value.
- When its signal fires, `ReadableStreamPipeTo` passes the signal's reason to both ends and
  rejects with it.

## Decision

A reason is an `Option<StreamError>`, in every place that takes or returns one:

```rust
// ReadableSource, ReadableByteSource and Transformer. WritableSink::abort is the same.
fn cancel(&mut self, reason: Option<StreamError>) -> impl Future<Output = StreamResult<()>>;

// Streams, readers and writers.
async fn cancel(&self, reason: Option<StreamError>) -> StreamResult<()>;
async fn abort(&self, reason: Option<StreamError>) -> StreamResult<()>;

impl AbortController { fn abort(&self, reason: Option<StreamError>); }
impl AbortSignal { fn reason(&self) -> Option<StreamError>; }
impl WritableStreamDefaultController { fn abort_reason(&self) -> Option<StreamError>; }
```

**The reason is the error.** `abort(Some(e))` fails the stream with `e` itself.
`StreamError::Aborted` carries nothing, and is what an abort without a reason fails with.
Wrapping the reason, as `Aborted(Some(e))`, would add a layer for each pipe the error
passes through.

**`None` stays `None`.** A sink, a source or a transformer that is told to stop without a
reason sees `None`, not a stand-in. A pipe whose signal fired without a reason passes `None`
on, and returns `Aborted`. The DOM's `AbortController` fills in an `AbortError` at that point,
and the standard's pipe passes it on. A transform whose readable side is cancelled without a
reason fails its writable side with `Canceled`.

**`StreamError::Other` is opaque.** It holds an `OtherError`, and `downcast_ref` returns the
error inside with its own type. The `Arc` or `Rc` that shares it is not part of the public
API, because it differs between the `send` and `local` features. `Other` displays the
wrapped error's message, so its `source()` is the wrapped error's source. Returning the
wrapped error there would print the message twice in any report that walks the chain.

**States are variants.** A call refused because of the stream's state returns `Closing`,
`Closed` or `Errored`. A transform ends its sides with `Terminated` or `WritableDropped`,
and a value that a call cannot take gives `InvalidArgument`. The enum is
`#[non_exhaustive]`, so a later state is not a breaking change. A call refused because the
stream is locked has no variant and is told by its message.

**A tee with two reasons joins them.** The source of a tee is cancelled once, with the
reasons of both branches. The spec passes an array. Here one reason is passed on unchanged.
Two become one error that displays as `a; b` and has the first branch's reason as its
`source()`.

## Consequences

Wins:

- An error keeps its type and its identity through any number of pipes and transforms, and
  through `cancel()` and `abort()` into user code.
- What a stream stores after an abort with a reason is what the standard stores.
- A caller can test for a state without comparing text.

Costs and limits:

- **An error no longer says that it came from an abort.** After `abort(Some(e))` the stream
  reports `e`, as if the sink had failed with it. The caller supplied `e` and can compare
  against it, because clones of one error are equal. A pipe's caller can also ask
  `signal.aborted()`.
- **A reason that names a state can be misread.** A pipe passes on whatever its other end
  failed with, `TaskDropped` and `Canceled` included. A destination can therefore report
  `TaskDropped` although its own task is running.
- **Two reasons made from the same text are not equal.** Reasons compared by content as
  strings. An `Other` compares by identity, because different errors can have the same
  message.
- **The second reason of a tee is text only.** An error has one `source()`.
- **Under `send` a reason is `Send + Sync`**, as every `StreamError` is.
- Trait implementations that name the parameter's type have to change. See below.

## Alternatives rejected

- **Keep `Option<String>`.** It needs no migration, and it leaves every error past a pipe
  readable only as text. Any later fix is the same breaking change, with more users.
- **A mandatory `StreamError`.** The standard's reason is optional, and `undefined` reaches
  the sink as such. With a mandatory one, `cancel(None)` has to become a cancel with some
  default error, at each call. A sink could then not tell a default from a reason somebody
  gave.
- **`Aborted(Option<Box<StreamError>>)`.** It keeps the fact that there was an abort. It also
  nests once per pipe, and every reader has to unwrap an unknown number of layers before it
  can downcast.
- **Keep `source()` as the way to the wrapped error.** It works without a new method, at the
  price of the repeated message.

## Migration

| Before | After |
| --- | --- |
| `async fn cancel(&mut self, reason: Option<String>)` | `reason: Option<StreamError>`, and the same for `abort` |
| `cancel(None)`, `abort(Some("stop".into()))` | unchanged |
| `abort(Some(text))` with a `String` | `abort(Some(text.into()))` |
| `abort(Some(error.to_string()))` | `abort(Some(error.into()))`, or `Some(StreamError::other(error))` |
| `reason.as_deref()`, `reason.unwrap_or_default()` | `reason.map(\|r\| r.to_string())` |
| `matches!(error, StreamError::Aborted(_))` | `signal.aborted()`, or a comparison with the reason. `StreamError::Aborted` matches only an abort without one |
| `Err(StreamError::Aborted(controller.abort_reason()))` in a sink | `Err(controller.abort_reason().unwrap_or(StreamError::Aborted))` |
| `StreamError::Other(e) => e.downcast_ref::<E>()` | `error.downcast_ref::<E>()` |
| `StreamError::Other(e.into())` with a boxed error | `StreamError::other_boxed(e)` |
| `error.source()` to reach the wrapped error | `error.downcast_ref::<E>()` |
| `match error { … }` naming every variant | add a `_` arm |
| Comparing messages such as `"Terminated"` or `"Stream is closed"` | match `StreamError::Terminated`, `StreamError::Closed` and the other states |

An `AsyncWrite` close that is refused because the stream is already closing fails with
`ErrorKind::BrokenPipe`, where it used to fail with `ErrorKind::Other`.

## Validation

`tests/typed_errors.rs` pins the behaviour described here:

- `typed_error_survives_two_pipes` and `a_destination_error_reaches_the_source_with_its_type`
  follow one error down and up a pipeline.
- `abort_reason_is_the_stream_error` and `signal_reason_is_the_pipe_error` cover an abort
  with a reason and without one.
- `tee_joins_two_typed_reasons` and `tee_forwards_a_single_reason_unchanged` cover the tee.
- `error_chain_prints_once` covers `source()`.
