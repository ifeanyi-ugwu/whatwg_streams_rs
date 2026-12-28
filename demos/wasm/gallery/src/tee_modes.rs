//! One source is teed, and one branch is read five times slower than the other. The mode of the
//! tee decides how far the slow branch falls behind: what it has not read yet is buffered.

use crate::page;
use std::{cell::Cell, rc::Rc};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Element, HtmlElement, HtmlProgressElement, HtmlSelectElement};
use whatwg_streams::local::{
    ReadableSource, ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader,
    StreamError, StreamResult,
};
use whatwg_streams::{BackpressureMode, CountQueuingStrategy};
use whatwg_streams_web::{abort_signal, js_value};

const CHUNKS: u32 = 40;
const FAST_MILLISECONDS: i32 = 20;
const SLOW_MILLISECONDS: i32 = 100;

/// A row of the table: what one branch has read and what it still has buffered.
struct Branch {
    read: Cell<u32>,
    most: Cell<u32>,
    bar: HtmlProgressElement,
    cells: [Element; 3],
}

impl Branch {
    fn new(table: &Element, name: &str) -> Result<Self, JsValue> {
        let row = page::append(table, "tr", "")?;
        page::append(&row, "th", name)?;
        let cells = [
            page::append(&row, "td", "0")?,
            page::append(&row, "td", "0")?,
            page::append(&row, "td", "0")?,
        ];
        let bar: HtmlProgressElement = page::append(&row, "td", "")?
            .append_child(page::document()?.create_element("progress")?.as_ref())?
            .dyn_into()?;
        bar.set_max(f64::from(CHUNKS));
        bar.set_value(0.0);
        Ok(Self {
            read: Cell::new(0),
            most: Cell::new(0),
            bar,
            cells,
        })
    }

    fn show(&self, pulled: u32) {
        let buffered = pulled - self.read.get();
        self.most.set(self.most.get().max(buffered));
        self.bar.set_value(f64::from(buffered));
        for (cell, count) in self
            .cells
            .iter()
            .zip([self.read.get(), buffered, self.most.get()])
        {
            cell.set_text_content(Some(&count.to_string()));
        }
    }
}

struct Counts {
    pulled: Cell<u32>,
    line: Element,
    branches: [Branch; 2],
}

impl Counts {
    fn show(&self) {
        let pulled = self.pulled.get();
        self.line.set_text_content(Some(&format!(
            "Pulled {pulled} of {CHUNKS} chunks from the source"
        )));
        for branch in &self.branches {
            branch.show(pulled);
        }
    }
}

struct Numbers {
    counts: Rc<Counts>,
    cancelled: Rc<Cell<bool>>,
}

impl ReadableSource<u32> for Numbers {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<u32>,
    ) -> StreamResult<()> {
        let next = self.counts.pulled.get() + 1;
        self.counts.pulled.set(next);
        self.counts.show();
        controller.enqueue(next)?;
        if next == CHUNKS {
            controller.close()?;
        }
        Ok(())
    }

    async fn cancel(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
        self.cancelled.set(true);
        Ok(())
    }
}

async fn drain(
    reader: &ReadableStreamDefaultReader<u32>,
    counts: &Counts,
    branch: usize,
    milliseconds: i32,
) -> Result<(), JsValue> {
    let read = &counts.branches[branch].read;
    while reader.read().await.map_err(js_value)?.is_some() {
        read.set(read.get() + 1);
        counts.show();
        JsFuture::from(page::sleep(milliseconds)?).await?;
    }
    Ok(())
}

#[wasm_bindgen]
pub async fn tee_modes(output: HtmlElement, signal: web_sys::AbortSignal) -> Result<(), JsValue> {
    let mode: HtmlSelectElement = page::control("mode")?;
    let mode = match mode.value().as_str() {
        "SlowestConsumer" => BackpressureMode::SlowestConsumer,
        "Aggregate" => BackpressureMode::Aggregate,
        _ => BackpressureMode::SpecCompliant,
    };
    let mark = page::range("mark")?;

    page::append(&output, "h2", &format!("{mode:?}, high-water mark {mark}"))?;
    let line = page::append(&output, "p", "")?;
    let table = page::append(&output, "table", "")?;
    let head = page::append(&table, "tr", "")?;
    for name in ["Reader", "Read", "Buffered", "Most buffered", ""] {
        page::append(&head, "th", name)?;
    }
    let counts = Rc::new(Counts {
        pulled: Cell::new(0),
        line,
        branches: [Branch::new(&table, "Fast")?, Branch::new(&table, "Slow")?],
    });
    counts.show();

    let cancelled = Rc::new(Cell::new(false));
    // The source keeps no queue of its own, so every chunk pulled is in a branch.
    let (fast, slow) = ReadableStream::builder(Numbers {
        counts: counts.clone(),
        cancelled: cancelled.clone(),
    })
    .strategy(CountQueuingStrategy::new(0))
    .spawn(spawn_local)
    .tee()
    .backpressure_mode(mode)
    .strategy(CountQueuingStrategy::new(mark))
    .spawn(spawn_local);
    let (fast, slow) = (fast.get_reader(), slow.get_reader());
    let reading = async {
        futures::join!(
            drain(&fast, &counts, 0, FAST_MILLISECONDS),
            drain(&slow, &counts, 1, SLOW_MILLISECONDS),
        )
    };
    match abort_signal(&signal)?.with_abort(reading).await {
        Ok((fast, slow)) => fast.and(slow),
        Err(reason) => {
            // The source is cancelled once both branches are.
            let (first, second) =
                futures::join!(fast.cancel(Some(reason.clone())), slow.cancel(Some(reason)));
            first.and(second).map_err(js_value)?;
            let source = if cancelled.get() {
                "The source was cancelled"
            } else {
                "The source had already closed"
            };
            counts.line.set_text_content(Some(&format!(
                "{source}. The buffered chunks shown below are discarded."
            )));
            Err(signal.reason())
        }
    }
}
