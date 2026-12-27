//! Run with `wasm-pack test --node interop` from `demos/wasm`. Node has the browser's stream
//! classes, so these need no browser.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use wasm_bindgen_test::wasm_bindgen_test;
use whatwg_streams::Bytes;
use whatwg_streams::local::{
    ReadableStream, StreamError, StreamResult, TransformStreamDefaultController, Transformer,
    WritableSink, WritableStream, WritableStreamDefaultController,
};
use whatwg_streams_web::{
    JsError, ReadableStreamExt, abort_signal, from_js, into_js, js_value, stream_error,
};

/// A JavaScript stream that hands out `chunks` one per pull, records its cancel reason in
/// `log.reason` and counts pulls in `log.pulls`. With `end` false it then waits for ever.
#[wasm_bindgen(inline_js = "
export function js_stream(log, chunks, end) {
    let next = 0;
    log.pulls = 0;
    return new ReadableStream({
        pull(controller) {
            log.pulls++;
            if (next < chunks.length) controller.enqueue(chunks[next++]);
            else if (end) controller.close();
            else return new Promise(() => {});
        },
        cancel(reason) { log.cancelled = true; log.reason = reason; },
    }, { highWaterMark: 0 });
}
export function failing_stream(error) {
    return new ReadableStream({ pull(controller) { controller.error(error); } });
}
export function read_all(stream) {
    return new Response(stream).arrayBuffer().then(buffer => new Uint8Array(buffer));
}
export function tick() { return new Promise(resolve => setTimeout(resolve, 10)); }
")]
extern "C" {
    fn js_stream(log: &Object, chunks: &Array, end: bool) -> web_sys::ReadableStream;
    fn failing_stream(error: &JsValue) -> web_sys::ReadableStream;
    fn read_all(stream: &web_sys::ReadableStream) -> Promise;
    fn tick() -> Promise;
}

fn bytes(chunks: &[&[u8]]) -> Array {
    chunks
        .iter()
        .map(|chunk| JsValue::from(Uint8Array::from(*chunk)))
        .collect()
}

fn get(log: &Object, key: &str) -> JsValue {
    Reflect::get(log, &key.into()).unwrap()
}

async fn settle() {
    JsFuture::from(tick()).await.unwrap();
}

async fn collect(stream: &web_sys::ReadableStream) -> Vec<u8> {
    let array = JsFuture::from(read_all(stream)).await.unwrap();
    Uint8Array::new(&array).to_vec()
}

/// The reader of a browser stream, and the result of one read from it.
async fn read_one(stream: &web_sys::ReadableStream) -> Result<JsValue, JsValue> {
    let reader: web_sys::ReadableStreamDefaultReader = stream.get_reader().unchecked_into();
    JsFuture::from(reader.read()).await
}

#[wasm_bindgen_test]
async fn bytes_cross_both_ways_unchanged_and_empty_chunks_are_skipped() {
    let log = Object::new();
    let large: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
    let chunks = bytes(&[&[1, 2], &[], &large, &[3]]);
    let stream = from_js(js_stream(&log, &chunks, true))
        .unwrap()
        .spawn(spawn_local);

    let out = collect(&into_js(stream).unwrap()).await;

    let expected = [&[1, 2][..], &large, &[3]].concat();
    assert_eq!(out.len(), expected.len());
    assert!(out == expected);
    assert!(get(&log, "cancelled").is_undefined());
}

#[wasm_bindgen_test]
async fn a_byob_reader_reads_a_browser_stream() {
    let log = Object::new();
    let stream = from_js(js_stream(&log, &bytes(&[&[1, 2, 3]]), true))
        .unwrap()
        .spawn(spawn_local);
    let reader = stream.get_byob_reader();

    let mut buffer = [0; 2];
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 2);
    assert_eq!(buffer, [1, 2]);
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 1);
    assert_eq!(buffer[0], 3);
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 0);
}

#[wasm_bindgen_test]
async fn a_browser_error_keeps_its_identity_both_ways() {
    let thrown = Object::new();
    let stream = from_js(failing_stream(&thrown)).unwrap().spawn(spawn_local);
    let out = into_js(stream).unwrap();

    let error = read_one(&out).await.unwrap_err();

    assert!(Object::is(&error, &thrown));
}

#[wasm_bindgen_test]
async fn a_chunk_that_is_not_bytes_errors_the_stream_and_cancels_the_source() {
    let log = Object::new();
    let chunks = Array::of1(&"text".into());
    let stream = from_js(js_stream(&log, &chunks, true))
        .unwrap()
        .spawn(spawn_local);
    let reader = stream.get_reader();

    let error = reader.read().await.unwrap_err();
    settle().await;

    assert!(error.to_string().contains("not a Uint8Array"), "{error}");
    assert_eq!(get(&log, "cancelled").as_bool(), Some(true));
}

#[wasm_bindgen_test]
fn a_locked_browser_stream_is_refused() {
    let stream = js_stream(&Object::new(), &Array::new(), true);
    let _reader = stream.get_reader();

    assert!(from_js(stream).is_err());
}

#[wasm_bindgen_test]
async fn a_cancel_from_the_browser_reaches_the_source_with_the_same_reason() {
    let log = Object::new();
    let stream = from_js(js_stream(&log, &Array::new(), false))
        .unwrap()
        .spawn(spawn_local);
    let out = into_js(stream).unwrap();
    let reason = Object::new();
    settle().await;

    JsFuture::from(out.cancel_with_reason(&reason))
        .await
        .unwrap();

    assert!(Object::is(&get(&log, "reason"), &reason));
}

#[wasm_bindgen_test]
async fn a_cancel_ends_a_read_that_is_waiting_on_the_source() {
    let log = Object::new();
    let stream = from_js(js_stream(&log, &Array::new(), false))
        .unwrap()
        .spawn(spawn_local);
    let out = into_js(stream).unwrap();
    let reader: web_sys::ReadableStreamDefaultReader = out.get_reader().unchecked_into();
    let waiting = reader.read();
    settle().await;

    JsFuture::from(reader.cancel()).await.unwrap();
    let result = JsFuture::from(waiting).await.unwrap();

    let done = Reflect::get(&result, &"done".into()).unwrap();
    assert_eq!(done.as_bool(), Some(true));
    assert_eq!(get(&log, "cancelled").as_bool(), Some(true));
}

#[wasm_bindgen_test]
async fn dropping_the_reader_cancels_the_browser_stream() {
    let log = Object::new();
    let stream = from_js(js_stream(&log, &Array::new(), false))
        .unwrap()
        .spawn(spawn_local);
    let reader = stream.get_reader();
    settle().await;
    assert!(get(&log, "cancelled").is_undefined());

    drop(reader);
    settle().await;

    assert_eq!(get(&log, "cancelled").as_bool(), Some(true));
}

#[wasm_bindgen_test]
async fn the_browser_side_reads_nothing_until_its_consumer_asks() {
    let log = Object::new();
    let chunks = bytes(&[&[1], &[2], &[3], &[4], &[5], &[6]]);
    let stream = from_js(js_stream(&log, &chunks, true))
        .unwrap()
        .spawn(spawn_local);
    settle().await;
    let before = get(&log, "pulls").as_f64().unwrap();

    let _out = into_js(stream).unwrap();
    settle().await;

    assert_eq!(get(&log, "pulls").as_f64().unwrap(), before);
}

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

#[wasm_bindgen_test]
async fn through_chains_transformers() {
    let stream = ReadableStream::from_iterator([1, 2, 3]).spawn(spawn_local);

    let out = stream.through(Double).through(Double);

    let reader = out.get_reader();
    let mut seen = Vec::new();
    while let Some(value) = reader.read().await.unwrap() {
        seen.push(value);
    }
    assert_eq!(seen, [4, 8, 12]);
}

struct Discard;

impl WritableSink<Bytes> for Discard {
    async fn write(
        &mut self,
        _chunk: Bytes,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Ok(())
    }
}

#[wasm_bindgen_test]
async fn an_abort_signal_stops_a_pipe_with_the_same_reason() {
    let log = Object::new();
    let mut stream = from_js(js_stream(&log, &bytes(&[&[1]]), false))
        .unwrap()
        .spawn(spawn_local);
    let mut sink = WritableStream::builder(Discard).spawn(spawn_local);
    let controller = web_sys::AbortController::new().unwrap();
    let options = whatwg_streams::local::StreamPipeOptions::new()
        .signal(abort_signal(&controller.signal()).unwrap());
    let reason = Object::new();

    let abort = controller.clone();
    let theirs = reason.clone();
    spawn_local(async move {
        settle().await;
        abort.abort_with_reason(&theirs);
    });
    let error = stream.pipe_to(&mut sink, Some(options)).await.unwrap_err();
    settle().await;

    assert!(Object::is(&js_value(error), &reason));
    assert!(Object::is(&get(&log, "reason"), &reason));
}

#[wasm_bindgen_test]
fn a_signal_that_has_fired_gives_a_signal_that_has_fired() {
    let controller = web_sys::AbortController::new().unwrap();
    controller.abort();

    let ours = abort_signal(&controller.signal()).unwrap();

    assert!(ours.aborted());
}

#[wasm_bindgen_test]
fn an_error_of_the_crate_becomes_a_javascript_error_with_its_message() {
    let value = js_value(StreamError::from("bad input"));

    let error = value.dyn_into::<js_sys::Error>().unwrap();
    assert!(String::from(error.message()).contains("bad input"));
}

#[wasm_bindgen_test]
fn a_wrapped_value_displays_as_javascript_would_show_it() {
    let text = |value: JsValue| {
        let error = stream_error(value);
        error.downcast_ref::<JsError>().unwrap().to_string()
    };

    assert_eq!(text("plain".into()), "plain");
    assert_eq!(text(js_sys::Error::new("boom").into()), "Error: boom");
}
