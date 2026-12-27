//! What demos ask of the page: the document, its data files, its frames and its timers.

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

/// Resolves before the browser next paints.
pub fn next_frame() -> Result<js_sys::Promise, JsValue> {
    let window = web_sys::window().ok_or_else(|| js_sys::Error::new("there is no window"))?;
    let mut failure = Ok(0);
    let frame = js_sys::Promise::new(&mut |resolve, _| {
        failure = window.request_animation_frame(&resolve);
    });
    failure?;
    Ok(frame)
}

/// Milliseconds since the page started to load.
pub fn now() -> Result<f64, JsValue> {
    web_sys::window()
        .and_then(|window| window.performance())
        .map(|performance| performance.now())
        .ok_or_else(|| js_sys::Error::new("there is no clock").into())
}

/// Appends a new element holding `text` to `parent`.
pub fn append(
    parent: &web_sys::Element,
    tag: &str,
    text: &str,
) -> Result<web_sys::Element, JsValue> {
    let element = document()?.create_element(tag)?;
    element.set_text_content(Some(text));
    parent.append_child(&element)?;
    Ok(element)
}

/// Resolves, with nothing, after `milliseconds`.
pub fn sleep(milliseconds: i32) -> Result<js_sys::Promise, JsValue> {
    let window = web_sys::window().ok_or_else(|| js_sys::Error::new("there is no window"))?;
    let mut failure = Ok(0);
    let woken = js_sys::Promise::new(&mut |resolve, _| {
        failure =
            window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, milliseconds);
    });
    failure?;
    Ok(woken)
}
