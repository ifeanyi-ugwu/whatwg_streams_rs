//! The random strings of `simple_random_stream.rs`, teed into two streams that are read at the
//! same time.

use crate::{
    page,
    simple_random_stream::{RandomStrings, list, list_chunks, stop_button},
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::HtmlElement;
use whatwg_streams::local::ReadableStream;
use whatwg_streams_web::{js_value, stream_error};

#[wasm_bindgen]
pub async fn simple_tee_example(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    let stop = stop_button(&output, &signal)?;
    let input = list(&output, "Custom stream input")?;
    let columns = page::append(&output, "div", "")?;
    columns.set_class_name("columns");
    let first = list(&columns, "Tee 1 output")?;
    let second = list(&columns, "Tee 2 output")?;

    let stream = ReadableStream::builder(RandomStrings {
        shown: input,
        stop: stop.clone(),
    })
    .spawn(spawn_local);

    JsFuture::from(stop).await?;
    if signal.aborted() {
        let reason = stream_error(signal.reason());
        stream.cancel(Some(reason)).await.map_err(js_value)?;
        return Err(signal.reason());
    }
    let (one, two) = stream.tee().spawn(spawn_local);
    let (one, two) = (one.get_reader(), two.get_reader());
    let (one, two) = futures::join!(list_chunks(&one, &first), list_chunks(&two, &second));
    one.and(two).map(drop)
}
