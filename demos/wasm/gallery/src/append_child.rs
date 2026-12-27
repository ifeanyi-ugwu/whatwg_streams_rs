//! JSON lines become table rows, appended by a custom sink:
//! bytes, text, lines, commits, `<tr>` elements, DOM.

use crate::{
    page,
    text::{DecodeText, SplitLines},
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, HtmlElement};
use whatwg_streams::local::{
    StreamError, StreamPipeOptions, StreamResult, TransformStreamDefaultController, Transformer,
    WritableSink, WritableStream, WritableStreamDefaultController,
};
use whatwg_streams_web::{ReadableStreamExt, abort_signal, from_js, js_value, stream_error};

#[derive(serde::Deserialize)]
pub struct Commit {
    pub hash: String,
    pub date: String,
    pub author: String,
    pub subject: String,
}

pub struct ParseCommit;

impl Transformer<String, Commit> for ParseCommit {
    async fn transform(
        &mut self,
        line: String,
        controller: &mut TransformStreamDefaultController<Commit>,
    ) -> StreamResult<()> {
        controller.enqueue(serde_json::from_str(&line).map_err(StreamError::other)?)
    }
}

struct CommitToRow;

impl Transformer<Commit, Element> for CommitToRow {
    async fn transform(
        &mut self,
        commit: Commit,
        controller: &mut TransformStreamDefaultController<Element>,
    ) -> StreamResult<()> {
        let cells = [&*commit.hash, &commit.date, &commit.author, &commit.subject];
        controller.enqueue(row("td", cells).map_err(stream_error)?)
    }
}

/// The sink: whatever element arrives becomes a child of `parent`.
struct AppendChild {
    parent: Element,
}

impl WritableSink<Element> for AppendChild {
    async fn write(
        &mut self,
        child: Element,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.parent
            .append_child(&child)
            .map(drop)
            .map_err(stream_error)
    }
}

fn row(cell: &str, texts: [&str; 4]) -> Result<Element, JsValue> {
    let document = page::document()?;
    let row = document.create_element("tr")?;
    for text in texts {
        let cell = document.create_element(cell)?;
        cell.set_text_content(Some(text));
        row.append_child(&cell)?;
    }
    Ok(row)
}

#[wasm_bindgen]
pub async fn append_child(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    let response = page::fetch("../assets/commits.json", &signal).await?;

    let table = page::document()?.create_element("table")?;
    let heading = row("th", ["Hash", "Date", "Author", "Subject"])?;
    table.append_child(&heading)?;
    output.append_child(&table)?;

    let mut rows = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local)
        .through(DecodeText::new()?)
        .through(SplitLines::default())
        .through(ParseCommit)
        .through(CommitToRow);
    let mut sink = WritableStream::builder(AppendChild { parent: table }).spawn(spawn_local);

    let options = StreamPipeOptions::new().signal(abort_signal(&signal)?);
    rows.pipe_to(&mut sink, Some(options))
        .await
        .map_err(js_value)
}
