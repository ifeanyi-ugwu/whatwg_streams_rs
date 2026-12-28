//! What demos ask of the page: the document, its data files, its frames and its timers.

use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::JsFuture;
use web_sys::HtmlImageElement;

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

// The global function, which a window and a service worker both have.
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = setTimeout, catch)]
    fn set_timeout(callback: &js_sys::Function, milliseconds: i32) -> Result<JsValue, JsValue>;
}

/// Resolves, with nothing, after `milliseconds`.
pub fn sleep(milliseconds: i32) -> Result<js_sys::Promise, JsValue> {
    let mut failure = Ok(JsValue::UNDEFINED);
    let woken = js_sys::Promise::new(&mut |resolve, _| {
        failure = set_timeout(&resolve, milliseconds);
    });
    failure?;
    Ok(woken)
}

/// A new `<img>`, not yet on the page.
pub fn image(
    source: &str,
    alt: &str,
    width: u32,
    height: u32,
) -> Result<HtmlImageElement, JsValue> {
    let image: HtmlImageElement = document()?.create_element("img")?.dyn_into()?;
    if !source.is_empty() {
        image.set_src(source);
    }
    image.set_alt(alt);
    image.set_width(width);
    image.set_height(height);
    Ok(image)
}

/// Shows the picture in `blob` in `image`, appended to `parent`. Fails for bytes that are not a
/// picture.
pub async fn show_picture(
    parent: &web_sys::Element,
    image: HtmlImageElement,
    blob: &web_sys::Blob,
) -> Result<(), JsValue> {
    let url = web_sys::Url::create_object_url_with_blob(blob)?;
    // The picture keeps its pixels once it has loaded, so the URL can be given back.
    let loaded = js_sys::Promise::new(&mut |resolve, reject| {
        image.set_onload(Some(&resolve));
        image.set_onerror(Some(&reject));
    });
    image.set_src(&url);
    parent.append_child(&image)?;
    let shown = JsFuture::from(loaded).await;
    web_sys::Url::revoke_object_url(&url)?;
    if shown.is_err() {
        image.remove();
        return Err(js_sys::Error::new("the copy is not a picture").into());
    }
    Ok(())
}

/// The control of the page with this id.
pub fn control<T: JsCast>(id: &str) -> Result<T, JsValue> {
    document()?
        .get_element_by_id(id)
        .and_then(|element| element.dyn_into().ok())
        .ok_or_else(|| js_sys::Error::new(&format!("the page has no control {id}")).into())
}

/// The number a slider is set to.
pub fn range(id: &str) -> Result<usize, JsValue> {
    let input: web_sys::HtmlInputElement = control(id)?;
    Ok(input.value_as_number() as usize)
}
