//! Every demo of the gallery. Each demo module exports one function,
//! `(output, signal) -> Result<(), JsValue>`, which `www/shell.js` runs.

mod append_child;
mod fetch_progress;
mod grayscale_png;
mod page;
mod png;
mod png_transform_stream;
mod queue_gauge;
mod service_worker;
mod simple_pump;
mod simple_random_stream;
mod simple_tee_example;
mod simple_writer;
mod streaming_element;
mod streaming_element_backpressure;
mod strings_transform_stream;
mod tee_modes;
mod text;

use wasm_bindgen::prelude::*;

/// Panics on purpose, for the browser test to see what the page says.
#[wasm_bindgen]
#[allow(clippy::panic)]
pub fn crash() {
    panic!("a panic asked for");
}

/// A panic aborts the call that was running without unwinding it, so a run waiting on that work
/// never settles. The page is told here. A panic in the service worker reaches only the worker's
/// console.
#[wasm_bindgen(start)]
fn report_panics() {
    std::panic::set_hook(Box::new(|info| {
        let message = JsValue::from_str(&info.to_string());
        web_sys::console::error_1(&message);
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&message);
        if let (Some(window), Ok(event)) = (
            web_sys::window(),
            web_sys::CustomEvent::new_with_event_init_dict("gallery-panic", &init),
        ) {
            let _ = window.dispatch_event(&event);
        }
    }));
}
