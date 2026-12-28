//! A producer writes at most one chunk every 50 ms, and waits when the queue is full. A gauge shows
//! `desired_size()`, the room left, while the sink's delay is changed.

use crate::page;
use futures::future::{Either, select};
use std::{cell::Cell, pin::pin};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Element, HtmlElement, HtmlProgressElement};
use whatwg_streams::CountQueuingStrategy;
use whatwg_streams::local::{
    StreamResult, WritableSink, WritableStream, WritableStreamDefaultController,
    WritableStreamDefaultWriter,
};
use whatwg_streams_web::{abort_signal, js_value, stream_error};

const CHUNKS: u32 = 40;
const PRODUCER_MILLISECONDS: i32 = 50;

/// Says itself what it has written, so the page shows whether it is still at work.
struct SlowSink {
    written: u32,
    line: Element,
}

impl WritableSink<u32> for SlowSink {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        // Read again for each chunk, so the slider works during a run.
        let delay = page::range("delay").map_err(stream_error)?;
        let waited = page::sleep(delay as i32).map_err(stream_error)?;
        JsFuture::from(waited).await.map_err(stream_error)?;
        self.written += 1;
        let line = format!("{} written by the sink", self.written);
        self.line.set_text_content(Some(&line));
        Ok(())
    }
}

struct Gauge {
    mark: usize,
    bar: HtmlProgressElement,
    size: Element,
    counts: Element,
    accepted: Cell<u32>,
    waits: Cell<u32>,
    least: Cell<isize>,
}

impl Gauge {
    fn show(&self, writer: &WritableStreamDefaultWriter<u32>) {
        let Some(size) = writer.desired_size() else {
            return;
        };
        self.least.set(self.least.get().min(size));
        self.bar.set_value(size as f64);
        self.size
            .set_text_content(Some(&format!("desired_size() is {size} of {}", self.mark)));
        self.counts.set_text_content(Some(&format!(
            "{} accepted, {} waits for room, least room {}",
            self.accepted.get(),
            self.waits.get(),
            self.least.get(),
        )));
    }
}

async fn produce(writer: &WritableStreamDefaultWriter<u32>, gauge: &Gauge) -> Result<(), JsValue> {
    for chunk in 1..=CHUNKS {
        if writer.desired_size() == Some(0) {
            gauge.waits.set(gauge.waits.get() + 1);
        }
        writer.enqueue_when_ready(chunk).await.map_err(js_value)?;
        gauge.accepted.set(chunk);
        gauge.show(writer);
        JsFuture::from(page::sleep(PRODUCER_MILLISECONDS)?).await?;
    }
    writer.flush().await.map_err(js_value)
}

/// The sink makes room between two chunks of the producer, so the gauge is also read every frame.
async fn watch(writer: &WritableStreamDefaultWriter<u32>, gauge: &Gauge) -> Result<(), JsValue> {
    loop {
        gauge.show(writer);
        JsFuture::from(page::next_frame()?).await?;
    }
}

#[wasm_bindgen]
pub async fn queue_gauge(output: HtmlElement, signal: web_sys::AbortSignal) -> Result<(), JsValue> {
    let mark = page::range("mark")?;
    let size = page::append(&output, "p", "")?;
    let bar: HtmlProgressElement = page::append(&output, "progress", "")?.dyn_into()?;
    bar.set_max(mark as f64);
    let gauge = Gauge {
        mark,
        bar,
        size,
        counts: page::append(&output, "p", "")?,
        accepted: Cell::new(0),
        waits: Cell::new(0),
        least: Cell::new(mark as isize),
    };

    let sink = SlowSink {
        written: 0,
        line: page::append(&output, "p", "0 written by the sink")?,
    };
    let writer = WritableStream::builder(sink)
        .strategy(CountQueuingStrategy::new(mark))
        .spawn(spawn_local)
        .get_writer();
    let stop = abort_signal(&signal)?;
    let result = {
        let work = pin!(stop.with_abort(produce(&writer, &gauge)));
        let watch = pin!(watch(&writer, &gauge));
        match select(work, watch).await {
            Either::Left((result, _)) => result,
            Either::Right((result, _)) => Ok(result),
        }
    };
    match result {
        Ok(result) => result?,
        Err(reason) => {
            writer.abort(Some(reason)).await.map_err(js_value)?;
            // An aborted stream has no `desired_size()` and drops what it had queued.
            gauge.bar.set_value(0.0);
            gauge
                .size
                .set_text_content(Some("Aborted: the queued chunks are discarded"));
            return Err(signal.reason());
        }
    }
    gauge.show(&writer);
    writer.close().await.map_err(js_value)
}
