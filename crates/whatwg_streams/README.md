# whatwg_streams

[![Crates.io](https://img.shields.io/crates/v/whatwg_streams.svg)](https://crates.io/crates/whatwg_streams)
[![Documentation](https://docs.rs/whatwg_streams/badge.svg)](https://docs.rs/whatwg_streams)

The [WHATWG Streams Standard](https://streams.spec.whatwg.org/) for Rust:
`ReadableStream`, `WritableStream` and `TransformStream` with backpressure, byte
streams with BYOB ("bring your own buffer") readers, teeing and piping. It runs on
any async runtime.

## Install

```toml
[dependencies]
whatwg_streams = "0.1.0-alpha.13"
```

The examples below also use `tokio = { version = "1", features = ["macros", "rt"] }`
and `futures = "0.3"`.

## Quick start

```rust
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::ReadableStream;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let stream = ReadableStream::from_vec(vec![1, 2, 3]).spawn(spawn_local);
            let reader = stream.get_reader();

            let mut got = Vec::new();
            while let Some(n) = reader.read().await.unwrap() {
                got.push(n);
            }
            assert_eq!(got, [1, 2, 3]);
        })
        .await;
}
```

`get_reader` and `get_writer` take the stream, so nothing else can read from it or
write to it in the meantime. `release_lock` gives it back. Tasks that share a reader
or a writer hold it in an `Arc` or an `Rc`.

## Spawning

Each stream is driven by a task. `.spawn(..)` takes a function that receives that
task as a boxed future and runs it on an executor of your choice. The examples
here use `spawn_local`, which takes the task of [either kind of stream](#send-and-local-streams).
The streams at the root of the crate work with `tokio::spawn` too.

`.spawn(..)` drops whatever the function returns. A handle that cancels its task
on drop, such as `smol::Task`, has to be detached, or reads fail with
`StreamError::TaskDropped`.

### smol

```rust
use whatwg_streams::ReadableStream;

fn main() {
    let executor = smol::LocalExecutor::new();

    smol::block_on(executor.run(async {
        let stream = ReadableStream::from_vec(vec![1, 2, 3])
            .spawn(|task| executor.spawn(task).detach());
        let reader = stream.get_reader();

        assert_eq!(reader.read().await.unwrap(), Some(1));
    }));
}
```

The streams at the root of the crate can use the global executor,
`.spawn(|task| smol::spawn(task).detach())`.

### futures `LocalPool`

```rust
use futures::{executor::LocalPool, task::LocalSpawnExt};
use whatwg_streams::ReadableStream;

fn main() {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();

    pool.run_until(async move {
        let stream = ReadableStream::from_vec(vec![1, 2, 3])
            .spawn(|task| spawner.spawn_local(task).unwrap());
        let reader = stream.get_reader();

        assert_eq!(reader.read().await.unwrap(), Some(1));
    });
}
```

`.prepare()` returns the stream and the task future without spawning, for code
that drives the future itself.

## Readable streams

A stream can wrap a `Vec`, an iterator or a `futures::Stream`:

```rust
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::ReadableStream;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let _vec = ReadableStream::from_vec(vec![1, 2, 3]).spawn(spawn_local);
            let _iterator = ReadableStream::from_iterator(0..100).spawn(spawn_local);

            let letters = futures::stream::iter(["a", "b", "c"]);
            let stream = ReadableStream::from_stream(letters).spawn(spawn_local);
            let reader = stream.get_reader();

            assert_eq!(reader.read().await.unwrap(), Some("a"));
        })
        .await;
}
```

`from_stream` passes every item through as a chunk. For a stream of `Result`s,
[`try_from_stream`](#errors) errors the stream on the first `Err`.

Items are taken one at a time, as they are read. To take some ahead of the
reads, set a [strategy](#queuing-strategies) with a high-water mark above 0.

For other producers, implement `ReadableSource`: `pull` runs when the stream
wants data and calls `enqueue` or `close` on the controller.

```rust
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::{
    ReadableSource, ReadableStream, ReadableStreamDefaultController, StreamResult,
};

struct Countdown(u32);

impl ReadableSource<u32> for Countdown {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        if self.0 == 0 {
            controller.close()
        } else {
            self.0 -= 1;
            controller.enqueue(self.0)
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let stream = ReadableStream::builder(Countdown(2)).spawn(spawn_local);
            let reader = stream.get_reader();

            assert_eq!(reader.read().await.unwrap(), Some(1));
            assert_eq!(reader.read().await.unwrap(), Some(0));
            assert_eq!(reader.read().await.unwrap(), None);
        })
        .await;
}
```

## Writable streams

Implement `WritableSink` for the destination. `write` on the writer resolves once
the sink has processed the chunk.

```rust
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::{
    CountQueuingStrategy, StreamResult, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

struct ConsoleSink;

impl WritableSink<String> for ConsoleSink {
    async fn write(
        &mut self,
        chunk: String,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        println!("{chunk}");
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let stream = WritableStream::builder(ConsoleSink)
                .strategy(CountQueuingStrategy::new(10))
                .spawn(spawn_local);
            let writer = stream.get_writer();

            // Wait for the sink to take this chunk.
            writer.write("first".to_string()).await.unwrap();

            // Wait for room in the queue, then queue without waiting for the sink.
            writer.ready().await.unwrap();
            writer.enqueue("second".to_string()).unwrap();

            // The same two steps in one call.
            writer.enqueue_when_ready("third".to_string()).await.unwrap();

            // Writes the queued chunks, then closes the sink.
            writer.close().await.unwrap();
        })
        .await;
}
```

`write`, `close`, `abort`, `cancel` and `read` take effect when they are called. The
future reports the outcome, and dropping it does not take the call back. A `read` whose
future is dropped leaves its chunk for the next one.

`try_enqueue` queues a chunk only if there is room, and gives it back otherwise.

## Transform streams

A `Transformer` receives what is written to one side and enqueues its output on
the other. `pipe_through` connects a readable to it:

```rust
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::{
    ReadableStream, StreamResult, TransformStream, TransformStreamDefaultController,
    Transformer,
};

struct Uppercase;

impl Transformer<&'static str, String> for Uppercase {
    async fn transform(
        &mut self,
        chunk: &'static str,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> StreamResult<()> {
        controller.enqueue(chunk.to_uppercase())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let source =
                ReadableStream::from_vec(vec!["hello", "world"]).spawn(spawn_local);
            let transform = TransformStream::builder(Uppercase).spawn(spawn_local);
            let output = source.pipe_through(transform, None).spawn(spawn_local);
            let reader = output.get_reader();

            assert_eq!(reader.read().await.unwrap(), Some("HELLO".to_string()));
            assert_eq!(reader.read().await.unwrap(), Some("WORLD".to_string()));
        })
        .await;
}
```

The readable side of a `TransformStream` has a high-water mark of `0` by default,
as in the spec, and a `write` resolves only once the readable side is read. Drive
the two sides concurrently, through `pipe_through` or `pipe_to` or on separate
tasks. Writing and then reading on the same task deadlocks. A
`readable_strategy` with a higher mark lets the readable side buffer ahead.

## Piping

`pipe_to` moves every chunk into a writable stream and then closes it. If one end
fails, the pipe passes that error on as the reason to cancel or abort the other end,
and returns it. An `AbortController` stops a pipe in flight, and the pipe then returns
the reason it was given, or `StreamError::Aborted` without one:

```rust
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::{
    AbortController, ReadableStream, StreamPipeOptions, StreamResult, WritableSink,
    WritableStream, WritableStreamDefaultController,
};

struct StopAfter {
    remaining: u32,
    controller: AbortController,
}

impl WritableSink<u32> for StopAfter {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.remaining = self.remaining.saturating_sub(1);
        if self.remaining == 0 {
            self.controller.abort(Some("enough".into()));
        }
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let controller = AbortController::new();
            let options = StreamPipeOptions::new().signal(controller.signal());

            let mut source = ReadableStream::from_iterator(0..).spawn(spawn_local);
            let mut destination = WritableStream::builder(StopAfter {
                remaining: 3,
                controller,
            })
            .spawn(spawn_local);

            let result = source.pipe_to(&mut destination, Some(options)).await;

            assert_eq!(result.unwrap_err().to_string(), "enough");
        })
        .await;
}
```

`pipe_to` borrows both ends, and the caller has them back when it returns.
`prevent_close`, `prevent_abort` and `prevent_cancel` leave the corresponding end
open when the other one finishes or fails. In a `pipe_through`, the pipe owns the
writable side of the transform and drops it when it ends. With `prevent_close` or
`prevent_abort`, the output then ends in an error after the last chunk.

## Teeing

`tee` splits a stream into two branches that each receive every chunk:

```rust
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::ReadableStream;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let source = ReadableStream::from_vec(vec![1, 2]).spawn(spawn_local);
            let (left, right) = source.tee().spawn(spawn_local);

            for branch in [left, right] {
                let reader = branch.get_reader();
                assert_eq!(reader.read().await.unwrap(), Some(1));
                assert_eq!(reader.read().await.unwrap(), Some(2));
                assert_eq!(reader.read().await.unwrap(), None);
            }
        })
        .await;
}
```

By default, as in the spec, the faster branch drives the source and the slower
one buffers without limit. `BackpressureMode` selects other policies.

## Byte streams

A `ReadableByteSource` produces bytes, and a BYOB reader reads them into a buffer
you own. With a non-empty buffer, an `n` of `0` from `read` is the end of the
stream.

The source is pulled only while a read or a `ready()` is waiting. To read ahead, set
`.high_water_mark(bytes)` on the builder.

```rust
use futures::io::{AsyncRead, AsyncReadExt, Cursor};
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::{
    ReadableByteSource, ReadableByteStreamController, ReadableStream, StreamResult,
};

struct ReaderSource<R>(R);

impl<R> ReadableByteSource for ReaderSource<R>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    async fn pull(
        &mut self,
        controller: &mut ReadableByteStreamController,
    ) -> StreamResult<()> {
        let mut chunk = vec![0; 1024];
        let n = self.0.read(&mut chunk).await?;
        if n == 0 {
            controller.close()
        } else {
            chunk.truncate(n);
            controller.enqueue(chunk)
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let source = ReaderSource(Cursor::new(b"some bytes".to_vec()));
            let stream = ReadableStream::builder_bytes(source).spawn(spawn_local);
            let reader = stream.get_byob_reader();

            let mut buffer = [0; 4];
            let mut got = Vec::new();
            loop {
                let n = reader.read(&mut buffer).await.unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buffer[..n]);
            }
            assert_eq!(got, b"some bytes");
        })
        .await;
}
```

`read_owned` takes a `BytesMut` instead and returns it cut to the bytes that were read. A
source can write straight into that buffer through `controller.byob_request()`.

## Queuing strategies

A strategy gives each chunk a size and sets the high-water mark, the queued size
at which backpressure applies. `CountQueuingStrategy` counts chunks and
`ByteLengthQueuingStrategy` counts bytes. Implement `QueuingStrategy` for other
measures:

```rust
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::{QueuingStrategy, ReadableStream};

struct Characters {
    limit: usize,
}

impl QueuingStrategy<String> for Characters {
    fn size(&self, chunk: &String) -> usize {
        chunk.chars().count()
    }

    fn high_water_mark(&self) -> usize {
        self.limit
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let stream = ReadableStream::from_vec(vec!["hello".to_string()])
                .strategy(Characters { limit: 1024 })
                .spawn(spawn_local);
            let reader = stream.get_reader();

            assert_eq!(reader.read().await.unwrap(), Some("hello".to_string()));
        })
        .await;
}
```

A byte stream always counts bytes. Its builder takes the mark alone, as `.high_water_mark(bytes)`.

## Errors

Operations return `StreamError`. Its `Other` variant wraps an error from your
code.
The remaining variants name what happened to the stream, such as `Aborted`,
`Closed` or `TaskDropped`, or a value that a call cannot take.

`impl_stream_error_from!` lets `?` convert your own error types
(`impl_stream_error_from!(local: E)` does it for `local::StreamError`), and
`try_from_stream` takes any stream of `Result`s whose error converts.
`downcast_ref` gives such an error back with its own type, also at the far end of a
pipeline:

```rust
use std::fmt;
use tokio::task::{LocalSet, spawn_local};
use whatwg_streams::{
    ReadableStream, StreamResult, TransformStream, TransformStreamDefaultController,
    Transformer, impl_stream_error_from,
};

#[derive(Debug, PartialEq)]
struct BadRecord(u32);

impl fmt::Display for BadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bad record {}", self.0)
    }
}

impl std::error::Error for BadRecord {}

impl_stream_error_from!(BadRecord);

struct Double;

impl Transformer<u32, u32> for Double {
    async fn transform(
        &mut self,
        chunk: u32,
        controller: &mut TransformStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        controller.enqueue(chunk * 2)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    LocalSet::new()
        .run_until(async {
            let records = futures::stream::iter([Err(BadRecord(2))]);
            let transform = TransformStream::builder(Double).spawn(spawn_local);
            let output = ReadableStream::try_from_stream(records)
                .spawn(spawn_local)
                .pipe_through(transform, None)
                .spawn(spawn_local);
            let reader = output.get_reader();

            let error = reader.read().await.unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&BadRecord(2)));
        })
        .await;
}
```

`std::io::Error` converts into `StreamError` and back, keeping its
`ErrorKind`. A `StreamError` that says a stream is closing or closed, that its
task ended early, or that the readable side of a transform is gone, becomes a
`BrokenPipe`. In the other direction, a `StreamError` that went through an
`io::Error` or a boxed error comes back as the same error. An `io::Error`
made from a `local::StreamError` converts back into a `local::StreamError`
with the same state, such as `Closed`, and keeps only the kind and the message
of any other error.

## `Send` and `local` streams

The crate has two kinds of stream with the same names and the same behaviour. Each has a feature flag:

| Feature | Import from | Shared state | Use it for |
|---|---|---|---|
| `send` (default) | `whatwg_streams` | `Arc`; sources, sinks and chunks are `Send` | multi-threaded runtimes |
| `local` | `whatwg_streams::local` | `Rc`; no `Send` bounds | single-threaded runtimes, including WebAssembly |

For the `local` streams alone:

```toml
[dependencies]
whatwg_streams = { version = "0.1.0-alpha.13", default-features = false, features = ["local"] }
```

The examples above work with these once their imports name `whatwg_streams::local`. The one under
[Errors](#errors) needs two more changes: `impl_stream_error_from` is still imported from
`whatwg_streams`, and is called as `impl_stream_error_from!(local: BadRecord)`.

Both features can be on in one build, and a program can use both kinds. They are different types:
a function that takes one `ReadableStream` does not take the other. The queuing strategies and
`BackpressureMode` are the same for both, and a `StreamError` converts into a `local::StreamError`.

A build with neither feature stops with an error that names the two.

## More

- [API documentation](https://docs.rs/whatwg_streams), or `cargo doc --open`
- [Changelog](https://github.com/ifeanyi-ugwu/whatwg_streams_rs/blob/main/CHANGELOG.md)
- [Migrating from 0.1.0-alpha.11](https://github.com/ifeanyi-ugwu/whatwg_streams_rs/blob/main/docs/migrating-from-0.1.0-alpha.11.md)
- [Where the behaviour differs from the standard](https://github.com/ifeanyi-ugwu/whatwg_streams_rs/blob/main/docs/explainers/spec-divergences.md)
- [`examples/`](examples/), which use the `Send` streams:

```sh
cargo run --example readable_source   # implement a ReadableStream source
cargo run --example writable_sink     # implement a WritableStream sink
cargo run --example transform         # a stateful TransformStream with a flush trailer
cargo run --example piping            # source -> transform -> sink
```

## License

[MIT](https://github.com/ifeanyi-ugwu/whatwg_streams_rs/blob/main/LICENSE)
