//! HTML streams into the page through the browser's own parser, so it renders as it arrives:
//! bytes, text, a sink that feeds a parser.
//
// The element is ported to Rust from tags/streaming-element.js of
// https://github.com/whatwg/streams:
//
// Copyright 2016 Google Inc.
// Licensed under the Apache License, Version 2.0. You may not use this file except in
// compliance with the License: http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed under the
// License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND.
//
// Changes: rewritten in Rust; a type of the gallery instead of a custom element.

use crate::{page, text::DecodeText};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{HtmlDocument, HtmlElement, HtmlIFrameElement};
use whatwg_streams::local::{
    StreamPipeOptions, StreamResult, WritableSink, WritableStream, WritableStreamDefaultController,
};
use whatwg_streams_web::{ReadableStreamExt, abort_signal, from_js, js_value, stream_error};

/// An element of the page that HTML can be written into, piece by piece.
///
/// A hidden iframe opens an element with `document.write`, and that element is moved into
/// `parent`. The iframe's parser still holds it open, so what is written next goes into it.
/// Dropping the value ends the document and removes the iframe.
pub struct StreamingElement {
    iframe: HtmlIFrameElement,
    document: HtmlDocument,
}

impl StreamingElement {
    pub async fn new(parent: &HtmlElement) -> Result<Self, JsValue> {
        let page = page::document()?;
        let body = page
            .body()
            .ok_or_else(|| js_sys::Error::new("there is no body"))?;
        let iframe: HtmlIFrameElement = page.create_element("iframe")?.dyn_into()?;
        iframe.style().set_property("display", "none")?;
        body.append_child(&iframe)?;

        let loaded = js_sys::Promise::new(&mut |resolve, _| iframe.set_onload(Some(&resolve)));
        iframe.set_src("");
        JsFuture::from(loaded).await?;
        iframe.set_onload(None);

        // `dyn_into` would fail: the document belongs to the iframe's window, not to this one.
        let document: HtmlDocument = iframe
            .content_document()
            .ok_or_else(|| js_sys::Error::new("the iframe has no document"))?
            .unchecked_into();
        let element = Self { iframe, document };
        element.write_html("<streaming-element-inner>")?;
        let inner = element
            .document
            .query_selector("streaming-element-inner")?
            .ok_or_else(|| js_sys::Error::new("the parser made no element"))?;
        parent.append_child(&inner)?;
        Ok(element)
    }

    pub fn write_html(&self, html: &str) -> Result<(), JsValue> {
        self.document.write_1(html)
    }
}

impl Drop for StreamingElement {
    fn drop(&mut self) {
        // Nothing is left to do about a failure here.
        let _ = self.write_html("</streaming-element-inner>");
        let _ = self.document.close();
        self.iframe.remove();
    }
}

impl WritableSink<String> for StreamingElement {
    async fn write(
        &mut self,
        chunk: String,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.write_html(&chunk).map_err(stream_error)
    }
}

#[wasm_bindgen]
pub async fn streaming_element(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    let response = page::fetch("../assets/commits.include", &signal).await?;
    let element = StreamingElement::new(&output).await?;

    let mut text = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local)
        .through(DecodeText::new()?);
    let mut sink = WritableStream::builder(element).spawn(spawn_local);

    let options = StreamPipeOptions::new().signal(abort_signal(&signal)?);
    text.pipe_to(&mut sink, Some(options))
        .await
        .map_err(js_value)
}
