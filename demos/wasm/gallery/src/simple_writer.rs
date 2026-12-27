//! A message is written to a sink one byte at a time, each write waiting for `ready()`.

use crate::page;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, HtmlElement};
use whatwg_streams::CountQueuingStrategy;
use whatwg_streams::local::{
    StreamResult, WritableSink, WritableStream, WritableStreamDefaultController,
};
use whatwg_streams_web::{js_value, stream_error};

/// Decodes each byte as it arrives and lists it; on close, lists the whole message.
struct MessageSink {
    list: Element,
    decoder: web_sys::TextDecoder,
    result: String,
}

impl WritableSink<u8> for MessageSink {
    async fn write(
        &mut self,
        byte: u8,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        let options = web_sys::TextDecodeOptions::new();
        options.set_stream(true);
        let decoded = self
            .decoder
            .decode_with_u8_array_and_options(&[byte], &options)
            .map_err(stream_error)?;
        let line = format!("Chunk decoded: {decoded}");
        page::append(&self.list, "li", &line).map_err(stream_error)?;
        self.result.push_str(&decoded);
        Ok(())
    }

    async fn close(self) -> StreamResult<()> {
        let line = format!("[MESSAGE RECEIVED] {}", self.result);
        page::append(&self.list, "li", &line)
            .map(drop)
            .map_err(stream_error)
    }
}

/// The signal is not used: every write finishes at once, so no click can come during a run.
#[wasm_bindgen]
pub async fn simple_writer(
    output: HtmlElement,
    _signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    page::append(&output, "h2", "Results")?;
    let sink = MessageSink {
        list: page::append(&output, "ul", "")?,
        decoder: web_sys::TextDecoder::new()?,
        result: String::new(),
    };
    let writable = WritableStream::builder(sink)
        .strategy(CountQueuingStrategy::new(1))
        .spawn(spawn_local);

    let writer = writable.get_writer();
    for byte in "Hello, world.".bytes() {
        writer.ready().await.map_err(js_value)?;
        writer.write(byte).await.map_err(js_value)?;
    }
    // Every chunk is written before the writer closes.
    writer.ready().await.map_err(js_value)?;
    writer.close().await.map_err(js_value)
}
