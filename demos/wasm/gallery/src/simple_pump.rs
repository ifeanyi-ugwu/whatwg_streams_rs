//! An image is copied through a custom stream: its source reads one stream and enqueues into
//! the next, and the result becomes a second picture.

use crate::page;
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{HtmlElement, HtmlImageElement};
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

fn image(source: &str, alt: &str) -> Result<HtmlImageElement, JsValue> {
    let image: HtmlImageElement = page::document()?.create_element("img")?.dyn_into()?;
    image.set_src(source);
    image.set_alt(alt);
    image.set_width(150);
    image.set_height(84);
    Ok(image)
}

#[wasm_bindgen]
pub async fn simple_pump(output: HtmlElement, signal: web_sys::AbortSignal) -> Result<(), JsValue> {
    const TORTOISE: &str = "../assets/tortoise.png";
    let original = image(TORTOISE, "Tortoise original")?;
    output.append_child(&original)?;

    let response = page::fetch(TORTOISE, &signal).await?;
    let fetched = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local);
    let from = fetched.get_reader();
    let pumped = ReadableStream::builder(Pump { from }).spawn(spawn_local);

    let copy = web_sys::Response::new_with_opt_readable_stream(Some(&into_js(pumped)?))?;
    let blob: web_sys::Blob = JsFuture::from(copy.blob()?).await?.dyn_into()?;
    let url = web_sys::Url::create_object_url_with_blob(&blob)?;
    let image = image(&url, "Tortoise copy")?;
    // The picture keeps its pixels once it has loaded, so the URL can be given back.
    let loaded = js_sys::Promise::new(&mut |resolve, reject| {
        image.set_onload(Some(&resolve));
        image.set_onerror(Some(&reject));
    });
    output.append_child(&image)?;
    let shown = JsFuture::from(loaded).await;
    web_sys::Url::revoke_object_url(&url)?;
    if shown.is_err() {
        image.remove();
        return Err(js_sys::Error::new("the copy is not a picture").into());
    }
    Ok(())
}
