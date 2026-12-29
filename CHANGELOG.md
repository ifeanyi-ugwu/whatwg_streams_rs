# Changelog

Changes to the `whatwg_streams` crate that its users can notice. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

Alpha releases can contain breaking changes, and a requirement such as `"0.1.0-alpha.12"` also accepts later
alphas and `0.1.0`. `"=0.1.0-alpha.12"` holds them back. Breaking changes are marked **Breaking**.

## [Unreleased]

### Changed

- A build with `local` alone does not depend on `parking_lot`.

### Fixed

- Under `local`, an `io::Error` made from a state such as `StreamError::Closed` converts back to that state. It used
  to come back as `Other` with the state's message, so a match on the state after `AsyncRead` or `AsyncWrite`
  failed. An `Other` still keeps only its kind and message.
  As under `send`, such a `StreamError` does not downcast to `io::Error`. Match on the state.
- An `io::Error` made from `StreamError::Canceled`, `Closing`, `Closed`, `DestinationClosed` or `TaskDropped` has the
  kind `BrokenPipe`. It used to be `Other`, so under `send` the kind was lost when an `AsyncWrite` error was converted
  to a `StreamError` and back. `AsyncRead` changes with it: a read of a stream whose task ended early, such as by a
  panic, fails with `BrokenPipe`. So does an `AsyncWrite` into a transform whose readable side was dropped, or cancelled
  without a reason, which used to fail with `Other`.

### Removed

- **Breaking:** `BackpressureMode::Unbounded`. Since alpha.12 it has behaved as `SpecCompliant` does, because a tee reads
  its source only when a branch asks for a chunk. Use `SpecCompliant` in its place.

## [0.1.0-alpha.13] - 2026-12-27

### Changed

- The source of a teed byte stream is lent the buffer of a branch's `read_owned`, so `byob_request()` can
  return `Some` under a tee. What the source writes there reaches that branch without a copy, and the other
  branch gets a copy no longer than the buffer.
- Cancelling a byte tee branch while the source holds its buffer returns an empty buffer to that read.
- **Breaking:** a default stream hands a chunk to a waiting read inside `enqueue()`. It does not call `size()` for it,
  and `desired_size()` does not count it. A `while desired_size() > Some(0)` loop goes on while a reader
  on another thread keeps up, so limit how much one `pull()` enqueues, or `.await` now and then.
- A read of a default stream takes a queued chunk when `read()` is called, so its first poll can be ready.
  `close()`, `error()` and `cancel()` settle the waiting reads before they return.
- A panic in `size()` errors the stream, and still comes out of the call that measured. It used to leave the
  stream open or, inside a source or sink call, end it with `TaskDropped`. On a transform's readable
  side it errors both sides. On a transform's writable side the reads return what is queued and then fail
  with the same error, rather than with `WritableDropped`.
- **Breaking:** a stream whose task ends early rejects waiting and later calls with the error that had already
  failed it, such as from `controller.error()` or a `size()` that panicked. On a byte stream only `cancel()`
  changes. These calls used to get `TaskDropped`, which they still get when nothing had failed the stream, as
  does the `abort()` whose reason failed it.

## [0.1.0-alpha.12] - 2026-12-26

Most programs written for `0.1.0-alpha.11` need changes, and some behaviour changes without a compiler error. The
[migration guide](https://github.com/ifeanyi-ugwu/whatwg_streams_rs/blob/v0.1.0-alpha.12/docs/migrating-from-0.1.0-alpha.11.md)
has the code to change and
[what the compiler does not report](https://github.com/ifeanyi-ugwu/whatwg_streams_rs/blob/v0.1.0-alpha.12/docs/migrating-from-0.1.0-alpha.11.md#what-the-compiler-does-not-report).

### Added

- `ReadableStream::try_from_stream`, for streams whose items can be errors.
- `TransformStream::from_parts`, which makes one transform stream of a readable and a writable side.
- `WritableStreamDefaultWriter::try_enqueue`, which hands the chunk back when the queue has no room.
- `WritableStream::flush`, which needs no writer.
- `ready()` on the BYOB reader.
- `is_closed_or_errored()` on the byte and transform controllers.
- `StreamError::downcast_ref`, which finds the error that a source, sink or transformer returned.
- `TeeCancelReasons`, with the cancel reason of each branch of a tee.
- Conversion of `StreamError` into `std::io::Error`.
- Boxed and shared queuing strategies.
- `Debug` for every public type.

### Changed

- **Breaking:** the `local` feature adds the module `whatwg_streams::local` and no longer replaces the types at the
  crate root. `send` and `local` can be on together.
- **Breaking:** `get_reader()`, `get_byob_reader()` and `get_writer()` take the stream, and `release_lock()` gives it
  back. Stream types no longer name their source or sink.
- **Breaking:** `close()`, `abort()`, `cancel()`, `flush()` and reads take effect when called. Dropping the future
  does not undo the call. A dropped read loses no data.
- **Breaking:** releasing or dropping a reader or a writer fails its waiting futures.
- **Breaking:** the reason of a cancel or an abort is an `Option<StreamError>`, where it was a `String`.
- **Breaking:** `StreamError` is `#[non_exhaustive]` and has a variant for each stream state.
- **Breaking:** `pipe_to()` borrows both ends mutably, and `StreamPipeOptions` is set through methods.
- **Breaking:** a sink sees an abort through `controller.signal()`. `error()` and `terminate()` return nothing.
- **Breaking:** the high-water mark of a byte stream is set with `high_water_mark(bytes)` and defaults to 0.
- **Breaking:** `read_owned()` returns only the buffer, cut to the bytes read, and refuses an empty buffer.
- **Breaking:** an empty chunk on a byte stream is an error, and so is `respond(0)` on a BYOB request.
- **Breaking:** `AsyncWrite::write` returns once the chunk is queued. `flush()` or `close()` reports the outcome.
- **Breaking:** a writer's `desired_size()` is an `Option<isize>` and can be negative.
- **Breaking:** queuing strategies for the `Send` streams have to be `Send + Sync`.
- **Breaking:** `from_vec`, `from_iterator` and `from_stream` take an item only when it is read.
- **Breaking:** every public item is exported from the crate root alone.

### Removed

- **Breaking:** the `spawn_ref` family of methods, `TeeConfig`, `PipeBuilder::new` and `locked()`.

### Fixed

- Dropping the last handle of a writable stream writes the chunks it had accepted.
- `pipe_to()` returns once the destination has settled every chunk it was given, and stops when either end fails.
- `tee()` no longer hangs on an idle source or when one branch is full.
- Cancelling the readable side of a transform ends a `transform()` that is stuck.
- A transform applies backpressure by the sizes its strategy gives.
- Producers on several threads that call `enqueue_when_ready()` pass the high-water mark by less than one chunk.
- A producer that never stops lets other tasks on its thread run.
- `impl_stream_error_from!` compiles outside the crate.

## Earlier versions

`0.1.0-alpha.1` to `0.1.0-alpha.11` have no entries. The
[tags](https://github.com/ifeanyi-ugwu/whatwg_streams_rs/tags) mark their commits.

[Unreleased]: https://github.com/ifeanyi-ugwu/whatwg_streams_rs/compare/v0.1.0-alpha.13...HEAD
[0.1.0-alpha.13]: https://github.com/ifeanyi-ugwu/whatwg_streams_rs/compare/v0.1.0-alpha.12...v0.1.0-alpha.13
[0.1.0-alpha.12]: https://github.com/ifeanyi-ugwu/whatwg_streams_rs/compare/v0.1.0-alpha.11...v0.1.0-alpha.12
