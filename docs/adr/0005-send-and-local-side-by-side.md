# ADR 0005 — `Send` and `local` streams side by side

- Status: Accepted
- Date: 2026-12-25

## Context

The crate has two kinds of stream. One shares its state through `Arc` and asks for `Send` chunks, sources
and sinks. The other uses `Rc` and asks for nothing. The features `send` and `local` chose between them,
and both put their types at the root of the crate, so turning on both was a compile error.

Cargo builds a dependency once, with every feature that anything in the graph asks for. A program could
therefore not depend on one library that uses `send` and another that uses `local`, and neither library
could do anything about it. A server that runs `Send` streams on its worker threads and `Rc` streams on a
`LocalSet` could not be written with the crate at all.

It showed inside the repository as well. `cargo check --all-features` failed, docs.rs could show only one
kind, and the wasm demos gave the conflict as the reason for a workspace of their own.

## Decision

**Both features add types, and neither changes any.** `send`, the default, puts the `Send` types at the
root. `local` adds the module `whatwg_streams::local` with the `Rc` types under the same names. The path
of a type says which kind it is, whatever other features are on.

**One source is compiled twice.** `send.rs` and `local.rs` each mount `streams/` with `#[path]`, beside a
`platform` module of their own. All that differs between the two is in `send/platform.rs` and
`local/platform.rs`: the pointer, the lock, the boxed future, the `MaybeSend` bounds, the boxed error and
what an `io::Error` can hold. The lock is `parking_lot::Mutex` under `send` and a `RefCell` under `local`. Paths inside `streams/` are relative, so each copy finds its own neighbours.

**With neither feature the crate does not compile.** The message names the two features. An empty
crate would compile, and then report each import as missing.

**What does not depend on the kind of stream exists once.** `common.rs` holds it, and `local` exports it
again, so a program that uses only `local` imports everything from there.

| One type for both | Why it can be |
| --- | --- |
| `QueuingStrategy`, `CountQueuingStrategy`, `ByteLengthQueuingStrategy` | The trait has no bounds. The `Send` builders ask for `Send + Sync` where they take a strategy |
| `BackpressureMode`, `DefaultStream`, `ByteStream` | They hold nothing |
| `FromByteSlice` | It makes a chunk from bytes. The stream it is for adds its own bounds |
| `Bytes`, `BytesMut` | They come from the `bytes` crate |

| One type for each kind | Why it has to be |
| --- | --- |
| `StreamError`, `OtherError`, `StreamResult` | The error inside is `Send + Sync` in one and need not be in the other |
| `AbortController`, `AbortSignal`, `StreamPipeOptions` | A signal holds its reason, which is a `StreamError` |
| `StreamTypeMarker` | It names the controller of a kind of stream. `DefaultStream` and `ByteStream` implement both |
| `ReadableSource`, `WritableSink`, `Transformer`, `ReadableByteSource` | Their futures are `Send` in one |
| Streams, readers, writers, controllers and builders | They hold the state |

**A `StreamError` converts into a `local::StreamError`.** `?` works on a `Send` stream inside a local source,
sink or transformer. A state becomes the state of the same name. `downcast_ref` still finds a wrapped
error, and two conversions of one error are equal. The local error also recognises a `StreamError` inside
a box or an `io::Error`. The reverse conversion does not exist: the wrapped error may not be `Send`, so it
could keep only the text.

**The error macro has a form for each error.** `impl_stream_error_from!(E)` is for `StreamError`, and
`impl_stream_error_from!(local: E)` for `local::StreamError`. An exported macro has one path, at the root,
and cannot tell which kind its caller means.

**The integration tests are written once and run on both kinds.** They import from the root of the crate.
The package `crates/local_facade` exports `whatwg_streams::local::*` at its root, and `crates/local_tests`
depends on it under the name `whatwg_streams`. It runs the same test files, and the examples of the
README, against that. Neither package is published. CI runs `whatwg_streams` with both features on, and the local tests with `local` alone.

## Consequences

Wins:

- Two libraries that use different kinds of stream work in one program, and a program can use both kinds.
- `--all-features` builds, tests and documents the whole crate, and docs.rs shows both kinds.
- Turning on a feature does not change a type that was there without it. The one way it can still break a
  build is a pair of glob imports, listed below.

Costs:

- **A user of `local` changes every import path**, and each call of the error macro.
- **That break can arrive through `cargo update`.** A requirement such as `"0.1.0-alpha.11"` also accepts
  later alphas. A crate that uses `local` alone stops compiling when it moves to a version with this
  layout, until it changes its imports. `"=0.1.0-alpha.11"` holds it back.
- **Two glob imports can conflict.** A file with `use whatwg_streams::*` and `use whatwg_streams::local::*`
  compiles with `local` alone. Once another crate in the graph turns on `send`, each name that both have is
  ambiguous (E0659). The macro has to be imported by name, and the two never by glob together.
- **Compiling the crate with both on takes about half as long again.** On an Apple laptop, a check of the
  crate alone went from 0.3 to 0.5 seconds, and a release build from 0.8 to 1.2. The compiled library
  grew from 2.4 to 4.6 MB.
- **A program pays in size only for the kind it uses.** The `piping` example, which uses the `Send`
  streams, came to 1,160,232 bytes with `send` alone and 1,160,280 with both.
- **There are two `StreamError` types.** A function that returns one does not take the other with `?`,
  except from `Send` to `local`. A library that supports both kinds implements its sources and sinks twice.
- **`default-features = false` is still needed to build only `local`.** Leaving it out adds the `Send`
  types and changes nothing else.
- **An import from the root in a program meant to be local is not an error if `send` is on**, for
  instance because of another dependency. The compiler complains only once something in it is not `Send`.
- Compiler messages name `whatwg_streams::ReadableStream` and `whatwg_streams::local::ReadableStream` in
  full, and the two are easy to misread for each other.
- `streams/` cannot use `crate::` for its own items, and mounting it twice needs an `allow` for the lint
  `clippy::duplicate_mod`.
- The examples in the documentation name the types at the root. The documentation of `local` says so.
- A new test file has to be named in the `Cargo.toml` of `crates/local_tests`. A test there fails if it is not.

## Alternatives rejected

- **Keep the features exclusive.** It needs no migration, and most programs use one kind. It is also the
  one arrangement that Cargo's features do not support: whether a library builds depends on what other
  libraries its user happens to have.
- **Two crates, `whatwg_streams` and `whatwg_streams_local`.** Each would have plain paths and no features.
  The source would have to be in both packages, by a copy or by generating one from the other, and they
  would be released in step. The strategies would need a third crate, or would exist twice.
- **`local` wins at the root when both are on, or `send` does.** A type would then change its bounds
  because of another crate in the graph.
- **A type parameter for the pointer, as in `ReadableStream<T, Arc>`.** It needs one source and one
  compilation. The futures of a source are `Send` for one parameter and not for the other, and stable Rust
  cannot make a trait's bound depend on a parameter. Every signature would show it too.
- **A macro that defines everything for both.** Its body gets no formatting from `rustfmt`, and errors point
  into the macro.
- **One `StreamError` for both, which is `Send`.** An error that holds an `Rc` could then not go through a
  local stream, and that is one of the things `local` is for.
- **`send` as a module too, with nothing at the root.** It is symmetrical, and moves the imports of
  every user instead of those of `local` users.
- **Run each test file twice inside one package.** Each would name the types through a path of the test's
  own, and tests that only `Send` streams can run would need a macro around them.
- **Give the library of `local_tests` the name `whatwg_streams`.** It saves the second package. Two libraries
  in the workspace then write the same output file, and Cargo warns that this may become an error.

## Migration

Nothing changes for a program that uses the default features. For one that uses `local`:

| Before | After |
| --- | --- |
| `use whatwg_streams::{ReadableStream, StreamResult};` | `use whatwg_streams::local::{ReadableStream, StreamResult};` |
| `use whatwg_streams::CountQueuingStrategy;` | unchanged, or `use whatwg_streams::local::CountQueuingStrategy;` |
| `impl_stream_error_from!(BadRecord);` | `impl_stream_error_from!(local: BadRecord);` |
| `use whatwg_streams::impl_stream_error_from;` | unchanged |
| `features = ["local"]` with `default-features = false` | unchanged |

A module can keep its other paths as they are with one import that renames:

```rust
use whatwg_streams::local as streams;

type Numbers = streams::ReadableStream<std::rc::Rc<u32>>;
```

## Validation

`tests/both_flavours.rs` uses the two kinds in one program:

- `a_send_stream_feeds_a_stream_of_rcs` reads a stream that runs on a multi-threaded runtime from a local source.
- `a_send_stream_passes_its_typed_error_to_a_local_one`, `a_state_converts_to_the_state_of_the_same_name`,
  `a_converted_error_reads_like_the_original` and `a_local_stream_error_does_not_hide_a_boxed_one` cover the
  conversion.
- `one_strategy_and_one_chunk_type_serve_both` and `one_backpressure_mode_and_one_stream_kind_serve_both` cover
  the shared types, and `the_macro_covers_both_errors` the macro.
- `root_types_are_send_and_sync` names the types at the root.

`lib.rs` holds a `compile_fail` example for a `Send` stream of `Rc`s and for a local stream that is moved to
another thread. Each stands beside one that compiles and differs only in the import.
