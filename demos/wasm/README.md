# whatwg_streams — wasm demos

**Run them at <https://ifeanyi-ugwu.github.io/whatwg_streams_rs/>.**

Browser demos of the WHATWG Streams API, compiled from Rust to WebAssembly with
[`wasm-bindgen`](https://rustwasm.github.io/wasm-bindgen/) and driving the
[`whatwg_streams`](../../crates/whatwg_streams) crate. The set mirrors the WHATWG spec demos and
MDN's [`dom-examples/streams`](https://github.com/mdn/dom-examples/tree/main/streams)
gallery — runnable live at
[mdn.github.io/dom-examples/streams](https://mdn.github.io/dom-examples/streams/) —
reimplemented in Rust, plus two demos of what the crate adds.

This gallery is its own Cargo workspace, separate from the root, because `.cargo/config.toml` builds
everything in it for wasm32. It holds:

- [`gallery/`](gallery/): one crate with a module per demo, and the site under `gallery/www/`.
- [`interop/`](interop/): the bridge between browser streams and the crate's.
- [`smoke/`](smoke/): a test that drives every demo in Chrome.

All commands below run from this directory (`demos/wasm/`).

## Prerequisites

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-pack      # or: brew install wasm-pack
```

## Build

```bash
./build.sh
```

## Browser stream bridge

[`interop/`](interop/) is the unpublished crate `whatwg_streams_web`. It converts browser streams
to and from the streams of `whatwg_streams::local`. Its tests run in Node:

```bash
wasm-pack test --node interop
```

## Run

The demos need a server: ES module imports and service workers do not work over `file://`.

```bash
./serve.py          # or ./serve.py 8081
# open http://localhost:8080/
```

It tells the browser not to reuse a file without asking, so a rebuild shows on the next load.
Another static server works if it does the same.

## Test

After `./build.sh`, with Node and Google Chrome installed:

```bash
cd smoke
npm ci
npm test
```

`.github/workflows/gallery.yml` runs both, with the
bridge's tests, on a change to the demos or the crate.

`npm test` breaks and slows downloads with its own server, so it runs only against this folder.
`site.mjs` runs each demo once against a gallery served anywhere, in Chrome, Firefox or WebKit:

```bash
node site.mjs https://ifeanyi-ugwu.github.io/whatwg_streams_rs/
npx playwright-core install firefox webkit   # once, for the next line
BROWSER=firefox node site.mjs http://localhost:8080/gallery/www/
```

## Publishing

On `main`, the same workflow publishes `gallery/www/` to GitHub Pages after the tests pass, then
runs `site.mjs` against the public address in Chrome, Firefox and WebKit. A failure there
leaves the published site as it is, with no way back but another change. Pages lets a browser reuse
a file for ten minutes, so a returning visitor may see old pages for that long. The wasm and its
JavaScript are asked for by their build, so those two match.

## Browsers

Every demo has been run in Chrome and in Playwright's builds of Firefox and WebKit, not in Safari
itself. `service-worker` needs a browser with module service workers. Two things differ, with or
without this crate:

- A demo that waits stops reading, and the browser decides whether the server waits too. Chrome
  stops taking from the server once its own buffers are full, which over HTTP/2, as Pages answers,
  is more than these files hold. Firefox and WebKit go on downloading into memory.
- In Firefox, Cancel in `service-worker` stops the rows and leaves the download open.

## Adding a demo

1. A module in `gallery/src/`, exporting `(output, signal) -> Result<(), JsValue>`.
2. A page at `gallery/www/<id>/index.html`, copied from another demo's.
3. An entry in `gallery/www/demos.json`, which the index, the page heading and the test read.
4. A check in `smoke/run.mjs`, and what a finished run shows in `smoke/site.mjs`. A demo without
   them fails the test.

Material copied or ported from the originals is listed in `gallery/www/assets/NOTICE.md`.

## Demos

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
| `png-transform-stream` | MDN | `tee()`, and a transform from bytes to PNG chunks |
| `grayscale-png` | MDN | A transform from a colour PNG to a gray one, a row at a time |
| `fetch-progress` | WHATWG-linked | A download read chunk by chunk, with a slow transform that holds back the reading |
| `service-worker` | WHATWG-linked | A custom source in a service worker, streaming a page |
| `tee-modes` | none | `tee()` under three backpressure modes, with a fast and a slow reader |
| `queue-gauge` | none | A producer held back by `enqueue_when_ready()`, and `desired_size()` as it runs |

## Notes

- The demos use the streams in `whatwg_streams::local`
  (`default-features = false, features = ["local"]`), which are `Rc`-based and drop the
  `Send`/`Sync` bounds — the right fit for the browser's single-threaded `spawn_local`.
