//! An image is copied through a custom stream: its source reads one stream and enqueues into
//! the next, and the result becomes a second picture.

use crate::page;
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::HtmlElement;
use whatwg_streams::local::{
    ReadableSource, ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader,
    StreamResult,
};
use whatwg_streams::{ByteStream, Bytes};
use whatwg_streams_web::{from_js, into_js, js_value};

/// Pumps every chunk of `from` into its own stream.
struct Pump {
    from: ReadableStreamDefaultReader<Bytes, ByteStream>,
}

impl ReadableSource<Bytes> for Pump {
    async fn start(
        &mut self,
        controller: &mut ReadableStreamDefaultController<Bytes>,
    ) -> StreamResult<()> {
        while let Some(chunk) = self.from.read().await? {
            controller.enqueue(chunk)?;
        }
        controller.close()
    }
}

#[wasm_bindgen]
pub async fn simple_pump(output: HtmlElement, signal: web_sys::AbortSignal) -> Result<(), JsValue> {
    const TORTOISE: &str = "../assets/tortoise.png";
    let original = page::image(TORTOISE, "Tortoise original", 150, 84)?;
    output.append_child(&original)?;

    let response = page::fetch(TORTOISE, &signal).await?;
    let fetched = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local);
    let from = fetched.get_reader();
    let pumped = ReadableStream::builder(Pump { from }).spawn(spawn_local);

    let copy = page::image("", "Tortoise copy", 150, 84)?;
    let response = web_sys::Response::new_with_opt_readable_stream(Some(&into_js(pumped)?))?;
    let blob: web_sys::Blob = JsFuture::from(response.blob()?).await?.dyn_into()?;
    page::show_picture(&output, copy, &blob).await
}
