# ADR 0001 — Zero-copy byte streams via `bytes::Bytes`

- Status: Accepted
- Date: 2026-06-27

## Context

Readable byte streams (`type: "bytes"`) currently store their queue as a flat
`VecDeque<u8>` and exchange chunks at the public boundary as `Vec<u8>`. Every
byte is copied between two and three times on its way from a source to a
consumer:

- A pulling source fills a controller-owned scratch buffer (`vec![0u8; 8192]`) — copy 1.
- `enqueue_data(&scratch)` copies that into the internal `VecDeque<u8>` — copy 2.
- A default read materializes a fresh `Vec<u8>` out of the byte pool — copy 3.

A push source (`controller.enqueue(Vec<u8>)`) skips copy 1 but still pays 2 and
3, because `enqueue` takes ownership of the `Vec` only to copy its bytes into the
pool and discard it. `tee()` fans out by cloning the full `Vec<u8>` into every
branch, so an N-way tee copies each byte N more times.

The chunk type is destroyed into individual bytes the instant it crosses the
boundary, because byte-level granularity — a reader asking for N bytes and
getting them regardless of how the producer chunked the input — requires a `u8`
buffer. That requirement is real, but the *representation* of that buffer as
owned `u8` runs, copied at every hop, is not.

## Decision

Adopt `bytes::Bytes` as the byte chunk type. The internal queue becomes
`VecDeque<Bytes>`: a queue of immutable, refcounted byte chunks rather than a
flat pool of owned bytes.

`Bytes` is hardcoded rather than exposed as a generic `T: BytesLike` bound. The
only types anyone would plug into such a bound are `Bytes`/`BytesMut`, and a type
parameter would propagate bounds across the entire readable surface (tee,
builder, reader, pipe, transform interop) for no additional capability. `Bytes`
provides exactly the primitives the byte core needs: cheap `clone` (refcount),
`split_to`/`advance` (zero-copy slicing for byte-granular reads), and
`From<Vec<u8>>` / `From<&'static [u8]>`.

Boundary shapes:

- **Enqueue** accepts `impl Into<Bytes>`. A caller already holding `Bytes`
  transfers it in with no byte copy; `Vec<u8>`, `&'static [u8]`, and `String`
  convert for ergonomics.
- **Default reads** return `Bytes` — one queue entry per read (see semantics
  below).
- **BYOB reads** keep the `poll_read_into(&mut [u8])` shape. The destination is
  caller-owned, so this path copies by definition and is unchanged.
- **Sources** produce through a single enqueue-driven `pull(&mut self,
  controller)`. A chunk held as `Bytes` is enqueued by transfer; a source reading
  from elsewhere (an FD, an HTTP body) owns its read buffer — fills a `BytesMut`
  or `Vec<u8>`, then enqueues it — so the bytes reach the queue without being
  copied through the controller. EOF is signalled with `controller.close()`. The
  fill-a-buffer shape is dropped: see below.

## Why this preserves WHATWG semantics

The WHATWG byte stream is already a zero-copy design; it expresses zero-copy
through a mechanism JS has and Rust does not need.

In JS, `controller.enqueue(view)` and BYOB fills **transfer** the underlying
`ArrayBuffer` — it is detached from the producer, which can no longer touch it.
Detachment is the spec's mechanism for moving bytes without copying while staying
memory-safe: it guarantees no two parties alias the same mutable buffer. Two Rust
constructs encode this:

- ArrayBuffer transfer/detach ≙ a Rust **move**: ownership leaves the producer,
  enforced by the compiler instead of a runtime "detached" flag.
- The spec's shared immutable byte sequence ≙ **`bytes::Bytes`**: immutable,
  refcounted, freely shareable.

So `Bytes` is the faithful Rust encoding of what the spec models. The prior
copy-everything `VecDeque<u8>` design was the *less* faithful part.

| Path | Behavior | Compliance |
| --- | --- | --- |
| Default read granularity | Returns one queue entry per read | **More** faithful — the spec's `PullSteps` dequeues exactly one entry; the prior pool coalesced across enqueues |
| BYOB read | Copies available bytes into caller's `&mut [u8]`, partial allowed | Unchanged — copy is intrinsic to a caller-owned destination |
| `tee()` | Refcount-shares the same `Bytes` into both branches | Observably identical — see below |
| Backpressure / desired size | `queueTotalSize = Σ chunk.len()`, `desiredSize = HWM − queueTotalSize` | Unchanged — byte-measured |
| Source provides bytes | One enqueue-driven `pull`: enqueue chunks, `close()` for EOF | Spec's enqueue/transfer path; the auto-allocate path is redundant in Rust — see below |

### Tee: refcount instead of clone

The spec's `ReadableByteStreamTee` copies the chunk for the second branch
(`CloneAsUint8Array`), because JS `ArrayBuffer`s are mutable: if both branches
shared one buffer, a consumer mutating its view would corrupt the other branch.
The spec copies to *simulate* immutable sharing that JS cannot express. `Bytes`
is genuinely immutable shared memory, so refcount-sharing both branches yields
the identical observable result — both see the same bytes, neither can corrupt
the other — without the copy. The copy is elided because the type system
guarantees what JS must enforce by copying.

### Pull: one enqueue-driven shape, not two

The spec gives a source two ways to provide bytes:

- `controller.enqueue(view)` — the source produced its own buffer and transfers
  it in (zero-copy).
- A BYOB request + `respond(n)` — the controller hands the source a buffer (via
  `autoAllocateChunkSize`) and the source fills it.

In Rust both reduce to one: the source enqueues a `Bytes`. The auto-allocate
path exists in JS only because the source needs the controller to hand it a
*transferable* `ArrayBuffer` — JS has no other way to give the source a buffer it
can detach into the stream. A Rust source just owns its read buffer (`BytesMut`),
fills it, and enqueues the frozen result. So a controller-provided scratch buffer
buys nothing; it only forced an allocation per pull and a copy out of that
scratch into the queue. The fill-a-buffer `pull(controller, buf: &mut [u8])` is
therefore dropped in favor of a single `pull(controller)` that enqueues and
signals EOF with `close()`.

## Guardrails

These invariants keep the implementation spec-compliant:

1. Default reads hand out **immutable** chunks (`Bytes`, never `BytesMut` or a
   `&mut` into shared memory). Tee's refcount-sharing is sound only because the
   shared bytes are read-only.
2. Queue size is measured in bytes (sum of chunk lengths).
3. Partial reads and one-chunk-per-read for the default reader are permitted and
   expected.
4. Closing with bytes still queued drains the queue before signalling EOF.

## Consequences

Wins:

- Enqueue, owned-chunk reads, and tee drop from 2–3 byte copies to zero
  (move/refcount). Allocation churn (per-pull and per-read scratch `Vec`s) is
  eliminated on those paths.
- Pipe-through is zero-copy without any writable-side change: `pipe_to` is
  homogeneous in the chunk type (it takes a `WritableStream<T>` for a stream of
  `T`), and the writable core was already chunk-generic, so a byte readable pipes its `Bytes` handles straight into any `WritableSink<Bytes>`.
- Native interop with the `bytes`-based async ecosystem (hyper, tonic, object
  stores) without a `.to_vec()` at the boundary.
- BYOB reads can be zero-copy too via `read_owned` (see the BYOB-direct section):
  a source filling the transferred buffer directly avoids the queue copy that
  `read(&mut [u8])` pays.

Costs and limits:

- New dependency on `bytes`.
- `Bytes` uses atomic refcounting even under the single-threaded `local` feature.
  A non-atomic variant is not worth the complexity.
- `read(&mut [u8])` copies into the caller-owned destination; `read_owned` is the
  zero-copy alternative via ownership transfer (see the BYOB-direct section). The
  internal drain replaced the contiguous `as_slices` fast path with draining
  across front chunks (same total bytes copied, slightly more bookkeeping).
- Byte-granular reads stay zero-copy only under return-what's-at-the-front
  semantics (`Bytes::split_to`/`advance`, which are offset math). A demand for a
  single contiguous owned buffer larger than the front chunk forces coalescing —
  one copy. WHATWG permits partial returns, so this is rarely forced.

Alternatives rejected:

- **Keep `Vec<u8>`.** Simplest, but leaves every hop copying and tee cloning.
- **Generic `T: BytesLike` bound.** Cosmetic flexibility; propagates a type
  parameter and bounds across ~4400 lines for no capability the `VecDeque<u8>`
  core or the hardcoded-`Bytes` core does not already provide.
- **Relax only `enqueue(impl AsRef<[u8]>)`.** Removes the input-side ergonomic
  pinch with a one-line change, but delivers no zero-copy: the byte still lands
  in `VecDeque<u8>` by copy. Adequate only if zero-copy is not a goal.

## BYOB-direct fast path

The `read(&mut [u8])` BYOB read copies once, from the queue into the caller's
buffer. The zero-copy alternative — the source writing bytes directly into the
consumer's buffer (the spec's `byobRequest` + `respond(n)` path) — is implemented
as `read_owned`.

Rust cannot lend the consumer's `&mut [u8]` to the source across the task
boundary, so the buffer is handed over by ownership: `read_owned` transfers a
`BytesMut` into the stream (the Rust analog of a transferred `ArrayBuffer`); the
source fills it via `controller.byob_request()` and `respond(n)`, and ownership
moves back. A source that `enqueue`s instead falls back to one queue copy, and
queued bytes are served first (FIFO).

The WHATWG `ReadableByteStreamController` is itself a hybrid — a queue plus an
opportunistic BYOB-direct path — and this implements both halves. The fast path's
limits are intrinsic, not implementation choices, and hold here exactly as in the
spec: it serves only one BYOB consumer (the same bytes cannot fill two buffers,
which is why tee copies), and it requires an empty queue (FIFO). The single BYOB
reader is guaranteed by `get_byob_reader(self)`, which consumes the stream, so no extra gating is needed.

`read_owned` supports pipelining: concurrent reads queue and are served in FIFO
order (a single waiting slot would have silently dropped all but the last).
`autoAllocateChunkSize`-style direct fill for default reads is intentionally not
pursued — it removes no copy in Rust (default reads already pop `Bytes` by move,
and a source already owns its buffer), the same redundancy that retired the
fill-shape.

The full reasoning is in
[docs/explainers/byte-source-zero-copy.md](../explainers/byte-source-zero-copy.md).

## Implementation plan

1. **`byte_state.rs` internals.** Replace `VecDeque<u8>` with `VecDeque<Bytes>`;
   rewrite `poll_read_into` to drain across front chunks; add `enqueue_bytes`
   (zero-copy push) and `poll_read_chunk` (one-entry default read returning
   `Bytes`). Keep existing `ByteStreamStateInterface` signatures so the rest of
   the crate still compiles.
2. **Controller / reader / tee.** Thread `Bytes` through the readable surface:
   `enqueue(impl Into<Bytes>)`, default reads returning `Bytes`, tee branches
   sharing by refcount. The byte stream's chunk type becomes `Bytes`. The
   writable side needs no change — `pipe_to` is homogeneous in the chunk type and
   the writable core is already chunk-generic, so pipe-through into a
   `WritableSink<Bytes>` is zero-copy automatically. `Bytes` is re-exported at the
   crate root so downstream code can name it.
3. **Source contract.** Collapse `pull` to a single enqueue-driven
   `pull(&mut self, controller)`, dropping the fill-a-buffer parameter and the
   per-pull scratch allocation. Sources enqueue chunks and signal EOF with
   `controller.close()`.

## Validation

WPT byte-stream coverage (231 passing at the time of this decision) must stay
green. The default-reader granularity change (coalesced → one entry per read) is
the one observable shift; the byte default-reader tests are the place to confirm
no regression.
