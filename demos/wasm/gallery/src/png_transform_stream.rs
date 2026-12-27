//! A PNG is fetched and turned into a stream of its chunks. Both streams are logged in one table,
//! each through a `tee()` of the download.

use crate::{
    page,
    png::{Chunk, ReadChunks},
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, HtmlElement};
use whatwg_streams::Bytes;
use whatwg_streams::local::{
    StreamResult, WritableSink, WritableStream, WritableStreamDefaultController,
};
use whatwg_streams_web::{ReadableStreamExt, abort_signal, from_js, js_value, stream_error};

/// What the table says a chunk is.
trait Describe {
    fn describe(&self) -> String;
}

impl Describe for Bytes {
    fn describe(&self) -> String {
        format!("{} bytes", self.len())
    }
}

impl Describe for Chunk {
    fn describe(&self) -> String {
        let described = format!("{}, {} bytes", self.name(), self.data.len());
        match self.dimensions() {
            Some((width, height)) => format!("{described}: {width} × {height}"),
            None => described,
        }
    }
}

/// Adds a table row for each chunk of one stream, and one when it closes.
struct LogRows {
    body: Element,
    stream: &'static str,
    count: u32,
}

impl LogRows {
    fn row(&self, sent: &str) -> StreamResult<()> {
        let row = page::append(&self.body, "tr", "").map_err(stream_error)?;
        for (tag, text) in [
            ("th", self.stream),
            ("td", &self.count.to_string()),
            ("td", sent),
        ] {
            page::append(&row, tag, text).map_err(stream_error)?;
        }
        Ok(())
    }
}

impl<T: Describe + 'static> WritableSink<T> for LogRows {
    async fn write(
        &mut self,
        chunk: T,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.count += 1;
        self.row(&chunk.describe())
    }

    async fn close(self) -> StreamResult<()> {
        self.row("Closed")
    }
}

#[wasm_bindgen]
pub async fn png_transform_stream(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    const LOGO: &str = "../assets/png-logo.png";
    let picture = page::image(LOGO, "The PNG being read", 320, 240)?;
    output.append_child(&picture)?;

    let response = page::fetch(LOGO, &signal).await?;
    let table = page::append(&output, "table", "")?;
    let heading = page::append(&table, "tr", "")?;
    for text in ["Stream", "Chunk no.", "Sent chunk"] {
        page::append(&heading, "th", text)?;
    }
    let body = page::append(&table, "tbody", "")?;
    let log = |stream| LogRows {
        body: body.clone(),
        stream,
        count: 0,
    };

    let (mut bytes, to_parse) = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local)
        .tee()
        .spawn(spawn_local);
    let mut chunks = to_parse.through(ReadChunks::default());

    let mut byte_log = WritableStream::builder(log("Fetch response stream")).spawn(spawn_local);
    let mut chunk_log = WritableStream::builder(log("PNG chunk stream")).spawn(spawn_local);
    let options = || {
        abort_signal(&signal)
            .map(|signal| whatwg_streams::local::StreamPipeOptions::new().signal(signal))
    };
    // Both are read to their ends: a bad PNG stops the parsing, and the download is still logged.
    let (bytes, chunks) = futures::join!(
        bytes.pipe_to(&mut byte_log, Some(options()?)),
        chunks.pipe_to(&mut chunk_log, Some(options()?)),
    );
    bytes.and(chunks).map_err(js_value)
}
