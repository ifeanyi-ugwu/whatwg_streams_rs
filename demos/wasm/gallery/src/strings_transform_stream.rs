//! A text file becomes one `<p>` per line, read from the stream with a reader loop.

use crate::{page, text::DecodeText};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;
use whatwg_streams::local::{StreamResult, TransformStreamDefaultController, Transformer};
use whatwg_streams_web::{ReadableStreamExt, from_js, js_value};

/// Splits text at `\r\n`, `\r` or `\n`. A last line without one is sent when the input ends.
#[derive(Default)]
struct SplitAnyNewline {
    partial: String,
}

impl Transformer<String, String> for SplitAnyNewline {
    async fn transform(
        &mut self,
        chunk: String,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> StreamResult<()> {
        self.partial.push_str(&chunk);
        let mut start = 0;
        while let Some(found) = self.partial[start..].find(['\r', '\n']) {
            let end = start + found;
            let after = &self.partial[end..];
            // A `\r` at the end of the text may be the first half of a `\r\n`.
            if after == "\r" {
                break;
            }
            let newline = if after.starts_with("\r\n") { 2 } else { 1 };
            controller.enqueue(self.partial[start..end].to_owned())?;
            start = end + newline;
        }
        self.partial.drain(..start);
        Ok(())
    }

    async fn flush(
        &mut self,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> StreamResult<()> {
        if self.partial.is_empty() {
            return Ok(());
        }
        let line = self.partial.strip_suffix('\r').unwrap_or(&self.partial);
        controller.enqueue(line.to_owned())
    }
}

#[wasm_bindgen]
pub async fn strings_transform_stream(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    let response = page::fetch("../assets/goethe-faust-1.txt", &signal).await?;
    let lines = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local)
        .through(DecodeText::new()?)
        .through(SplitAnyNewline::default());

    let document = page::document()?;
    // Cancel needs nothing here: it aborts the fetch, and the error travels down to the reader.
    let reader = lines.get_reader();
    while let Some(line) = reader.read().await.map_err(js_value)? {
        let paragraph = document.create_element("p")?;
        paragraph.set_text_content(Some(&line));
        output.append_child(&paragraph)?;
    }
    Ok(())
}
