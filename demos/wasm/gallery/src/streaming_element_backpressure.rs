//! The streaming element, written to in step with the screen: the sink writes a budget of
//! text, waits for the next frame, and resizes the budget. While it waits, the pipe reads
//! nothing from the download. The browser may still take the bytes from the server and keep
//! them.
//
// The pacing is ported to Rust from tags/streaming-element-backpressure.js of
// https://github.com/whatwg/streams:
//
// Copyright 2016 Google Inc.
// Licensed under the Apache License, Version 2.0. You may not use this file except in
// compliance with the License: http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed under the
// License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND.
//
// Changes: rewritten in Rust; the budget counts UTF-8 bytes, not UTF-16 units, and a cut falls
// after a whole character; an aborted write stops where it is.

use crate::{page, streaming_element::StreamingElement, text::DecodeText};
use std::collections::VecDeque;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::HtmlElement;
use whatwg_streams::local::{
    AbortSignal, StreamPipeOptions, StreamResult, WritableSink, WritableStream,
    WritableStreamDefaultController,
};
use whatwg_streams_web::{ReadableStreamExt, abort_signal, from_js, js_value, stream_error};

// Browsers sometimes settle on 30 frames a second and stay there, so that is the target.
const MS_PER_FRAME: f64 = 1000.0 / 30.0;
const SMALLEST_BUDGET: usize = 256;
const FRAMES_TO_SMOOTH_OVER: usize = 3;

struct PacedElement {
    element: StreamingElement,
    /// Ends a wait for a frame. The pipe's own signal cannot: once the source has closed, the
    /// pipe is shutting down and no longer acts on it, with most of the text still to write.
    stop: AbortSignal,
    /// Resolves at the frame after the current budget was started.
    frame: Option<js_sys::Promise>,
    written: usize,
    budget: usize,
    waits: VecDeque<f64>,
}

impl PacedElement {
    fn new(element: StreamingElement, stop: AbortSignal) -> Self {
        Self {
            element,
            stop,
            frame: None,
            written: 0,
            budget: 4096,
            waits: VecDeque::new(),
        }
    }

    fn start_budget(&mut self) -> Result<js_sys::Promise, JsValue> {
        let frame = page::next_frame()?;
        self.frame = Some(frame.clone());
        self.written = 0;
        Ok(frame)
    }

    fn resize_budget(&mut self, waited: f64) {
        self.waits.push_back(waited);
        if self.waits.len() > FRAMES_TO_SMOOTH_OVER {
            self.waits.pop_front();
        }
        let average = self.waits.iter().sum::<f64>() / self.waits.len() as f64;
        // An average of zero gives the largest budget there is.
        let budget = (self.budget as f64 * MS_PER_FRAME / average).ceil() as usize;
        self.budget = budget.max(SMALLEST_BUDGET);
    }
}

impl WritableSink<String> for PacedElement {
    async fn write(
        &mut self,
        chunk: String,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        let stop = self.stop.clone();
        let mut frame = match &self.frame {
            Some(frame) => frame.clone(),
            None => {
                let first = self.start_budget().map_err(stream_error)?;
                stop.with_abort(JsFuture::from(first))
                    .await?
                    .map_err(stream_error)?;
                self.start_budget().map_err(stream_error)?
            }
        };

        let mut rest = chunk.as_str();
        while !rest.is_empty() {
            // Rounding up to a whole character may pass the budget by a few bytes.
            let room = self.budget - self.written;
            let (now, later) = rest.split_at(rest.ceil_char_boundary(room));
            self.element.write_html(now).map_err(stream_error)?;
            self.written += now.len();
            rest = later;
            if self.written >= self.budget {
                let before = page::now().map_err(stream_error)?;
                stop.with_abort(JsFuture::from(frame))
                    .await?
                    .map_err(stream_error)?;
                self.resize_budget(page::now().map_err(stream_error)? - before);
                frame = self.start_budget().map_err(stream_error)?;
            }
        }
        Ok(())
    }
}

#[wasm_bindgen]
pub async fn streaming_element_backpressure(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    let response = page::fetch("../assets/commits.include", &signal).await?;
    let element = StreamingElement::new(&output).await?;

    let mut text = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local)
        .through(DecodeText::new()?);
    let stop = abort_signal(&signal)?;
    let mut sink =
        WritableStream::builder(PacedElement::new(element, stop.clone())).spawn(spawn_local);

    let options = StreamPipeOptions::new().signal(stop);
    text.pipe_to(&mut sink, Some(options))
        .await
        .map_err(js_value)
}
