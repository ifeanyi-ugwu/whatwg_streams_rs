# How a byte read is delivered

This explains how bytes get from a source's `enqueue` to a waiting read, what happens to
them if the read is dropped, and when the source is pulled.

## The picture

A byte stream has one shared state behind one lock, and one task that owns the source.

```
              ┌────────────── ByteStreamState (one lock) ──────────────┐
  CONTROLLER  │  queue:      [ ][ ][ ]                                 │   READS
  enqueue ───►│  waiting:    reads in line, oldest first               │◄─── read()
  close       │  delivered:  bytes set aside for reads not yet polled  │     read_owned()
  error       │  state:      Readable → Closing → Closed, or Errored   │     next()
              │  needs_pull                                            │     AsyncRead, cancel()
              └───────────────────────────┬────────────────────────────┘
                                          │ wakes when a pull is wanted
                                 ┌────────▼────────┐
                                 │    BYTE TASK    │
                                 │ owns the source │
                                 └─────────────────┘
```

Reads, a reader's `cancel()` and controller calls act on the state directly, in the order they are
made. A read is made by the call to `read()`, not by the first poll of its future. The task only calls the source's `start()`, `pull()` and `cancel()`, so a pull that takes a long time does not hold up a read whose
bytes are already there. It also does not matter whether the source enqueues inside `pull()`
or from another task through a captured controller.

## One line for every kind of read

A default `read()`, a BYOB `read(&mut [u8])`, a `read_owned` and a new `AsyncRead` poll all do the same
thing, before they return a future or poll one:

1. If bytes are queued and nobody is ahead, take them.
2. If the stream has closed or errored, take that as the result.
3. Otherwise join the line.

The first poll of the future returns the result if there is one by then. After 128 reads in a row that had
their bytes that soon, the next one has to be polled twice, and wakes itself for the second. A loop of reads therefore
lets the other tasks of its thread run, even while another thread enqueues as fast as the loop reads.

A read into a `&mut [u8]` keeps the chunks that it has taken, and copies them into the buffer when it is
polled. Until then they can go back.

`enqueue` puts its chunk in the queue and serves the line from the front, under the same
lock. The bytes of a read that was waiting move to `delivered`, and the read picks them up
when it is next polled. They stop counting towards `desired_size` as soon as they move.

The kinds differ in how much they take:

| read | takes |
| --- | --- |
| default `read()`, `next()` | one queued chunk, whole and uncopied |
| BYOB `read`, `read_owned`, `AsyncRead`, with bytes already queued | as much as fits, across chunks |
| the same, after joining the line | as much as fits of one chunk |

## Dropping a read loses nothing

A dropped read leaves the line. If it had taken bytes, or some had been set aside for it, they go back into
the queue, or straight to the next read in line. This is one step under the lock, so a read that
starts afterwards cannot see later bytes first.

Bytes that come back go where they were in the stream, ahead of everything that came after
them. So if several reads are dropped, the order they are dropped in does not matter. Bytes
that another read already has are not taken away from it: with several reads in flight, bytes
that come back from the first can arrive after bytes the second already has.

`cancel()` and `error()` discard the queue, and bytes that come back after either are
discarded with it.

Releasing or dropping the reader takes every read that still waits out of the line, and each fails with
`ReaderReleased`. A read whose bytes had come keeps them. A read does not count as a handle, so the
source goes with the reader.

## A buffer lent to the source

`read_owned` waits in line together with its buffer. `byob_request()` lends that buffer to the
source, and the read keeps its place while it is out:

- `respond(n)` completes the read with the bytes in its own buffer, with no copy.
- `respond(0)`, or more bytes than the buffer holds, returns an error, and the read goes back to
  waiting with its buffer. End of stream is `close()`, never `respond(0)`.
- Dropping the request also gives the buffer back.
- Bytes enqueued in the meantime wait in the queue, since handing them to a later read would
  put that read ahead of this one.

If the stream closes while a buffer is out, the read ends once the request is answered with
`respond(0)` or dropped. `cancel()` does not wait for that, before the stream closes or after. It
drops a pull that is still running, which gives back a buffer the pull was holding. If the source
holds the request outside `pull()`, the read ends with an empty buffer.

If the task dies, no buffer is waited for either. A read whose buffer is out then gets the error,
or, on a stream that had closed, any bytes still queued and after them the end of the stream.

## When the source is pulled

A pull has to be *asked for* and *justified*.

It is asked for where the spec runs `CallPullIfNeeded`: after `start()`, when a read joins the
line, when a read takes from the queue, on `enqueue` and on `respond`. A reader's `ready()` asks too,
when it starts to wait. Asking sets `needs_pull`.

It is justified if a read or a `ready()` is waiting and nothing is queued, at any high-water mark, or
if the queue is below the high-water mark. The default mark is 0, which leaves those waits as the only
reason. Reads and queued bytes wait at the same time only behind a lent buffer, and those reads
need the buffer back before they need more bytes.

The task looks at `needs_pull` when no pull is running, clears it, and pulls if that is
justified. Two things follow:

- A pull that produces nothing is not repeated, even though the read that wanted it still
  waits. An idle source is called once, and then has to enqueue when it has something. Polling
  the same read again, or getting a buffer back from a dropped request, does not ask again.
  `enqueue` refuses an empty chunk, as the spec does. Such a pull would otherwise produce nothing,
  and leave the read waiting with no sign of why.
- A read that arrives while a pull is running is not forgotten. Its request is still set when
  the pull ends.

## Closing

`close()` with bytes still queued moves the stream to `Closing`. Nothing more can be
enqueued and the source is not pulled again, but the queue can still be read, `closed()`
stays pending, and `error()` and `cancel()` still apply. The read that empties the queue moves
it to `Closed`. Nothing changes the state after `Closed` or `Errored`.

## A note on the tee

A byte `tee` branch is a push source. Its `pull()` signals the coordinator and enqueues
nothing, and the coordinator later enqueues into the branch from outside. That is the case
described above as an idle source: one signal per request, then a wait.

The coordinator's own read of the source has no buffer. When the source calls `byob_request()`, that
read borrows one from a read waiting on a branch, and the buffer goes back to the branch's read if the
request is dropped. Borrowing and giving back are the only places where one stream's lock is held
while another's is taken, and the source's is always taken first.
