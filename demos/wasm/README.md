# whatwg_streams — wasm demos

Browser demos of the WHATWG Streams API, compiled from Rust to WebAssembly with
[`wasm-bindgen`](https://rustwasm.github.io/wasm-bindgen/) and driving the
[`whatwg_streams`](../../crates/whatwg_streams) crate. The set mirrors the WHATWG spec demos and
MDN's [`dom-examples/streams`](https://github.com/mdn/dom-examples/tree/main/streams)
gallery — runnable live at
[mdn.github.io/dom-examples/streams](https://mdn.github.io/dom-examples/streams/) —
reimplemented in Rust.

This gallery is its own Cargo workspace, separate from the root, because `.cargo/config.toml` builds
everything in it for wasm32. It holds:

- [`gallery/`](gallery/): one crate with a module per demo, and the site under `gallery/www/`.
- [`interop/`](interop/): the bridge between browser streams and the crate's.
- [`smoke/`](smoke/): a test that drives every gallery demo in Chrome.
- one crate per demo that is not part of the gallery, under `<name>/`, linked from `index.html`
  here.

All commands below run from this directory (`demos/wasm/`).

## Prerequisites

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-pack      # or: brew install wasm-pack
```

## Build

The gallery and every other demo:

```bash
./build.sh
```

One demo outside the gallery:

```bash
cd <name>
wasm-pack build --target web     # outputs ./pkg/
```

## Browser stream bridge

[`interop/`](interop/) is the unpublished crate `whatwg_streams_web`. It converts browser streams
to and from the streams of `whatwg_streams::local`. Its tests run in Node:

```bash
wasm-pack test --node interop
```

## Run

Serve this directory (a static server is required — ES module imports and service
workers do not work over `file://`):

```bash
python3 -m http.server 8080
# gallery: http://localhost:8080/gallery/www/
# others:  http://localhost:8080/
```

Open the site at `http://localhost:8080/` (or `http://127.0.0.1:8080/`), **not** the
`http://[::]:8080/` address the server may print. Service Workers and other secure-context
features are only enabled on `localhost` / `127.0.0.1` / `[::1]`, not the `[::]` wildcard
address — the `service-worker-stream` demo will report "Service Workers not supported"
otherwise.

## Test

After `./build.sh`, with Node and Google Chrome installed:

```bash
cd smoke
npm ci
npm test
```

`./build.sh gallery` is enough for the test. `.github/workflows/gallery.yml` runs both, with the
bridge's tests, on a change to the demos or the crate.

## Adding a gallery demo

1. A module in `gallery/src/`, exporting `(output, signal) -> Result<(), JsValue>`.
2. A page at `gallery/www/<id>/index.html`, copied from another demo's.
3. An entry in `gallery/www/demos.json`, which the index, the page heading and the test read.
4. A check in `smoke/run.mjs`. A demo without one fails the test.

Material copied or ported from the originals is listed in `gallery/www/assets/NOTICE.md`.

## Demos

In the gallery:

| Demo | Original | Shows |
|------|----------|-------|
| `append-child` | WHATWG | JSON lines through four transforms into a `WritableStream` that appends table rows |
| `streaming-element` | WHATWG | HTML piped into a sink that feeds the browser's parser |
| `streaming-element-backpressure` | WHATWG | The same sink, waiting for screen frames |
| `strings-transform-stream` | MDN | A text file split into lines by a transform, read with a reader |
| `simple-pump` | MDN | A custom source that pumps one stream into another |
| `simple-random-stream` | MDN | A push source that queues until stopped |
| `simple-tee-example` | MDN | `tee()`, with both branches read at once |
| `simple-writer` | MDN | A writer that waits on `ready()` before each byte |

Outside it:

| Demo | Shows |
|------|-------|
| `grayscale-png` | Decode a PNG in Rust, grayscale it through a `TransformStream` |
| `png-chunks` | Stream a PNG over fetch and parse its chunk structure through a `TransformStream` |
| `streaming-fetch-progress` | Wrap a fetch body reader as a `ReadableSource` and count bytes |
| `service-worker-stream` | A service worker streams a response; a Rust sink writes it to the DOM |

## Notes

- The demos use the streams in `whatwg_streams::local`
  (`default-features = false, features = ["local"]`), which are `Rc`-based and drop the
  `Send`/`Sync` bounds — the right fit for the browser's single-threaded `spawn_local`.
