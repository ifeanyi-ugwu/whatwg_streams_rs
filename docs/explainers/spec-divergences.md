# Deliberate divergences from the WHATWG Streams spec

This library reproduces the spec's **behaviour**, not JavaScript's **idioms** — that
distinction, and the long list of idiom-only WPT tests skipped because of it, lives in
[`WPT_COVERAGE.md`](../../crates/whatwg_streams/tests/WPT_COVERAGE.md). In the places below it goes
further and *deliberately* differs from a literal reading of the spec, because there the spec's own
behaviour is either **worse for users** or **unreachable** through a Rust API. Each is a considered
choice, pinned by a test. The ledger carries a one-line conformance entry for each; the reasoning
lives here.

## 1. Teeing: cancelling one branch resolves now, not "when both cancel"

`tee()` splits one source into two **branches** that read the same data independently. Cancelling a
branch means "I'm done with *this copy*." The key fact:

> Cancelling one branch does **not** cancel the source. The other branch still wants the data. The
> source is only cancelled once **both** branches give up.

So there are two separate events:

| event | when | can it fail? |
| --- | --- | --- |
| **detach a branch** | immediately, on `branch.cancel()` | no — you just stop feeding it |
| **cancel the shared source** | later, only once *both* branches cancel | yes — `source.cancel()` can throw |

The spec ties `branch.cancel()`'s promise to the **second** event (both branches share one composite
cancel promise). Two consequences follow, and both hurt the common case:

```js
// SPEC:
const [a, b] = readable.tee();
await a.getReader().cancel();   // ⚠️ HANGS FOREVER if you keep reading b
//   ...a.cancel()'s promise waits for the source cancel, which waits for b to cancel too.
```

- Cancelling **one** branch and moving on — the single most common tee usage — **hangs**.
- A throwing `source.cancel()` rejects **both** branches.

This implementation keeps the two events separate. The **first** branch to cancel resolves `Ok`
immediately — an honest statement that *its branch* is detached, which claims nothing about the
source (one-branch cancel never reaches it). Only the **second** branch, which actually triggers
`source.cancel()`, reflects its result:

```rust
let (a, b) = readable.tee();
a_reader.cancel(None).await;    // Ok immediately — branch a detached, keep reading b
// ... if both cancel and source.cancel() throws:
//     first-to-cancel  → Ok    (its branch detached: true)
//     second-to-cancel → Err   (it ran source.cancel(), which threw)
```

**The one rough edge:** on a *both-branches* cancel with a throwing `source.cancel()`, the failure
surfaces on whichever branch cancels **last**, not symmetrically ("last one out reports whether
turning off the lights failed"). A deterministic error path would be pure polish.

A branch can also leave by being dropped, which the spec has no equivalent for. Dropping is not
cancelling, but a dropped branch no longer needs the source. A branch cancelled after the other was
dropped is therefore the last one out, and its `cancel()` reports the result of `source.cancel()`.
If both are dropped, the source is dropped without a call to `cancel()`.

**Verdict:** this is the better behaviour for users. The spec's composite promise conflates "detach a
branch" with "clean up the source," and the price is a hang in the common case. Adopting strict
fidelity would reintroduce that hang. Pinned exactly (not with a loose `is_err() || is_err()`) by
`tee_failing_source_cancel_propagates_to_branch_cancel`.

## 2. Piping: which error wins when a broken source meets a broken destination

The source errored with `error1` and the destination fails with `error2`. **Which error does
`source.pipeTo(dest)` reject with?** It depends on how far the destination has got:

- **`erroring`**: it has failed, and a call to its sink is still running. Aborting it rejects with its
  own error, so the pipe reports `error2`.
- **`errored`**: it has failed, and its sink is finished with. Aborting it does nothing, so the pipe
  reports `error1`.

This impl has both states and gives both answers. The difference is in when a destination whose
`start()` calls `controller.error()` moves from one to the other:

| the destination's `start()` | Spec | This impl |
| --- | --- | --- |
| errors, and is still running when the pipe looks | `error2` | `error2` |
| errors and returns at once | `error2` for a pipe started in the same tick, then `error1` | `error1` |

**Why:** the spec runs `start()` inside the constructor and lets it count as finished one microtask
later. Here the stream's task runs it. A pipe that starts before the task does aborts a destination
that has not failed yet, and one that starts after it finds the failure complete.

**Verdict:** the remaining difference needs two broken streams piped together in the tick that created
one of them, and only the error's label changes. The first row is pinned by
`a_pipe_reports_the_error_of_a_destination_that_is_still_failing`, and the second by
`a_destination_that_has_failed_leaves_the_source_error_to_be_reported`.

## 3. Piping: an empty source into a closed destination errors, it doesn't shrug

Think of `pipe_to` as plumbing: a **source** is a faucet (data comes out), a **destination** is a
bucket (data goes in). It reads from the faucet and pours into the bucket until the faucet runs dry,
then seals the bucket.

- **Empty source** = a faucet already off. Read it and it says "done, nothing here."
  (`ReadableStream::from_vec(Vec::<u32>::new())`)
- **Closed destination** = a bucket already sealed shut. You cannot pour into it. (`writer.close()`
  up front.)

```
     empty faucet  ──pipe_to──▶  sealed bucket
     (nothing to pour)           (can't accept anything)

         succeed (nothing happened), or fail (invalid target)?
```

| | reasoning | verdict |
| --- | --- | --- |
| **WHATWG spec / WPT** | "The faucet was empty, so I never needed the bucket." | **fulfil** |
| **This impl** | "You told me to pipe into a *sealed* bucket — an invalid target, whatever the faucet held." | **reject** |

**The mechanic:** `pipe_to` checks the state of the destination before doing anything useful. The destination is already closed, so it bails immediately with
`StreamError::DestinationClosed` — the same rule as `pipe_to_closed_dest_cancels_source_and_rejects`, with no
exception carved out for "…but the source happened to be empty." The same goes for a destination that
has been told to close and has not finished.

**On determinism** (an audit worried this was luck): "source is done" and "destination closed" are
**both** true at once here. The fear was a coin flip: sometimes fulfil, sometimes reject. It is not —
`pipe_to` checks for a closed destination before a closed source, so it rejects **every time**. So
this is a fixed, predictable difference from WPT, not a race. That determinism is the whole point of
the pinning test, `pipe_to_empty_source_into_closed_dest_rejects`.

**Verdict:** the louder behaviour is arguably the more helpful one. Piping into an already-closed
destination is almost always a programming mistake; this impl surfaces it as an error rather than
silently reporting success because the source happened to be empty.

## 4. Byte streams: an enqueue does not take a lent buffer back

`byob_request()` lends a waiting read's buffer to the source. The source can enqueue a chunk before
it responds, from the same `pull()` or from another task. **What happens to the request?**

| | the request | the chunk |
| --- | --- | --- |
| **Spec** | invalidated, so a later `respond()` throws a `TypeError` | goes to the waiting read |
| **This impl** | still valid, so `respond()` succeeds | waits in the queue, behind the bytes of the response |

**Why the spec invalidates it:** the chunk completes the read, and completing it needs the buffer.
JavaScript can transfer an `ArrayBuffer` away from code that still holds a view of it, and the view
is then detached.

**Why this impl does not:** the source owns the `BytesMut` while the request is out, and nothing can
take it from its owner. Invalidating the request would leave the read to complete without its
buffer, and would lose what the source had written.

**What it means for a source:** dropping the request gives the buffer back, and the read then
completes from the queue as it would in the spec. A source that enqueues and keeps the request holds
that read up, and every read behind it, until it responds or drops the request.

**Verdict:** no byte is lost or reordered, and the call that throws in the spec succeeds here. Pinned
by `enqueued_bytes_wait_behind_the_read_that_lent_its_buffer`.

## 5. Piping: `prevent_close` does not hide a write that failed

With `prevent_close`, a pipe whose source has closed waits for the writes still in progress and then
returns. **What if one of those writes fails?**

| | pipe result |
| --- | --- |
| Spec | fulfils. The shutdown began without an error when the source closed, and later errors do not change it |
| This impl | rejects with the write's error |

The spec's result depends on timing. If the write fails a moment before the source closes, the pipe
rejects. If it fails a moment after, the pipe fulfils although the chunk was lost. Without
`prevent_close` both cases reject, because closing the failed destination rejects.

**Verdict:** `Ok` from `pipe_to` means that the destination took every chunk. Pinned by
`prevent_close_reports_a_write_that_fails_after_the_source_closed`.

## 6. Piping: an abort signal does not wait for queued writes

A pipe reads ahead until the destination's queue is full. **When the signal fires, what happens to the
chunks in that queue?**

| | queued chunks | `sink.abort()` runs |
| --- | --- | --- |
| Spec | all written first | after the last of them |
| This impl | rejected with the signal's reason | after the write already in the sink, if there is one |

The spec's "shutdown with an action" waits until every chunk that was read has been written, and only
then performs the action, here cancelling the source and aborting the destination. With a slow sink
and a long queue, that keeps a stopped pipe working for as long as the queue lasts.

**Verdict:** a signal means "stop now", and `WritableStream::abort` rejects queued writes in the same
way. With `prevent_abort` the destination stays open, so its queued chunks are still written and the
pipe waits for them. The source is cancelled at once in both cases. Pinned by
`a_signal_rejects_queued_writes_at_once` and `a_signal_with_prevent_abort_waits_for_writes`.

A destination that has already failed is the reverse case. The spec leaves it alone and rejects at
once. This pipe always waits for its own writes, and one that is still in the sink may end only when
the sink is told to abort. The pipe therefore passes the abort on, and ignores what comes of it. It does
the same if the signal fires later, while the pipe is waiting for that last write, or for its close
behind a chunk that was queued before the pipe began.

A signal that fires that late does not change what the pipe returns, because the pipe has stopped already. The
spec agrees if it stopped because the source had closed or failed. If the destination failed, the spec's pipe
stops only when that last write is over, and until then a signal decides the result
([section 14](#14-piping-a-failing-destination-stops-the-pipe-at-once)).
With `prevent_abort` nothing is passed on. Pinned by
`a_fired_signal_ends_the_write_of_a_destination_that_has_failed`, `late_signal_ends_a_stuck_write`,
`late_signal_ends_a_write_that_the_pipe_did_not_make` and
`late_signal_with_prevent_abort_leaves_the_sink_alone`.

## 7. `from_vec` and `from_iterator`: the stream closes along with its last item

`ReadableStream.from` finds the end of its items by asking for one more. **When does the stream close?**

| | after the last item is read | the end is found |
| --- | --- | --- |
| Spec | still readable | on the next pull |
| This impl, end known | closed | from the iterator's `size_hint()` |
| This impl, end not known | still readable | on the next pull |

**Why it matters:** at a high-water mark of 0, that next pull happens only if somebody reads again. Here
whoever waits on `closed()` learns with the last item that there are no more. A `tee()` branch that has
read every item also ends at once, even if the other one is full and its mode lets neither pull. When
the end is not known, that branch waits until the other one has room.

**Why not ask for the next item in every case:** `next()` can block, on a channel for instance, and the
item already taken would wait for it. It would also advance the iterator ahead of the reads.

**Verdict:** the chunks are the same, and `closed()` settles earlier. Pinned by
`a_known_last_item_closes_the_stream_with_it` and
`an_iterator_of_unknown_length_is_not_asked_ahead`, and for a tee by
`a_tee_branch_reaches_the_end_before_the_other_starts` and
`an_end_that_takes_a_pull_to_find_waits_for_room`.

## 8. Default streams: a chunk for a waiting read is still measured

A `read()` is waiting, and the source enqueues a chunk for it. **Does the chunk count towards the
queue?**

| | `size()` | `desired_size()` right after `enqueue()` |
| --- | --- | --- |
| Spec | not called | unchanged |
| This impl | called | lower by the chunk's size, until the stream's task hands the chunk over |

**Why the spec does not measure it:** `enqueue()` sees the waiting reads and gives the chunk to the
first one on the spot, so the chunk never enters the queue.

**Why this impl does:** the reads of a default stream wait inside its task, and a controller can be on
another thread. `enqueue()` cannot tell whether a read will take the chunk. One may have been sent that
the task has not seen yet, and one that the task has seen may have been dropped since. Counting the
chunk until the task decides keeps `while desired_size() > Some(0) { enqueue }` from running past the
mark. Byte streams keep their waiting reads beside the queue, behind one lock, and follow the spec.
A default stream would need the same structure.

**What it means for a source:** once the chunk has been handed over its size comes off again, and the
source is pulled as in the spec. Until then `desired_size()` can be lower than in the spec, for example
`Some(-1)` at a mark of 0. A `size()` with side effects sees more calls.

**What else is possible:**

| option | effect | cost |
| --- | --- | --- |
| Keep the reads in the task (current) | `size()` runs, and `desired_size()` can be low for a moment | none |
| Keep a count of waiting reads where `enqueue()` can see it | still wrong for a read that was dropped after it was counted | a second record of the reads, kept in step with the task's |
| Put the queue and the waiting reads behind one lock, as byte streams do | follows the spec | most of the default stream's controller and task rewritten |

**Verdict:** no chunk is lost, delayed or reordered, and the difference ends when the task runs. That
does not pay for the rewrite. It is worth another look if a source needs an exact `desired_size()`, if
a `size()` is costly or has side effects, or if the default stream's task is being restructured anyway.
Pinned by `a_chunk_for_a_waiting_read_is_measured`.

## 9. Transforms: cancelling the readable side stops the call in progress

`reader.cancel()` can arrive while `Transformer::start()` or `Transformer::transform()` is still
running. **What happens to that call?**

| | the call in progress | the write in progress |
| --- | --- | --- |
| Spec | keeps running, at the same time as `cancel()` | settles with the call's result |
| This impl | its future is dropped, and then `cancel()` runs | rejects with the cancel reason |

**Why the calls cannot overlap:** both take `&mut self`. `cancel()` can run only once the call has
given up its borrow of the transformer, either by returning or by being dropped.

**Why the call is dropped:** waiting for it would let a transformer that is stuck on its upstream
hold up `reader.cancel()`, and with it every pipe downstream. In the spec neither waits.

`writable.abort()` waits for the call in progress, as in the spec. A `flush()` in progress is not
stopped either: a cancel that arrives during it returns the outcome of the close, also as in the
spec.

**Verdict:** `cancel()` is as prompt as in the spec. The cost is that a transformer can be
interrupted at any `.await` in those two calls, which the docs of `Transformer` state. Pinned by
`cancel_does_not_wait_for_a_stuck_transform` and `cancel_does_not_wait_for_a_stuck_start`.

## 10. Transforms: an error raised in `cancel()` fails the cancel even during a write

`Transformer::cancel()` can call `error()` or `terminate()` on a controller cloned in `start()`, and
then return `Ok`. **What does `reader.cancel()` return?**

| | writable side idle | a write waits for room | `transform()` is running |
| --- | --- | --- | --- |
| Spec | rejects with that error | rejects with that error | fulfils, because the writable side is still "erroring" |
| This impl | rejects with that error | rejects with that error | rejects with that error |

**Why the running call matters in the spec:** a failed writable side becomes "errored" only when the sink has
no call running, and that is the state the spec looks at. The error releases a write that waits for room, and
nothing releases a `transform()`.

**Why it does not here:** `Transformer::cancel()` runs in the transform's own task, some time after
`reader.cancel()` was called. A write that starts in between would decide the result.

**The same rule holds the other way round.** `reader.cancel()` can arrive while a `close()` runs
`Transformer::flush()`, or an `abort()` runs `Transformer::cancel()`. The transformer then calls `error()` on its
controller and returns `Ok`:

| | the `close()` or the `abort()` | the `cancel()` |
| --- | --- | --- |
| Spec | fulfils, because the cancelled readable side is "closed" and an error does nothing to it | fulfils |
| This impl | rejects with that error | rejects with that error |

**Verdict:** an error that the transformer raises is reported in every case. Pinned by
`terminate_during_cancel_errors_the_writable`, `terminate_during_cancel_rejects_it_during_a_write_too` and
`an_error_after_the_cancel_still_fails_a_close_or_an_abort`.

## 11. Byte tees: a branch's BYOB buffer does not reach the source

A BYOB read on a `tee()` branch offers a buffer. **Can the source write into it?**

| | `byob_request()` in the source | how the bytes get into the branches |
| --- | --- | --- |
| Spec | the reading branch's buffer | written into that buffer, and copied for the other branch |
| This impl | `None` | one chunk shared by both branches, and copied out by each BYOB read |

**Why:** the tee reads the source with a plain `read()`, which lends no buffer. The chunk it gets is a
`Bytes`, which is immutable, so both branches can hold the same one. The spec copies for the second
branch because a JavaScript buffer can be changed by whoever holds it.

**What else is possible:** the tee can read into the buffer of a branch that has a BYOB read waiting,
and copy the result for the other one. That saves a copy on one branch, and lets the source skip
allocating a chunk of its own. It adds cases that the tee does not have today:

- the read is dropped while its buffer is with the source
- either branch is cancelled or dropped during the read
- the stream closes while the buffer is out

**What it means for a source:** `byob_request()` returns `None` under a tee, as it does for a plain
`read()`. A source has to handle that with `enqueue()`.

**Verdict:** the bytes and their order are the same. One saved copy does not pay for the new cases. It
is worth another look if the copy shows up in a profile. No public signature stands in the way. Pinned
by `a_byte_tee_lends_its_source_no_buffer`.

## 12. Readers: dropping one releases it, and ends the stream

`read()` returns a future that does not borrow the reader, so the reader can go while a read is still
waiting. **What happens to the read, and to the stream?**

| | a read that waits | the stream |
| --- | --- | --- |
| Spec, `releaseLock()` | rejects with a `TypeError` | open, and its next chunk goes to the next reader |
| This impl, `release_lock()` | fails with `StreamError::ReaderReleased` | the same |
| Spec, no reference to the reader is left | goes on, as the stream still refers to the reader | open |
| This impl, reader dropped | fails with `StreamError::ReaderReleased` | ends, and its source is dropped |

**Why dropping differs:** a reader is the only handle to its stream, so nobody can read any more once it is
gone ([ADR 0003](../adr/0003-consuming-readers-and-writers.md)). JavaScript cannot tell that a program has let
go of a reader. If a read kept the stream alive, a forgotten future would hold the source open.

**A read that has its chunk still returns it**, as a promise that is fulfilled does in the spec. If its future
is dropped instead, the chunk goes back to where it was in the queue, also when another reader has the
stream by then.

**`closed()` and `ready()` follow the same rule.** One that waits when its reader goes fails with
`ReaderReleased`, as the spec rejects the closed promise. If the stream had ended before that, it reports the
end. The spec has no `ready()` on a reader.

**What it means for a caller:** keep the reader until its reads are over, or treat `ReaderReleased` as the end
of a read that nobody waits for.

**Verdict:** no chunk is lost. Pinned by `a_waiting_read_fails_and_leaves_its_chunk`,
`a_waiting_byte_read_fails_and_leaves_its_bytes`, `a_chunk_that_a_pipe_gives_back_finds_its_place` and
`a_wait_fails_with_its_reader`.

## 13. Writers: dropping one ends the waits, and the stream takes no more

The futures of a writer do not borrow it either. **What happens to them when the writer goes?**

| | `ready()` and `closed()` that wait | the stream |
| --- | --- | --- |
| Spec, `releaseLock()` | reject with a `TypeError` | open for the next writer |
| This impl, `release_lock()` | fail with `StreamError::WriterReleased` | the same |
| Spec, no reference to the writer is left | go on, as the stream still refers to the writer | open |
| This impl, writer dropped | fail with `StreamError::WriterReleased` | writes what it has accepted, and drops its sink |

**A wait that was over reports that.** If the stream had ended, or if there was room, the future says so when
it is polled, as a settled promise does. A `closed()` that waits while the sink is still closing or aborting
fails, in the spec as well.

**The other futures go on.** `write()`, `flush()`, `close()` and `abort()` report what the sink does.
`enqueue_when_ready()` borrows the writer, which therefore cannot go before it.

**What it means for a caller:** a task that watches `closed()` has to share the writer, in an `Arc` or an `Rc`.
Its share keeps the stream open. If the producers drop theirs without a `close()` or an `abort()`, the task waits
for ever.

**Verdict:** no accepted chunk is lost. Pinned by `a_wait_fails_with_its_writer`,
`a_wait_that_was_over_reports_that` and `a_wait_does_not_outlast_its_writer_while_the_stream_ends`.

## 14. Piping: a failing destination stops the pipe at once

A sink can call `controller.error()` while it is still writing a chunk. The destination is then "erroring", and
becomes "errored" when that write is over. **When does the pipe stop, and with which error?**

| before the write is over | Spec | This impl |
| --- | --- | --- |
| nothing else happens | source cancelled after the write, pipe rejects with the destination's error | source cancelled at once, same error |
| the signal fires | rejects with the signal's reason | rejects with the destination's error |
| the source fails, with `prevent_abort` | rejects with the source's error | rejects with the destination's error |
| the source closes, with `prevent_close` | fulfils | rejects with the destination's error |

**Why the spec waits:** its pipe looks for "errored" only. In the last three rows something else ends the pipe
first.

**Why this impl does not:** no chunk can be written any more once the destination has begun to fail. A source
that is cancelled at once does no work for a pipe that is over, however long the write takes. The pipe itself
returns after the write in both cases.

**Verdict:** the pipe returns the failure that came first. Pinned by `a_pipe_stops_as_soon_as_its_destination_fails`.

## 15. Byte streams: each BYOB read that starts to wait pulls

Two BYOB reads wait on a source whose `pull()` has returned without producing anything. **How often is the
source pulled?**

| | default reader | BYOB reader |
| --- | --- | --- |
| Spec | twice | once, because the second read joins a list that is not empty |
| This impl | twice | twice |

**Verdict:** one rule for both readers, which the docs of `ReadableByteSource::pull` state. A source that asks
for something on every call asks once more than it would in the spec. Pinned by
`each_waiting_byob_read_pulls_an_idle_source`.

## 16. Transforms: a write that waits for room settles after `Transformer::cancel()`

A write waits for room on the readable side, and the reader cancels. `Transformer::cancel()` then raises an error
through a controller cloned in `start()`, and goes on waiting for something else. **When do the write and the
writer's `closed()` settle?**

| | the write and `closed()` | the write, if an `abort()` overlaps the cancel |
| --- | --- | --- |
| Spec | reject at once | rejects with the reason of the abort |
| This impl | reject when `cancel()` returns | rejects with the reason of the cancel |

While `transform()` is running, both settle as late in the spec.

**Why:** the transform's task answers the write when the cancel that ended it is over.

**What it means for a transformer:** a `cancel()` that never returns keeps the write and `closed()` pending.
`writer.ready()` reports the error at once.

**Verdict:** only the moment and, with an overlapping abort, the label differ. Pinned by
`a_write_that_waits_for_room_waits_for_the_transformers_cancel` and
`a_write_that_a_cancel_ended_keeps_its_reason_when_an_abort_overlaps`.

## 17. Transforms: an abort does not wait for a write that waits for room

A write waits because nobody reads the other side, and the writer aborts. **What happens?**

| | the write | `abort()` and `Transformer::cancel()` |
| --- | --- | --- |
| Spec | waits for a read, then rejects with the reason | wait for the write |
| This impl | rejects with the reason at once | run at once |

**Why the spec waits:** an abort lets the running call of the sink finish, and the write that waits for room is such
a call. Only a read, a cancel or an error makes room for it.

**Verdict:** a writer that gives up because nobody reads would otherwise hang on its own `abort()`. A `transform()`
that is running is still waited for, as in the spec. Pinned by `abort_rejects_write_parked_on_backpressure`.

## 18. Strategies: a chunk whose `size()` ends the stream is refused

A strategy can hold a controller and call it from `size()`. **What happens to the chunk that is being measured if
that call closes, terminates, cancels or fails the stream?**

| | the chunk | `enqueue()`, and a write that led to it |
| --- | --- | --- |
| Spec | dropped | succeed |
| This impl | dropped | fail, as they do on a stream that had ended before |

A `write()` whose `size()` closes or aborts the writable side is refused in the spec too.

**Verdict:** `Ok` means that the stream took the chunk. Pinned by
`a_chunk_whose_size_call_closes_the_stream_is_refused` and
`a_strategy_can_call_the_transform_that_it_measures_for`.
