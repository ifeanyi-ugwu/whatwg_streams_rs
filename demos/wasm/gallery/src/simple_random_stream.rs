//! A source pushes a random string every second, whether or not anything reads, until a button
//! is pressed. The queued strings are then read back.

use crate::page;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Element, HtmlElement};
use whatwg_streams::local::{
    ReadableSource, ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader,
    StreamResult,
};
use whatwg_streams_web::{js_value, stream_error};

const CHOICES: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*()";

fn random_chars() -> String {
    (0..8)
        .map(|_| {
            let index = (js_sys::Math::random() * CHOICES.len() as f64) as usize;
            char::from(CHOICES[index.min(CHOICES.len() - 1)])
        })
        .collect()
}

/// Pushes a string a second into its stream until `stop` resolves, then closes it. Each string is
/// also listed in `shown`.
pub struct RandomStrings {
    pub shown: Element,
    pub stop: js_sys::Promise,
}

impl ReadableSource<String> for RandomStrings {
    async fn start(
        &mut self,
        controller: &mut ReadableStreamDefaultController<String>,
    ) -> StreamResult<()> {
        // `start` has to return for the stream to be read, so the pushing is a task of its own,
        // with its own clone of the controller.
        let controller = controller.clone();
        let (shown, stop) = (self.shown.clone(), self.stop.clone());
        spawn_local(async move {
            loop {
                let Ok(second) = page::sleep(1000) else { break };
                let first = js_sys::Promise::race(&js_sys::Array::of2(&stop, &second));
                // `stop` resolves with `true`, the timer with nothing.
                if JsFuture::from(first)
                    .await
                    .is_ok_and(|value| value.is_truthy())
                {
                    let _ = controller.close();
                    break;
                }
                let string = random_chars();
                // It fails once the stream has been cancelled.
                if controller.enqueue(string.clone()).is_err() {
                    break;
                }
                if page::append(&shown, "li", &string).is_err() {
                    break;
                }
            }
        });
        Ok(())
    }
}

/// A button, and a promise that resolves with `true` when it is pressed or `signal` fires.
pub fn stop_button(
    output: &HtmlElement,
    signal: &web_sys::AbortSignal,
) -> Result<js_sys::Promise, JsValue> {
    let button = page::append(output, "button", "Stop string generation")?;
    let mut listening = Ok(());
    let stopped = js_sys::Promise::new(&mut |resolve, _| {
        let pressed = button.clone();
        // Not `once_into_js`: the signal of a finished run still fires at Reset, and resolving a
        // second time does nothing.
        let stop = Closure::<dyn FnMut()>::new(move || {
            let _ = pressed.set_attribute("disabled", "");
            let _ = resolve.call1(&JsValue::NULL, &JsValue::TRUE);
        })
        .into_js_value();
        let stop: &js_sys::Function = stop.unchecked_ref();
        // A signal that has already fired sends no event.
        if signal.aborted() {
            listening = stop.call0(&JsValue::NULL).map(drop);
            return;
        }
        listening = button
            .add_event_listener_with_callback("click", stop)
            .and_then(|()| signal.add_event_listener_with_callback("abort", stop));
    });
    listening?;
    Ok(stopped)
}

/// A heading with an empty list under it.
pub fn list(parent: &Element, heading: &str) -> Result<Element, JsValue> {
    let column = page::append(parent, "div", "")?;
    page::append(&column, "h2", heading)?;
    page::append(&column, "ul", "")
}

/// Reads to the end, listing each chunk with the count of characters so far, and gives back
/// everything that was read.
pub async fn list_chunks(
    reader: &ReadableStreamDefaultReader<String>,
    list: &Element,
) -> Result<String, JsValue> {
    let mut result = String::new();
    while let Some(chunk) = reader.read().await.map_err(js_value)? {
        result.push_str(&chunk);
        let read = result.len();
        let line = format!("Read {read} characters so far. Current chunk = {chunk}");
        page::append(list, "li", &line)?;
    }
    Ok(result)
}

#[wasm_bindgen]
pub async fn simple_random_stream(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    let stop = stop_button(&output, &signal)?;
    let columns = page::append(&output, "div", "")?;
    columns.set_class_name("columns");
    let input = list(&columns, "Custom stream input")?;
    let read = list(&columns, "Reading custom stream")?;
    page::append(&output, "h2", "Final result")?;
    let result = page::append(&output, "p", "")?;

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
    let reader = stream.get_reader();
    result.set_text_content(Some(&list_chunks(&reader, &read).await?));
    Ok(())
}
