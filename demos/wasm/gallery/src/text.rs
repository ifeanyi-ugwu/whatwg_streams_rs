//! Transformers from bytes to lines of text.

use wasm_bindgen::JsValue;
use whatwg_streams::Bytes;
use whatwg_streams::local::{StreamResult, TransformStreamDefaultController, Transformer};
use whatwg_streams_web::stream_error;

/// UTF-8 decoding, as the browser's `TextDecoderStream` does it: a character split between two
/// chunks is held until it is whole.
pub struct DecodeText(web_sys::TextDecoder);

impl DecodeText {
    pub fn new() -> Result<Self, JsValue> {
        web_sys::TextDecoder::new().map(Self)
    }
}

impl Transformer<Bytes, String> for DecodeText {
    async fn transform(
        &mut self,
        chunk: Bytes,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> StreamResult<()> {
        let options = web_sys::TextDecodeOptions::new();
        options.set_stream(true);
        let text = self
            .0
            .decode_with_u8_array_and_options(&chunk, &options)
            .map_err(stream_error)?;
        controller.enqueue(text)
    }

    async fn flush(
        &mut self,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> StreamResult<()> {
        let rest = self.0.decode().map_err(stream_error)?;
        if rest.is_empty() {
            return Ok(());
        }
        controller.enqueue(rest)
    }
}

/// Splits text at `\n`. A last line without one is sent when the input ends.
#[derive(Default)]
pub struct SplitLines {
    partial: String,
}

impl Transformer<String, String> for SplitLines {
    async fn transform(
        &mut self,
        chunk: String,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> StreamResult<()> {
        self.partial.push_str(&chunk);
        let Some(end) = self.partial.rfind('\n') else {
            return Ok(());
        };
        let rest = self.partial.split_off(end + 1);
        for line in std::mem::replace(&mut self.partial, rest).split_terminator('\n') {
            controller.enqueue(line.to_owned())?;
        }
        Ok(())
    }

    async fn flush(
        &mut self,
        controller: &mut TransformStreamDefaultController<String>,
    ) -> StreamResult<()> {
        if self.partial.is_empty() {
            return Ok(());
        }
        controller.enqueue(std::mem::take(&mut self.partial))
    }
}
