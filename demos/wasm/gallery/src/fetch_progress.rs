//! A download fills a progress bar as its chunks are read, then shows the picture. A switch puts
//! a slow network in between: a transform that waits, so nothing more is read from the
//! download. The browser may still take the bytes from the server and keep them.

use crate::page;
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{HtmlElement, HtmlInputElement, HtmlProgressElement};
use whatwg_streams::Bytes;
use whatwg_streams::local::{StreamResult, TransformStreamDefaultController, Transformer};
use whatwg_streams_web::{ReadableStreamExt, from_js, js_value, stream_error};

/// The most bytes the slow network passes at a time, and how long each such piece takes.
const PIECE: usize = 16 * 1024;
const PIECE_MILLISECONDS: i32 = 100;

struct SlowNetwork {
    on: bool,
}

impl Transformer<Bytes, Bytes> for SlowNetwork {
    async fn transform(
        &mut self,
        mut chunk: Bytes,
        controller: &mut TransformStreamDefaultController<Bytes>,
    ) -> StreamResult<()> {
        if !self.on {
            return controller.enqueue(chunk);
        }
        while !chunk.is_empty() {
            let piece = chunk.split_to(chunk.len().min(PIECE));
            let waited = page::sleep(PIECE_MILLISECONDS).map_err(stream_error)?;
            JsFuture::from(waited).await.map_err(stream_error)?;
            controller.enqueue(piece)?;
        }
        Ok(())
    }
}

/// The bar and the line under it.
struct Progress {
    bar: HtmlProgressElement,
    text: web_sys::Element,
    /// The `Content-Length`, when the server gives one.
    total: Option<u32>,
}

impl Progress {
    fn new(output: &HtmlElement, total: Option<u32>) -> Result<Self, JsValue> {
        let bar: HtmlProgressElement = page::document()?.create_element("progress")?.dyn_into()?;
        // A bar with no value shows that the end is not known.
        if let Some(total) = total {
            bar.set_max(f64::from(total));
            bar.set_value(0.0);
        }
        output.append_child(&bar)?;
        let text = page::append(output, "p", "")?;
        Ok(Self { bar, text, total })
    }

    /// Shows `received` bytes, short of a full bar: only `finish` fills it.
    fn show(&self, received: usize) {
        let text = match self.total {
            Some(total) => {
                self.bar
                    .set_value((received as f64).min(f64::from(total) - 1.0));
                format!("{received} of {total} bytes")
            }
            None => format!("{received} bytes"),
        };
        self.text.set_text_content(Some(&text));
    }

    fn finish(&self, received: usize) {
        self.bar.set_max(received as f64);
        self.bar.set_value(received as f64);
        self.text
            .set_text_content(Some(&format!("{received} of {received} bytes")));
    }
}

#[wasm_bindgen]
pub async fn fetch_progress(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    let slow: HtmlInputElement = page::document()?
        .get_element_by_id("slow")
        .ok_or_else(|| js_sys::Error::new("the page has no slow network switch"))?
        .dyn_into()?;

    let response = page::fetch("../assets/png-logo.png", &signal).await?;
    let total = response
        .headers()
        .get("content-length")?
        .and_then(|length| length.parse().ok());
    let progress = Progress::new(&output, total)?;

    let stream = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local)
        .through(SlowNetwork { on: slow.checked() });

    let reader = stream.get_reader();
    let parts = js_sys::Array::new();
    let mut received = 0;
    while let Some(chunk) = reader.read().await.map_err(js_value)? {
        // Aborting the `fetch` errors only what has not arrived yet, and the slow network may
        // still be working through the rest.
        if signal.aborted() {
            let reason = stream_error(signal.reason());
            reader.cancel(Some(reason)).await.map_err(js_value)?;
            return Err(signal.reason());
        }
        received += chunk.len();
        progress.show(received);
        parts.push(&js_sys::Uint8Array::from(&chunk[..]));
    }

    let blob = web_sys::Blob::new_with_u8_array_sequence(&parts)?;
    let picture = page::image("", "The downloaded picture", 320, 240)?;
    page::show_picture(&output, picture, &blob).await?;
    progress.finish(received);
    Ok(())
}
