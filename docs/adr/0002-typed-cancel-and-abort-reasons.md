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
fn cancel(&self, reason: Option<StreamError>) -> impl Future<Output = StreamResult<()>>;
fn abort(&self, reason: Option<StreamError>) -> impl Future<Output = StreamResult<()>>;

impl AbortController { fn abort(&self, reason: Option<StreamError>); }
impl AbortSignal { fn reason(&self) -> Option<StreamError>; }
impl WritableStreamDefaultController { fn abort_reason(&self) -> Option<StreamError>; }
```

[ADR 0004](0004-public-surface.md) replaces the last of these with `controller.signal().reason()`.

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

**Conversions do not nest.** `other`, `other_boxed` and the `From` impls return a
`StreamError` that they are given, or that an `io::Error` holds, as it is. An error that went
through `AsyncRead`, or through `?` into a boxed error, therefore still answers
`downcast_ref`, and a state is still its variant. An `io::Error` made from `Canceled`,
`Closing`, `Closed`, `DestinationClosed` or `TaskDropped` has the kind `BrokenPipe`, and holds the state
that says which. The kind depends on the error alone, so `AsyncRead`, `AsyncWrite` and a
conversion by hand give the same one, and it survives a conversion back and forth. A
transform's writer gets it too if the pipe after the transform found its destination closed.

**States are variants.** A call refused because of the stream's state returns `Closing`,
`Closed` or `Errored`. A transform ends its sides with `Terminated` or `WritableDropped`,
and a value that a call cannot take gives `InvalidArgument`. A pipe into a closing or closed
destination returns `DestinationClosed` and cancels its source with it. A writer upstream of a
transform gets that error too, and `Closed` there would say that the writer's own stream had
closed. The enum is `#[non_exhaustive]`, so a later state is not a breaking change.

**A tee with two reasons joins them.** The source of a tee is cancelled once, with the
reasons of both branches. The spec passes an array. Here one reason is passed on unchanged,
and so is the same reason from both branches, as when one `AbortController` stops a pipe on
each. Two different ones become one error that displays as `a; b`. It holds a public
`TeeCancelReasons`, whose `first()` and `second()` return them with their types. Its `source()`
is the first reason's own source, because the message already holds the reason.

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
- **`pipe_through` with `prevent_abort` hides the source's error from the reader.** The pipe
  ends without aborting the transform and drops its writable side, and the reader gets
  `WritableDropped`. The spawned pipe drops its own result, so the source's error is lost.
- **A walk along `source()` does not meet the wrapped error itself.** It goes from the
  `StreamError` to the wrapped error's own source. Generic code that looks for a type by
  walking the chain has to try `StreamError::downcast_ref` as well.
- **Under `local` an `io::Error` cannot hold a wrapped error.** It requires a `Send` payload,
  which a `StreamError` is not there. A state holds nothing from user code, so the `io::Error`
  carries a `Send` copy of it, and it converts back to the same variant. An `Other` that goes
  through `AsyncRead` or `AsyncWrite` keeps its message, and its `ErrorKind` if it wrapped an
  `io::Error`.
- **An `io::Error` loses a kind that is not its `StreamError`'s** when it is converted back,
  because only the `StreamError` is kept. That is so for one made by hand.
- **`BrokenPipe` does not say which end failed.** `AsyncRead` gives it when the task of its
  stream ended early. Code that takes the kind for a closed output has to check the state.
- **Two reasons made from the same text are not equal.** Reasons compared by content as
  strings. An `Other` compares by identity, because different errors can have the same
  message.
- **The causes of a tee's second reason are not in the chain.** An error has one `source()`. Code
  that needs them asks for the `TeeCancelReasons`.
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
| `reason.as_deref()` | `reason.map(\|r\| r.to_string())`, and `.as_deref()` on that |
| `reason.unwrap_or_default()` | `reason.map(\|r\| r.to_string()).unwrap_or_default()` |
| `matches!(error, StreamError::Aborted(_))` | `signal.aborted()`, or a comparison with the reason. `StreamError::Aborted` matches only an abort without one |
| `Err(StreamError::Aborted(controller.abort_reason()))` in a sink | `Err(controller.signal().reason().unwrap_or(StreamError::Aborted))` |
| `StreamError::Other(e) => e.downcast_ref::<E>()` | `error.downcast_ref::<E>()` |
| `StreamError::Other(e.into())` with a boxed error | `StreamError::other_boxed(e)` |
| `error.source()` to reach the wrapped error | `error.downcast_ref::<E>()` |
| `match error { … }` naming every variant | add a `_` arm |
| Comparing a pipe's error with `"cannot pipe to a closed writable stream"` | match `StreamError::DestinationClosed` |
| Comparing messages such as `"Terminated"` or `"Stream is closed"` | match `StreamError::Terminated`, `StreamError::Closed` and the other states |

An `AsyncWrite` close that is refused because the stream is already closing fails with
`ErrorKind::BrokenPipe`, where it used to fail with `ErrorKind::Other`.

## Validation

`tests/typed_errors.rs` pins the behaviour described here:

- `typed_error_survives_two_pipes` and `a_destination_error_reaches_the_source_with_its_type`
  follow one error down and up a pipeline.
- `abort_reason_is_the_stream_error` and `signal_reason_is_the_pipe_error` cover an abort
  with a reason and without one.
- `tee_joins_two_typed_reasons`, `tee_forwards_a_single_reason_unchanged` and
  `tee_forwards_a_reason_shared_by_both_branches_unchanged` cover the tee.
- `error_chain_prints_once` covers `source()`.
- `boxing_a_stream_error_does_not_hide_it`,
  `an_io_error_gives_back_the_stream_error_it_holds`,
  `a_state_comes_back_from_an_io_error` and
  `an_io_error_keeps_only_the_message_of_a_wrapped_error` cover the conversions.
- `a_closed_destination_is_named_upstream` and
  `an_async_write_into_a_closed_destination_is_a_broken_pipe` cover `DestinationClosed`.
- `prevent_abort_hides_the_source_error_from_the_reader` covers the error that is lost.
