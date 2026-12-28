# whatwg_streams examples

A gallery of standalone programs exercising the [`whatwg_streams`](../../crates/whatwg_streams)
crate, a Rust port of the WHATWG Streams API. Each file is self-contained; run one with:

```bash
cargo run --example <name>
```

## Examples

Bytes:

- `binary_protocol` — parse length-prefixed frames split across chunk boundaries
- `file_reader_byob` — read a file with a BYOB reader and caller-chosen buffer sizes
- `buffer_pool` — reuse buffers across BYOB reads with a small pool

Compression:

- `gzip_transform` — streaming gzip compression, confirmed by a round-trip
- `decompress_stream` — streaming gzip decompression (pairs with `gzip_transform`)
- `archive_creator` — stream files into a `.tar.gz`, one tar block at a time

Files:

- `log_filter` — filter log lines to ERROR and write them to a file
- `csv_processor` — filter CSV rows by a column value
- `json_stream` — stream records out of an NDJSON file, parsing each line as it arrives

Pipelines:

- `backpressure_demo` — watch a fast producer stall against a slow sink (prints `desired_size`)
- `multi_stage_pipeline` — a five-stage pipeline that changes type at each step, output as gzipped NDJSON

Sockets:

- `http_response` — stream an HTTP response body off a `TcpStream`
- `tcp_relay` — wrap the halves of a TCP socket as a stream source and sink
- `websocket_proxy` — a bidirectional WebSocket proxy over byte streams

A first source, sink, transform and pipe are in the
[crate's own examples](../../crates/whatwg_streams/examples/).

## The pipeline pattern

Build each piece with `::builder(..).spawn(spawn_fn)`, then compose:

```rust
let source = ReadableStream::builder(MySource).spawn(tokio::spawn);
let transform = TransformStream::builder(MyTransform).spawn(tokio::spawn);
let mut sink = WritableStream::builder(MySink).spawn(tokio::spawn);

// pipe_through hands back the transform's readable side; pipe_to drives it to the sink.
let mut out = source.pipe_through(transform, None).spawn(tokio::spawn);
out.pipe_to(&mut sink, None).await?;
```

For byte streams, build with `builder_bytes(..)` and read via `get_byob_reader()`.

## Notes
- Every example runs offline. The ones with sockets start their own servers on free ports.
- Files are written to the system's temporary directory.
- `decompress_stream` reads what `gzip_transform` writes, so run them in that order.
