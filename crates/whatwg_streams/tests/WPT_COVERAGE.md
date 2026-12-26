# WPT coverage and skip rationale

The integration suite under `tests/` mirrors the WHATWG Streams Web Platform
Tests. A WPT file rarely maps one-to-one onto Rust tests: some WPT assertions
probe behaviour the spec mandates, others probe JavaScript's object model or the
browser platform. The first kind is portable and is reproduced here. The second
kind has nothing to bind to in a Rust API and is **skipped on purpose** — not as a
coverage gap.

The guiding distinction:

> A port reproduces a spec's **behaviour**, not its host language's **idioms**.
> When a WPT test asserts on an idiom rather than a behaviour, it has no Rust
> counterpart, and skipping it is correct.

Each test module carries a `// Skipped from <file> — untranslatable …` block listing
the tests it leaves out and why. This document collects the recurring reasons so the
per-file notes can stay short.

## Skip taxonomy

### 1. Promise object identity

JS promises are first-class values whose identity can be asserted with `===`.
WPT uses this to pin down memoization contracts:

```js
assert_equals(writer.ready, readyPromise);      // same stored object across reads
assert_equals(writer.abort(), writer.abort());  // repeated calls return one promise
```

In Rust, `ready()` / `abort()` return a fresh `Future` per call. The *behaviour*
these tests guard (the wait resolves/rejects correctly; a second abort does not
re-run the sink) is reproduced; the *object identity* is not a property the API
exposes, so identity assertions are dropped.

### 2. Zombie writer (released-writer observation)

`WritableStreamDefaultWriter::release_lock(self)` takes `self` **by value** — it
consumes the writer. After release, the writer is moved; touching it is a compile
error, not a runtime `TypeError`. Every WPT test that observes a writer *after*
`releaseLock()` (abort/write/close/desiredSize on a released writer, redundant
`releaseLock()`, ready-before-closed ordering on release) probes a state that is
unrepresentable in Rust. The move-by-value signature makes the stale-writer state
unreachable — a stronger guarantee than JS's runtime rejection, not a missing one.

The lock is ownership too. `get_reader(self)`, `get_byob_reader(self)` and
`get_writer(self)` consume the stream, and `pipe_to(&mut self, &mut destination, ..)`
borrows both ends for as long as the pipe runs. A second reader or writer, a `cancel()`,
`abort()` or `close()` on a locked stream, and a pipe between locked ones are compile
errors, where the spec throws or rejects. There is no `locked` getter, because code that
holds a stream holds an unlocked one. The `compile_fail` doctests of `get_reader`,
`get_writer` and `pipe_to` pin this, each beside a version that compiles.
[ADR 0003](../../../docs/adr/0003-consuming-readers-and-writers.md) has the reasons.

### 3. AbortSignal / DOM types

`WritableStreamDefaultController.signal` exposes a DOM `AbortSignal` (`.aborted`,
`.reason`, `instanceof AbortSignal`, event-target semantics). The behavioural core
is modelled in Rust: `controller.signal()` returns the crate's `AbortSignal`, whose
`aborted()`, `aborted_future()` and `with_abort()` cover `.aborted` (react to an in-flight
abort) and whose `reason()` covers `.reason` (the reason carried end to end). What stays untranslatable is the DOM object *surface* —
`instanceof AbortSignal`, `addEventListener`, `throwIfAborted()` — which is a host
type, not a stream behaviour. Tests asserting against that surface have no binding.

### 4. Thenable duck-typing

JS awaits any object with a `.then` method. WPT returns hand-rolled thenables from
`abort()` / `write()` hooks to check the Promise resolution procedure. A Rust hook
returns a concrete `Future` constrained by its trait bound; there is no
"looks-like-a-promise" ambiguity to exercise.

### 5. `this`-binding on sink methods

WPT asserts sink callbacks are invoked as methods (correct `this`) and never via
`.apply()` / `.call()`. Sinks here are Rust trait impls with an explicit `&mut self`
receiver; there is no receiver rebinding to test.

### 6. Constructors and subclassing

`new WritableStreamDefaultWriter(stream)`, failing-constructor semantics, and
`class extends WritableStream` rely on JS constructors and prototype chains.
Writers are obtained only via `get_writer()`; extension is via composition and
generics. No public constructor or prototype chain exists to misuse.

## Per-file ledger

### `readable-streams/general.any.js` + `default-reader.any.js` + `cancel.any.js` + `bad-underlying-sources.any.js`

Covered in `readable/`: single and repeated reads, close/error/cancel propagation, the
controller `desired_size`/`close`/`enqueue`/`error` guards. Reader-lock exclusivity is a compile-time property (§2).
Added behaviours: two concurrently-pending `read()`s resolve together with `None` on close
and reject with the same error on error (`two_pending_reads_*`); cancelling before `start()`
finishes prevents `pull()` from ever running (`cancel_before_start_finishes_prevents_pull`);
and `desired_size` reflects HWM minus the queue depth, not just the empty-queue
case (`controller_desired_size_reflects_queue_depth`). A surplus `controller.error()` is a
no-op — the first error wins (`controller_surplus_error_is_noop_first_wins`), matching the
writable side, and so is a race between two clones of the controller.

"should only call pull once upon starting the stream" (`pull_called_once_on_idle_started_stream`): an
idle started stream (default HWM 1, whose `pull()` enqueues nothing) calls `pull()` once and then stops.
The pull gate is edge-triggered, as the spec's `ReadableStreamDefaultControllerCallPullIfNeeded` is: it is
armed after start, after each enqueue, after each read's pull steps and by a `ready()` that starts to wait,
and disarmed when it fires. A stream still fills up to its mark with no reads
(`pull_loops_autonomously_until_hwm_with_no_reads`), because a pull that enqueues arms the gate again. That is
the spec's `[[pullAgain]]`.

`bad-underlying-sources.any.js` "read should not error if it dequeues and pull() throws"
(`read_succeeds_when_dequeue_triggers_throwing_pull`): a read served from the committed queue
resolves with that chunk even though the follow-up `pull()` it triggers throws — the error
surfaces only via `closed()`, never retroactively failing the already-dequeued read. Already
correct (the Read command sends the chunk before the pull gate fires); kept as a regression test.

`desiredSize` at the terminal transitions is covered and was fixed: closing an empty queue reports
`0` (not `null`) and erroring reports `null`, read synchronously from inside `start()` — `close()`
and `error()` set their request flags synchronously, so `desired_size()` reflects the transition in
the same frame (`default_controller_desired_size_when_closed_and_errored`). A close whose queue is
still draining stays `readable`, keeping `HWM − queue` until it empties. `desired_size()` previously
collapsed closed to `None`, the same divergence fixed for byte streams.

`desired_size` drops with each `controller.enqueue()` and goes negative past the high-water mark
(WPT `count-queuing-strategy-integration.any.js`), pinned by
`desired_size_drops_with_each_enqueue` and `fill_to_desired_size_terminates` in
`regress_R.rs`. A chunk meant for a `read()` that is already waiting is counted too, which is an
accepted divergence, listed below. `floating-point-total-queue-size.any.js` is untranslatable for the same integer
reason: `QueuingStrategy::size(&T)` returns a `usize` and the queue total is wide enough to stay exact
(`the_queue_total_does_not_wrap` in `regress25_readable.rs`), so the f64 precision drift and
clamp-to-zero it exercises cannot arise. `constructor.any.js` is JS
constructor-ordering (§6); `read-task-handling` / `templated` are microtask-scheduling and
harness meta with no binding.

### `writable-streams/aborting.any.js`

Actionable behaviour is covered in `writable/abort.rs`, including: aborting before `start()`
finishes rejects both the pending `ready()` and the pending `write()` and never calls the
sink's `write()` (`abort_before_start_rejects_pending_ready_and_write` — the companion
`writer.ready === readyPromise` identity assertion is §1). The remaining ~47 tests are
skipped under categories above: ready-promise state/identity (§1), the `releaseLock`
family (§2), the `AbortSignal` DOM API in tests 56–65 (§3), thenable returns from
`abort()` (§4), and `this`-binding checks (§5).

An `abort()` during an in-flight `close()` takes the close's outcome: both resolve and the stream
is closed (`inflight_close_wins_over_abort`), or both reject with the close's error while
`closed()` rejects with the abort reason (`inflight_close_failure_rejects_abort`). An `abort()`
while a write is still running on a stream that has already errored waits for that write and
rejects with the first error (`abort_of_errored_stream_releases_running_write`). These are in
`regress_W.rs`, which runs on both kinds of stream.

Abort/write error precedence is covered. A write already dispatched to the sink finishes with its
own result even while an abort is pending — its promise carries the write's outcome, not the abort
error — while `closed()` rejects with the abort reason, pinned first-wins so a later in-flight
write rejection cannot overwrite it (`abort_error_not_overwritten_by_later_write_rejection`).
Writes still queued behind the in-flight one reject with the abort reason
(`abort_rejects_queued_writes_but_in_flight_finishes`, and through a transform
`abort_rejects_queued_write_through_transform`).

A failing stream passes through the spec's *erroring* state. `ready()`, `desired_size()` and new
writes report the error at once. Queued writes reject when the sink's running call has returned, and a
queued close and `closed()` when `sink.abort()`, if the stream was aborted, has returned too (the
`erroring` module of `regress25_writable.rs`).

A write or a close on an idle stream reaches the sink before an `abort()` or `controller.error()` that
follows it, although the stream's task has not run in between, and then settles with its own result
(the `order` module of `regress25_writable.rs`).

### `writable-streams/close.any.js`

Covered in `writable/close.rs`: close drains queued writes first, close on an
already-closed/errored stream rejects, a second in-flight close rejects, `sink.close()`
rejection errors the stream, and `abort()` during an in-flight close resolves once that close
succeeds, leaving the stream closed (`abort_during_pending_close_resolves`).

The two "sink calls `controller.error()` while close is in-flight" tests (sync and async) are
now covered: `WritableStreamDefaultController` is `Clone`, so a sink captures it in `start()` and
calls `error()` from inside `close(self)` even though `close` receives no controller
(`controller_error_during_close_is_discarded`, `controller_error_during_inflight_close_is_discarded`).
A successful close discards the error (spec `WritableStreamFinishInFlightClose`). An error raised
before `sink.close()` starts, while the close is only queued, errors the stream and rejects the
close (`controller_error_beats_queued_close`).

### `writable-streams/{count,byte-length,floating-point}-queuing-strategy.any.js`, `reentrant-strategy.any.js`

Count/byte-length strategy construction is exercised by every `CountQueuingStrategy::new`
call. `floating-point-total-queue-size.any.js` is untranslatable (integer `usize` queue
total, no f64 drift). `reentrant-strategy.any.js` is covered with the transform strategies below. Two
strategies that use each other's streams from two threads do not wait for each other
(`strategies_on_two_threads_do_not_deadlock` in `public_surface.rs`).

### `writable-streams/general.any.js`

Covered in `writable/general.rs`, including desiredSize on errored streams,
and `get_writer()` on closing, closed, aborted and errored streams.
`desired_size()` goes negative past the high-water mark, as in the spec
(`writer_desired_size_goes_negative` in `stream_handles.rs`).
Skipped: the `locked` getter and `getWriter()` on a locked stream (§2), released-writer observations (§2), sink-as-method / `.apply`-`.call` (§5),
and subclassing (§6).

### `writable-streams/write.any.js`

Covered in `writable/write.rs`, including close-waits-for-pending-writes, large-queue
draining, and write-rejection clearing the queue and pending close. Skipped:
write-to-released-writer (§2), thenable from `write()` (§4), and manual /
failing-constructor writer tests (§6).

The stored error is first-wins: a surplus `controller.error()` on an already-errored stream is a
no-op (`surplus_controller_error_is_noop_first_wins`), and a `controller.error()` raised inside a
sink `write()` that then rejects still wins over that write's own rejection as the stored error —
the error and the rejection are ordered under one lock (`controller_error_before_write_rejection_wins_stream_error`). Each write promise still
carries its own error; only the shared stored error (`closed()`/`ready()`) is pinned to the first.
A `controller.error()` on an otherwise idle stream still settles a waiting `closed()`
(`controller_error_while_idle_rejects_closed_promptly`).

### `piping/general.any.js`

Locking both ends for the pipe's duration, unlocking them afterwards and refusing a locked
end are borrow checks here (§2). That both ends can be used again after a pipe is covered by
`prevent_cancel_returns_a_usable_source` in `stream_handles.rs`.

Skipped: brand checks on the `this`/argument types (Rust generics fix types at
compile time); the option-getter side-effect test (`StreamPipeOptions` is a plain
boolean struct, no accessors); and null-options (the Rust `None`, exercised by nearly
every pipe test).

### `piping/flow-control.any.js`

Covered in `piping/mod.rs`: backpressure block-then-drain and in-order delivery, piping
into a zero-HWM destination — which must read nothing (no read-ahead) and reject once the
destination errors — and the read-ahead complement: a HWM > 1 destination is filled ahead,
so the pipe reads further chunks into the writable queue while the first write is still in
flight (`pipe_to_reads_ahead_into_hwm_gt_1_destination`). The zero-HWM case surfaced a
construction bug: backpressure was hardcoded off at init, so a fresh HWM-0 writable wrongly
reported `ready`. A zero-HWM destination still hears that the source has closed or errored,
because the pipe watches the source while it waits for room (`closed_source_reaches_hwm_zero_dest`,
`errored_source_reaches_hwm_zero_dest` in `regress_c.rs`). The remaining tests overlap the covered backpressure behaviour.

### `piping/close-propagation-forward.any.js` + `error-propagation-forward.any.js`

Forward close/error propagation, the prevent-option variants, and rejected
close/abort propagation are covered by the existing piping suite. The added tests
cover the one behaviour those did not: shutdown must wait for an in-flight write to
drain before closing (close-forward) or aborting (error-forward) the destination. The pipe
keeps every write it starts and waits for them all before it acts, and also when
`prevent_close` or `prevent_abort` leaves it nothing to do (`prevent_close_waits_for_writes`,
`prevent_abort_waits_for_writes` and `source_error_aborts_only_after_queued_writes` in
`regress_c.rs`).

The close-forward tail case is also pinned: when the source has already closed and the pipe is
flushing pending writes before closing the destination, an in-flight write that *rejects* mid-
flush errors `pipe_to` with that write error, leaves the already-closed source uncancelled, and
dispatches no further chunks to the sink
(`pipe_to_in_flight_write_error_during_close_flush_errors_pipe`).

These files are large because they cross every prevent-option permutation with
fulfilled/rejected promises and three source timings. The behaviourally distinct
cases reduce to a handful: "starts closed" collapses to the empty-source close test,
"starts errored" to the source-error abort test, and "writable errors while flushing"
to the rejected-close test. Permutations that only re-run a covered behaviour with a
different option flag are not duplicated.

### `piping/abort.any.js`

Signal-driven abort is covered across the existing piping suite: a fired signal
aborts the pipe, a pre-fired signal rejects immediately, the prevent-options gate the
cancel/abort, and abort is a no-op after the readable has already terminated. Added:
when the signal fires and `sink.abort()` rejects, `pipeTo` returns that rejection
(preferred over a `source.cancel()` rejection) rather than a generic Aborted error —
the signal-abort path had been discarding both action results. Also added: the
signal's reason propagates into `source.cancel()`, `sink.abort()`, and the `pipeTo`
rejection — `StreamPipeOptions::signal` is a reason-carrying `AbortSignal`, so the
pipe forwards the real reason instead of a hardcoded placeholder.

The "abort does nothing after termination" family is split by which side terminated and where
the pipe is at the time. Covered: abort after the readable errored with a write still pending —
the readable's error, delivered on the pipe's next read, wins over the late abort, so `pipeTo`
rejects with it and `preventAbort` keeps the writable usable
(`pipe_to_late_abort_no_effect_after_readable_errored_with_pending_write`), plus the
no-pending-writes variant already covered.

Also covered: abort after the *writable* errored while the pipe is blocked awaiting a source read
(`pipe_to_late_abort_no_effect_after_writable_errored`). The pipe watches the destination while it waits for a
read. A `controller.error()` that arrives while the writable's task is idle wakes it, so `closed()` and `ready()`
settle (`controller_error_while_idle_rejects_closed_promptly`).

Once the pipe has begun to shut down, a signal does not change its result: one that fires while the
destination runs its final `close()` leaves the pipe's result to that close
(`signal_during_final_close_is_ignored` in `regress_c.rs`). If the destination has failed and is still
writing, the sink is told of the abort (`late_signal_ends_a_stuck_write` in `stream_handles.rs`).

Skipped: the teed-byte-stream priority case (byte sources are a separate area), and
the JS getter/duck-typing checks shared with pipe-through.

### `piping/close-propagation-backward.any.js` + `error-propagation-backward.any.js`

Backward error propagation — a destination that errors (during or after piping) cancels
the source, with the reason passed through — is covered by the existing piping suite. When
that `source.cancel()` itself rejects, its rejection (not the destination's write error) is
what `pipe_to` rejects with, matching the spec's shutdown-with-action finalize step and the
already-fixed signal-abort path; this closed a divergence where the non-signal backward path
discarded the cancel rejection, and is pinned by
`pipe_to_cancel_rejection_on_dest_error_propagates_backward`. Backward *close* propagation is
covered too: `pipe_to` into an already-closed (or externally-closed) destination cancels the
source and rejects — with a throwing `source.cancel()` surfacing its rejection, pinned by
`pipe_to_cancel_rejection_on_dest_close_propagates_backward` — see also
`pipe_to_closed_dest_cancels_source_and_rejects`. The pipe's own close (source exhausted →
`writer.close()`) is a separate arm that returns directly, so this only affects a destination
closed out from under the pipe. A destination counts as closed from the moment its close is requested,
as with the spec's `WritableStreamCloseQueuedOrInFlight`, and no chunk is taken from the source after
that (`a_closing_destination_costs_the_source_nothing`,
`closing_the_destination_between_pipes_ends_the_second`).

The mirror case — the *source* is already closed when the destination errors — must NOT cancel
the source: the last write rejects, `pipe_to` rejects with that write error, and the source's
`cancel()` is never invoked (cancelling a closed readable is a no-op; `preventCancel` is
irrelevant). Pinned by
`pipe_to_last_write_error_does_not_cancel_already_closed_source`.

### `piping/multiple-propagation.any.js`

Combinations of an errored/closed source with an erroring/errored/closed/closing
destination. Each combination resolves to the single-direction propagation behaviours
already covered (forward abort/close, backward cancel) composed together; the matrix
adds no behaviour not exercised by those.

### `transform-streams/general.any.js` + `errors.any.js`

The transform suite already covers passthrough/type-change/filter, terminate, cancel,
backpressure, and desiredSize. Added: a flush() error errors both sides; a start()
rejection errors the stream; the writable abort() reason reaches the readable error;
close() waits for an in-flight transform before closing the readable; and enqueue()
after terminate() is rejected, while a second terminate() does nothing
(`a_second_terminate_does_nothing`). All passed — the transform error and ordering paths
hold. Also pinned: closing the writable with no queued chunks closes the readable
even under readable-side backpressure (explicit readable HWM 0), via
`closing_writable_closes_readable_under_backpressure` — the explicit-backpressure
complement to `closing_writable_closes_readable` (which relies on the spec-default HWM 0).

Skipped: identity-default construction (a transformer is always given, and `IdentityTransformer` is
the one the spec uses by default);
method-as-method / `.apply`-`.call` `this`-binding; the `readableType`/`writableType`
constructor guards; synchronous constructor throwing (construction is infallible — a
start() rejection errors the stream instead); subclassing; and properties /
patched-global introspection — all JS object-model concerns. The lipfuzz file exercises
a specific string transform that adds no distinct Rust behaviour.

### `transform-streams/backpressure.any.js`, `cancel.any.js`, `flush.any.js`, `terminate.any.js`, `strategies.any.js`, `reentrant-strategies.any.js`

Backpressure, cancel/abort propagation, terminate, and flush behaviour are covered by
the existing transform suite. (Note: backpressure's "writer.closed should resolve after
readable is canceled" tests assert a *rejection* in their bodies — the title is a WPT
naming quirk — matching the covered reject-on-cancel behaviour.) Added: a write parked on
readable backpressure rejects when the writable is aborted. It does so at once, where the spec waits for a
read. That is an accepted divergence, listed below
(`abort_rejects_write_parked_on_backpressure` in `regress_T.rs`). Also added: when `writable.close()` wins a
race with a parallel `readable.cancel()`, `flush()` runs, `transformer.cancel()` is not
called, and both sides resolve cleanly (`flush.any.js` — `close_flush_wins_over_parallel_cancel`),
the close-wins counterpart to the cancel-wins `close_rejects_when_parallel_cancel_throws`. A
`close()` that arrives during `transformer.cancel()` succeeds with it
(`concurrent_cancel_and_close_call_cancel_at_most_once` and
`a_close_during_a_cancel_succeeds_with_it`).

`strategies.any.js`: the default strategies are those of the spec — writable HWM 1, readable
HWM 0 — verified by `default_strategy_hwms`. A transform with no explicit readable strategy therefore
applies backpressure from the start, and tests that await a write before reading set an explicit readable
HWM 1. The size-function-throws and RangeError-for-bad-HWM cases are untranslatable (`size` is an infallible
trait method; HWM is `usize`).

`reentrant-strategies.any.js`, here and in `readable-streams/`, and the writable `reentrant-strategy.any.js` call
the stream from inside `size()`. A strategy that holds a controller, a reader or a writer can do that, because no
lock is held during the call.

- The nested call comes first: a chunk enqueued or written inside `size()` goes ahead of the chunk being
  measured, as in the spec (`a_strategy_can_call_the_transform_that_it_measures_for` and
  `size_can_write_to_its_own_stream`).
- A `size()` that ends the stream has the chunk dropped, as in the spec. The call that brought the chunk fails,
  which is an accepted divergence, listed below. A `write()` whose `size()` closes or aborts the writable is refused
  in the spec too.
- A `read()` made inside `size()` gets the chunk being measured. The spec leaves that chunk behind the next one
  ([whatwg/streams#794](https://github.com/whatwg/streams/issues/794)).
- `releaseLock()` inside `size()` is untranslatable (§2).

`cancel.any.js` tests 6/7 — where the transformer's `cancel()` calls `controller.error()` — are
covered (`cancel_calling_controller_error_rejects_cancel_and_parallel_close`,
`abort_calling_controller_error_rejects_abort_and_later_cancel`), expressible because
`TransformStreamDefaultController` is `Clone`, so a transformer captures it in `start()` and reaches
it from `cancel()` (which receives no controller). Two fixes made this work. (1) The cancel routing
reads the controller error back: a `cancel()` that returns `Ok` but errored the
controller now rejects with that error (spec `TransformStreamDefaultSourceCancelAlgorithm`: a
fulfilled cancel whose writable is now errored rejects with `writable.[[storedError]]`). (2) The
writable is errored *after* the cancel algorithm runs, not pre-errored with the reason — so a
`cancel()` that errors the controller leaves that error as the writable's stored error (the parallel
`writable.close()` rejects with it), while a clean cancel errors the writable with the reason
(`TransformStreamErrorWritableAndUnblockWrite`). The idiomatic `Err`-returning-`cancel()` outcome is
also covered by `cancel_that_throws_rejects_readable_cancel` / `abort_that_throws_rejects_writable_abort`.
A `flush()` that calls `controller.error()` and returns `Ok` rejects `close()` in the same way
(`flush_controller_error_rejects_close` in `regress_T.rs`).

## Byte streams (`readable-byte-streams/`)

A source implements `pull(&mut self, controller)` and calls `controller.enqueue(impl Into<Bytes>)`,
`close()`, `error()` and `desired_size()`, or fills a waiting read's own buffer through
`byob_request()` and `respond(n)`. The reader side is `reader.read() -> Option<Bytes>` (default),
`byob.read(&mut [u8]) -> usize` and `byob.read_owned(BytesMut) -> BytesMut` (BYOB).

There is no `respondWithNewView()` or `autoAllocateChunkSize`, and no
`ArrayBuffer`/`TypedArray` object model. So the large majority of
`general.any.js` (85), and all of `bad-buffers-and-views`,
`enqueue-with-detached-buffer`, `non-transferable-buffers`, `respond-after-enqueue`, and
`construct-byob-request`, have no Rust API surface — they test buffer detaching,
transferable buffers, view element types (`Uint16Array`/`Uint32Array`),
`respondWithNewView`, invalidated requests, and direct BYOBReader construction. Two of their
argument checks do apply. An empty chunk and an empty `read_owned` buffer are refused, where the spec
throws a `TypeError` (`empty_enqueue_is_an_error` and `empty_read_owned_is_an_error` in
`public_surface.rs`). `read(&mut [])` returns 0, as `std::io::Read` does, where the spec rejects.

Covered behaviours (existing suite plus additions): default and BYOB reads, EOF,
cancel with reason, start/pull rejection erroring reads, a
BYOB read with a view smaller than the queued data serving the remainder on the next
read, and the controller's post-close guards. The last surfaced a fix: `close()` now
rejects on an already-closed stream (it had returned Ok), matching `enqueue()`.

`general.any.js` "desiredSize when closed/errored" and "read(), then error()" each surfaced a
divergence, now fixed. (1) A closed byte controller reported `desiredSize` `null`; the spec
distinguishes closed → `0` from errored → `null`, so `desired_size()` now collapses to `None`
only when errored (`byte_controller_desired_size_is_zero_when_closed`,
`byte_controller_desired_size_is_none_when_errored`). (2) A byte `read()` parked with no data
stranded forever when the source errored via `controller.error()` while its `pull()` still
returned `Ok` — the task drained parked reads only on enqueue/close/`pull()`-`Err`. It now
rejects them when the pull leaves the stream errored (`byte_parked_read_then_error_rejects`).

`read-min.any.js` (`read(view, {min})`) is skipped as untranslatable. The `{min}`
option resolves a BYOB read only once at least N bytes are filled; both endpoints it
spans are already reachable — `byob.read(&mut buf)` resolves on the first partial fill
(spec `min: 1`), and `read_exact` over the `AsyncRead` impl fills the whole buffer
(spec `min: view.length`). Arbitrary `1 < min < len` is a read loop. Rust's async-I/O
surface (tokio/futures `AsyncRead`) offers exactly `read` (partial) and `read_exact`
(fill) — "read at least N" is not an idiom there, so a `read_min` knob would import a
JS-ism with no precedent. The option is part of the same `read(view, options)` surface
already skipped (byobRequest/respond/autoAllocate), and its validation assertions
(`min: 0` throws, `min > length` throws) only bind to a parameter that would exist
solely to satisfy them.

`tee.any.js` for byte streams: `tee()` on a byte stream yields two **byte** branches
(`ReadableStream<Bytes, ByteStream>`), so a consumer can take a BYOB reader on a
branch and read into their own buffer — pinned by `byte_tee_branch_supports_byob_reader`.
The branches default to a high-water mark of 0, as in the spec, so the source is read only while a branch
is (`byte_tee_reads_nothing_before_a_branch_is_read`).
Both branches drain the full content independently (they share each chunk as a `Bytes`), cancel-one
keeps the other live, and canceling both fires the source's `cancel()` exactly once —
covered by the byte-tee tests plus the generic tee suite in `readable/tee.rs` (the
coordinator is shared between default and byte tee; it enqueues directly into each
branch's controller, which serves a parked read at once).

The `TeeBuilder` terminal methods are split by pinning `K` to a concrete type (`DefaultStream` vs
`ByteStream`), so no specialization is needed. The spec copies each chunk for the second branch
(`CloneAsUint8Array`), because a BYOB read detaches its buffer. A `Bytes` is immutable, so the branches share it.
The only untranslatable part is the JS-level buffer-aliasing assertions.

### `piping/pipe-through.any.js`

`pipe_through` data flow, close propagation, and chaining are covered. The
prevent-option cases reduce to the `pipe_to` prevent tests (`pipe_through` pipes the
source into the transform's writable). Skipped: duck-typed pass-through (JS structural
typing of `{readable, writable}`); unhandled-rejection accounting; not-calling-`pipeTo`
on the prototype; getter rethrow / option-getter side effects; and the locked-`this`
check (§2).

`piping/transform-streams.any.js` (identity-transform close propagation) reduces to the
covered `pipe_through_close_propagates`. `piping/general-addition.any.js` (enqueue must not
synchronously drive the write algorithm) is implicit in the async pipe model. `piping/
throwing-options.any.js` and `piping/then-interception.any.js` are whole-file skips —
throwing option getters / getter-evaluation order (`StreamPipeOptions` is a plain bool
struct) and `Object.prototype.then` thenable scheduling, respectively.

## Exhaustive file-level accounting

A test-by-test pass over the entire live WPT streams suite confirmed every file is
accounted for. The per-area sections above cover the primary files; the remainder are
listed here with their disposition so nothing is silently missing.

### Known behavioural divergences

No `#[ignore]`d tests remain. The accepted divergences are listed below ("Accepted divergences"); the
rest of this section lists items that were divergent and are now fixed.

#### Accepted divergences (deliberate, documented)

Each carries only the fact and the test here; the reasoning and illustrations live in
`docs/explainers/spec-divergences.md`.

- **`tee` cancel does not share one composite cancel promise** (deliberate). The first branch to
  cancel resolves `Ok` immediately; only the second — which triggers `source.cancel()` — reflects its
  result (`c1 = Ok`, `c2 = Err` when the source cancel throws). Strict fidelity (one shared composite
  promise) would hang `reader.cancel().await` on one branch until the other cancels — the common tee
  usage — so it is not adopted. Pinned by `tee_failing_source_cancel_propagates_to_branch_cancel`.
  The source gets both reasons, as in the spec, in one `TeeCancelReasons` where the spec passes an array
  (`tee_forwards_both_reasons` in `regress_c.rs`, `tee_joins_two_typed_reasons` in `typed_errors.rs`).
- **`piping` an errored source into a destination that errored in a `start()` which has returned.**
  WPT `multiple-propagation.any.js`'s "errored readable → *erroring* writable" row rejects with the
  writable's error, because `start()` counts as finished only a microtask after the constructor. Here
  the stream's task runs `start()`, and the destination is *errored* as soon as it returns, so the pipe
  rejects with the source's error
  (`a_destination_that_has_failed_leaves_the_source_error_to_be_reported` in `regress25_pipe.rs`).
  While `start()` is still running, the row matches WPT
  (`a_pipe_reports_the_error_of_a_destination_that_is_still_failing` in `regress25_writable.rs`).
- **`piping` an empty source into a closed destination rejects** (WPT fulfils that row). Piping into an
  already-closed destination is an invalid target uniformly, whatever the source — consistent with
  `pipe_to_closed_dest_cancels_source_and_rejects`, and *deterministic* (not `select!`-ordering luck).
  Pinned by `pipe_to_empty_source_into_closed_dest_rejects`.
- **`respond()` succeeds after an `enqueue()` on the same request** (the spec invalidates the
  `byobRequest`, and `respond()` throws). The source keeps the buffer, and the enqueued bytes follow
  the response. Pinned by `enqueued_bytes_wait_behind_the_read_that_lent_its_buffer`.
- **`piping` with `preventClose` rejects when a write fails after the source has closed.** The spec
  fulfils. Pinned by `prevent_close_reports_a_write_that_fails_after_the_source_closed`.
- **`from_vec` and `from_iterator` close the stream along with the last item** when the iterator's
  `size_hint()` shows that none are left. `ReadableStream.from` closes on the pull after it. Pinned by
  `a_known_last_item_closes_the_stream_with_it`.
- **`piping` aborts at once when its signal fires.** The spec first writes every chunk the pipe has
  read. Here the chunks still queued are rejected. Pinned by `a_signal_rejects_queued_writes_at_once`.
- **`size()` runs for a chunk that goes to a waiting read of a default stream**, and `desired_size()`
  counts the chunk until the stream's task hands it over. The spec does neither. Pinned by
  `a_chunk_for_a_waiting_read_is_measured`.
- **A byte `tee` does not lend a branch's BYOB buffer to the source.** The spec does. Here the source
  sees no `byob_request()`, and the branches share one chunk. Pinned by
  `a_byte_tee_lends_its_source_no_buffer`.
- **Dropping a writer rejects its waiting `ready()` and `closed()`.** In the spec only `releaseLock()` does, with a
  `TypeError` where `release_lock()` gives `StreamError::WriterReleased`. Pinned by `a_wait_fails_with_its_writer`.
- **Dropping a reader rejects its waiting reads and ends the stream.** In the spec only `releaseLock()`
  rejects them, with a `TypeError` where `release_lock()` gives `StreamError::ReaderReleased`. Pinned by
  `a_waiting_read_fails_and_leaves_its_chunk` and `a_waiting_byte_read_fails_and_leaves_its_bytes`.
- **`readable.cancel()` stops a transformer's `start()` or `transform()` in progress.** The spec lets the
  call run on beside `cancel()`. Here its future is dropped first, and the write in progress rejects
  with the cancel reason. Pinned by `cancel_does_not_wait_for_a_stuck_transform` and
  `cancel_does_not_wait_for_a_stuck_start`.
- **`readable.cancel()` rejects with an error that `transformer.cancel()` raised through the controller,
  even during a write.** The spec fulfils then, because the writable is not yet "errored". Pinned by
  `terminate_during_cancel_rejects_it_during_a_write_too`.

- **`error()` on a transform's controller fails a `close()` or an `abort()` that a `readable.cancel()` has
  overtaken, and the cancel with it.** In the spec both succeed. Pinned by
  `an_error_after_the_cancel_still_fails_a_close_or_an_abort`.
- **A pipe stops as soon as its destination begins to fail.** The spec's pipe goes on until the write in the sink is
  over, so the source is cancelled later, and a signal or the end of the source in the meantime decides the result.
  Pinned by `a_pipe_stops_as_soon_as_its_destination_fails`.
- **Each BYOB read that starts to wait pulls an idle source.** The spec pulls for the first one only. Pinned by
  `each_waiting_byob_read_pulls_an_idle_source`.
- **A write that waits for readable backpressure settles when `transformer.cancel()` has returned**, also if that call
  raised an error early or an `abort()` overlaps it. The spec rejects the write at once, with the reason of the abort.
  Pinned by `a_write_that_waits_for_room_waits_for_the_transformers_cancel` and
  `a_write_that_a_cancel_ended_keeps_its_reason_when_an_abort_overlaps`.
- **`writable.abort()` of a transform rejects a write that waits for readable backpressure, and runs
  `transformer.cancel()`, at once.** The spec waits for a read. Pinned by `abort_rejects_write_parked_on_backpressure`
  in `regress_T.rs`.
- **A chunk whose `size()` ends the stream is refused.** The spec drops it and lets the call succeed. Pinned by
  `a_chunk_whose_size_call_closes_the_stream_is_refused` in `regress25_readable.rs` and
  `a_strategy_can_call_the_transform_that_it_measures_for`.

**A push-model byte source and a parked read.** A source whose `pull()` produces nothing and that
`enqueue`s later, from another task, serves a read that was already waiting, whichever reader it came
from. The same goes for an out-of-band `close` or `error`. Pinned by
`push_model_default_reader_is_served` and `push_model_default_reader_gets_eof_on_out_of_band_close`.
See `docs/explainers/byte-read-delivery.md`.

**`reader.ready()`.** The spec has no such method on a reader. A waiting `ready()` counts as demand, as a
waiting read does, so it resolves at a high-water mark of 0. It asks an idle source once, and a dropped
or resolved one asks for nothing more (`it_resolves_on_every_ready_made_source`,
`it_asks_an_idle_source_once` and `once_resolved_it_asks_for_nothing_more` in
`regress25_readable.rs`).

**Byte stream pull gate.** `CallPullIfNeeded` is edge-triggered in both controllers: a pull that
produces nothing is not repeated until a read or an enqueue asks again. A waiting read counts as demand
at any high-water mark, except behind a lent buffer with bytes already queued. Pinned by
`byte_pull_gate_does_not_spin_on_progressless_pull`, `read_owned_on_idle_source_pulls_once`,
`dropped_byob_request_does_not_spin`, `byte_read_at_hwm_zero` and
`queued_bytes_behind_a_lent_buffer_are_not_demand`. The byte default high-water mark is 0, as in the spec
(`default_byte_stream_does_not_prefill`).

**Byte stream `closeRequested`.** After `close()` with bytes queued, the stream stays readable until
they are drained: `closed()` waits, and `error()` and `cancel()` still apply
(`byte_closed_waits_for_drain`, `byte_first_error_wins`,
`byte_cancel_while_closing_calls_source_cancel`).

**`respond()`.** `respond(0)` on an open stream and an over-long count are errors that leave the read
waiting, and `respond(0)` is the only valid response after `close()` (`respond_zero_is_an_error`,
`respond_zero_after_close_is_eof`). `respond()` after an `enqueue()` is an accepted divergence, listed
above.

Previously divergent, now fixed: **readable `tee` exact pull count under backpressure.** The tee
over-read by one because `should_pull` counted a per-branch *channel backlog* decremented when a
branch buffered a chunk into its own queue, not when its reader consumed it — two buffers (the
coordinator→branch channel plus the branch queue), only the channel counted. The tee was rewritten to
the spec model (`ReadableStreamDefaultTee`): no channel, the coordinator enqueues directly into both
branch controllers and gates `should_pull` on their real `desiredSize`, so the branch queue is the
only buffer and the count is exact. `tee_pulls_only_enough_to_fill_emptiest_queue` is un-ignored and
green, alongside the no-read cases (`tee_pulls_source_once_to_fill_branches`,
`tee_does_not_pull_when_source_already_errored`).

Previously divergent, now fixed: **an exception from `transform()` after `terminate()` errors the
readable with the thrown error** (WPT transform `errors.any.js`). The readable used to close
eagerly on `terminate()` even with a chunk still queued, so the following `error()` no-op'd. A
close whose queue is still draining now stays `readable` (closing) — the `Closed` transition is
deferred until a read empties the queue, and the controller's `error()` no longer gates on
`close_requested` — so the later `error()` applies. Pinned by
`transform_throw_after_terminate_errors_readable`.

### Writable files

- `start.any.js` — covered in `writable/start.rs` (write/close deferred until start; start
  rejection errors the stream; `controller.error()` during start).
- `constructor.any.js` — controller-to-`start`/`write` and HWM→desiredSize covered;
  controller-not-to-`close` is structural (`close(self)` takes no controller); the rest are
  §6 constructor/brand and Infinity-HWM (HWM is `usize`).
- `error.any.js` — `controller.error()` errors the stream and surplus-error first-wins are both
  covered (see `write.any.js` above). `error()` on an already-errored stream is a no-op; the closed-stream no-op variant is not
  separately pinned.
- `bad-underlying-sinks.any.js` — throwing `close`/`write`/`abort` → reject (covered in
  close/write/abort.rs); constructor getter-throws and non-function props are §6.
- `bad-strategies.any.js` — whole-file skip: `size` is infallible `-> usize`, HWM is `usize`;
  throwing getters are §6.
- `properties.any.js` — whole-file skip: sink-method arity is fixed by the trait signature
  (this file is the direct evidence `close()` takes zero args); §6 prototype.
- `garbage-collection.any.js` — whole-file skip: no GC; "stays alive while a write is pending"
  is a structural property of the ownership model (`SharedPtr` holds the task).

### Transform files

- `lipfuzz.any.js` — whole-file skip: a concrete JS string-substitution transform over 20
  vectors; its passthrough + flush-emits-remainder core is already covered.
- `properties.any.js` — whole-file skip: arg-count / prototype-chain introspection.
- `patched-global.any.js` — whole-file skip: constructor must avoid patched globals and
  `Object.prototype` setters.
- `invalid-realm.tentative.window.js` — whole-file skip: detached-realm lifetime; no analogue.

### Byte-stream files (plus count corrections)

- `patched-global.any.js` — whole-file skip: a patched `then()` observing `byobRequest`.
- `owning-type.tentative.any.js` (and the `-message-port` / `-video-frame` siblings) — the
  successor to the now-removed `owning-byte-source.any.js`; whole-file skip: the tentative
  owning type + `ArrayBuffer` transfer (Rust already moves owned bytes by value).
- `templated.any.js` — behaviourally covered (empty/closed/errored reads via the byte suite);
  harness meta otherwise.
- Count corrections to the byte section above: `general.any.js` is **101** tests (not "85");
  `construct-byob-request.any.js` is a **16**-case matrix (not one test). Both remain
  whole-file / near-whole-file skips (buffer model).

### Readable files

- `bad-strategies.any.js` — whole-file skip: infallible `size -> usize`, `usize` HWM (same
  bucket as the writable equivalent).
- `bad-underlying-sources.any.js` — throwing `pull`/`cancel` and enqueue/close-after-terminal
  are covered; throwing getters are §6.
- `from.any.js` — `from_vec`, `from_iterator`, `from_stream` and `try_from_stream` are the
  counterparts. Covered: the high-water mark is 0, so an item is taken per read and none before
  (`from_iterator_takes_an_item_per_read` and its siblings in `regress25_readable.rs`), the end of the
  items closes the stream, and an `Err` from `try_from_stream`'s items errors it
  (`try_from_stream_closes_when_the_stream_ends`, `try_from_stream_errors_stream` in `regress_E.rs`).
  An iterator that knows it has run out closes the stream along with its last item, which is an
  accepted divergence, listed above. Skipped: the choice between iterator protocols and malformed iterators (trait bounds), and
  `return()` on cancel (a Rust iterator has no such method and is dropped).
- `async-iterator.any.js` — `ReadableStream` implements `futures::Stream`, whose `next()` is the
  counterpart. Covered in `regress25_readable.rs`: chunks, then the error once, then the end
  (`default_stream_iteration_ends_after_the_error`, `byte_stream_iteration_ends_after_the_error`).
  Iterating does not lock the stream, so a reader taken after an abandoned `next()` gets its chunk
  (`abandoned_next_does_not_steal` in `regress_R.rs`). Skipped: overlapping `next()` calls (`next()`
  borrows the stream mutably), `return()` and `preventCancel` (leaving a loop calls nothing, and
  dropping the stream drops its source without `cancel()`), and the iterator's prototype.
- `patched-global.any.js`, `garbage-collection.any.js`, `read-task-handling.window.js` —
  whole-file skip: patched globals / GC timing / browser microtask-scope.
- top-level `queuing-strategies.any.js` — ported by `queuing_strategies/mod.rs` (Count
  `size == 1`, ByteLength `size == chunk len`, valid-HWM construction); the JS
  function-object introspection is §6.
- `crashtests/*`, `cross-realm-*`, `idlharness.any.js`, `owning-type*.tentative.*` — out of
  scope (crash regressions / cross-realm / IDL harness / tentative features).

### Identified portable gaps not yet ported

None outstanding. Every portable behaviour the audit surfaced is covered or documented as a
skip/divergence, and no `#[ignore]`d tests remain. The low-signal edges a critical re-audit had
left unpinned are now pinned directly (all found correct-by-construction — none was a bug):

- Default-stream push model — `default_stream_push_model_serves_parked_read`: an out-of-band
  `enqueue()` via a captured controller clone serves a read that parked first (the default task is
  channel-based; no serve gate needed, unlike the byte side).
- `tee` enqueue()+close() to both branches mid-read — `tee_enqueue_then_close_reaches_both_branches`;
  and stops pulling once the source errors while both branches read —
  `tee_source_error_while_reading_errors_both_and_stops_pulling`. Branches that are full, so that the tee
  is not reading, fail at once too (`full_branches_fail_as_soon_as_the_source_does`).
- Cancel during a deferred-close drain window — `cancel_during_deferred_close_drain_succeeds`: cancel
  clears the queue and closes the closing stream, resolving rather than hanging.
- piping `multiple-propagation` "closed readable → closed writable" —
  `pipe_to_empty_source_into_closed_dest_rejects`: pins that the outcome is deterministic (not
  `select!`-ordering luck, the re-audit's worry). A minor divergence from WPT — see the "Accepted
  divergences" section above and `docs/explainers/spec-divergences.md`.

The transform `controller.error()` no-op-after-terminal family (errors.any.js second-call / after
cancel / after abort / after a hook threw) is covered by the first-wins error handler plus
`transform_surplus_controller_error_is_noop_first_wins` and the cancel-6/7 tests; the standalone
captured-controller variants are not each individually pinned but exercise the same guarded path.

### Stale test-comment labels (no coverage impact)

The piping test module uses section headers `error-propagation-via-abort.any.js` /
`error-propagation-via-cancel.any.js`; the real WPT files are `error-propagation-forward` /
`-backward`. Labels only.
