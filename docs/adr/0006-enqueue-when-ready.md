# ADR 0006 — `enqueue_when_ready()` finds room and takes it in one step

- Status: Accepted
- Date: 2026-12-26

## Context

The standard leaves backpressure to the producer: await `ready`, then call `write()`. `enqueue_when_ready()` is
the short form of that pair.

A writer can be shared by several tasks, on one thread or on several. Between `ready()` and the write another
producer can take the room. On several threads all of them can find the same room, and the queue then passes
its high-water mark by a chunk for each.

## Decision

**The future keeps the chunk and waits for room as `ready()` does. It then checks for room and adds the chunk
under one lock.** If another caller took the room first, it waits again. There is no queue of callers, and no
room is reserved.

**Any room is enough.** The queue has room while its size is below the mark, which is when `ready()` resolves in the
standard. A chunk larger than the mark would otherwise never be taken. `try_enqueue()` follows the same rule. If it
asked for room for the whole chunk, a loop of `ready()` and `try_enqueue()` would spin without waiting whenever some
room was left but not enough, and hang a current-thread runtime.

**With a mark of 0 the call waits until the stream ends**, as `ready()` does.

## Consequences

Wins:

- Producers that use `enqueue_when_ready()` or `try_enqueue()` keep to the mark between them, on any number of
  threads. The queue passes it by less than the size of one chunk, and never if every chunk has a size of 1.
- The call can be cancelled. Dropping the future before it finds room drops the chunk.
- A future that is kept and not polled holds up nobody.

Costs:

- **Order and fairness between producers are not promised.** With eight producers that did nothing else on a
  multi-thread runtime with one worker, one got 41,498 turns in a second and the others one or two each. On a
  current-thread runtime, and on six workers, each got about an eighth.
- **Each finished write that leaves room wakes every waiting call.** This is the same as for `ready()`. With a mark
  of 1, 5,000 calls that wait at once take about 0.6 seconds to finish on one thread in a release build, and 8 in a
  debug build. On six workers they take about 1.6 times as long as `ready()` followed by `enqueue()`, which needs
  fewer rounds of waking because it passes the mark.
- **`write()`, `enqueue()` and a caller's own `ready()` followed by `enqueue()` do not keep to the mark.**

## Alternatives rejected

- **A queue of callers, each of which holds its chunk until its turn.** It is fair. A future that is kept and not
  polled then holds up everyone behind it. That hangs a `select!` on `&mut call` whose other branch writes, and
  a loop over `FuturesUnordered` that writes in its body.
- **A queue of chunks, which the stream takes at the call.** Nobody has to be polled. The write can then no longer be
  cancelled, chunks from calls that nobody awaits pile up without limit, and one producer that makes such
  calls starves those that wait on `ready()`.
- **A `reserve()` that returns a permit for one chunk.** The size of a chunk is not known before the chunk is, so a
  permit cannot say how much room it holds, and a mark counted in bytes would not be kept. A permit that is held and
  not used also keeps room from the other producers. A caller that has to keep its chunk until there is room can
  retry `try_enqueue()` after `ready()`.

## Validation

`a_retry_after_ready_waits_for_the_sink` in `tests/try_enqueue.rs` checks that the `try_enqueue()` loop waits.

`tests/enqueue_when_ready.rs`:

- The `producers` module checks the mark with eight threads. Only these fail if the room is found and taken in two steps.
- `callers_that_lose_the_room_wait_again` and `a_large_chunk_passes_the_mark_by_less_than_its_size` check on one thread
  that a caller which loses waits again, and how far a large chunk goes.
- `a_dropped_call_writes_nothing_and_holds_up_nobody` covers cancelling and futures that nobody polls.
- `with_a_mark_of_0_the_call_waits_until_the_stream_ends` and `the_end_of_the_stream_reaches_every_caller` cover the
  end of the stream.
