# whatwg_streams

The [WHATWG Streams Standard](https://streams.spec.whatwg.org/) for Rust: `ReadableStream`,
`WritableStream` and `TransformStream` with backpressure, byte streams, teeing and piping. It runs
on any async runtime, including WebAssembly in the browser.

**[Run the demos](https://ifeanyi-ugwu.github.io/whatwg_streams_rs/)**: the official Streams demos,
rebuilt with this crate and compiled to WebAssembly.

## Use it

The [crate's README](crates/whatwg_streams/README.md) has the install line, a quick start and a
guide to each kind of stream. The API documentation is on [docs.rs](https://docs.rs/whatwg_streams).

## In this repository

| Folder | Holds |
|---|---|
| [`crates/whatwg_streams/`](crates/whatwg_streams/) | the published crate |
| [`demos/wasm/`](demos/wasm/) | the browser demos, and the bridge between browser streams and the crate's |
| [`demos/native/`](demos/native/) | examples that run outside the browser |
| [`docs/`](docs/) | decisions, explanations, the migration guide and the release steps |

[Changelog](CHANGELOG.md) · [MIT license](LICENSE)
