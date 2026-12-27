//! What demos ask of the page: the document and its data files.

use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::JsFuture;

pub fn document() -> Result<web_sys::Document, JsValue> {
    web_sys::window()
        .and_then(|window| window.document())
        .ok_or_else(|| js_sys::Error::new("there is no document").into())
}

/// Fetches `url`, and fails on an HTTP status outside 200 to 299.
pub async fn fetch(url: &str, signal: &web_sys::AbortSignal) -> Result<web_sys::Response, JsValue> {
    let init = web_sys::RequestInit::new();
    init.set_signal(Some(signal));
    let window = web_sys::window().ok_or_else(|| js_sys::Error::new("there is no window"))?;
    let response: web_sys::Response = JsFuture::from(window.fetch_with_str_and_init(url, &init))
        .await?
        .dyn_into()?;
    if !response.ok() {
        let message = format!("{url}: HTTP {}", response.status());
        return Err(js_sys::Error::new(&message).into());
    }
    Ok(response)
}

pub fn body(response: &web_sys::Response) -> Result<web_sys::ReadableStream, JsValue> {
    response
        .body()
        .ok_or_else(|| js_sys::Error::new("the response has no body").into())
}
