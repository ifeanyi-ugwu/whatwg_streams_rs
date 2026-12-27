//! A service worker answers a request for a page with a stream: commits, read and parsed in the
//! worker, become table rows of HTML, which the browser shows in a frame as they arrive.

use crate::{
    append_child::{Commit, ParseCommit},
    page,
    text::{DecodeText, SplitLines},
};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{HtmlElement, HtmlIFrameElement, HtmlInputElement};
use whatwg_streams::Bytes;
use whatwg_streams::local::{
    ReadableSource, ReadableStream, ReadableStreamDefaultController, ReadableStreamDefaultReader,
    StreamError, StreamResult,
};
use whatwg_streams_web::{ReadableStreamExt, from_js, into_js, js_value, stream_error};

const HEAD: &str = "<!doctype html><meta charset=utf-8><link rel=stylesheet href=../style.css>\
    <table><tr><th>Hash<th>Date<th>Author<th>Subject</tr>";

/// How many rows the slow network lets through at a time, and how long each such group takes.
const GROUP: usize = 20;
const GROUP_MILLISECONDS: i32 = 100;

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;")
}

fn row(commit: &Commit) -> String {
    let cells = [&commit.hash, &commit.date, &commit.author, &commit.subject];
    let cells: String = cells
        .iter()
        .map(|cell| format!("<td>{}", escape(cell)))
        .collect();
    format!("<tr>{cells}</tr>")
}

/// How the page says that it is not whole. The status is that of a stream already begun, so it
/// cannot say it.
fn failure(reason: &str) -> String {
    format!("</table><p id=failed>{}</p>", escape(reason))
}

/// The page: its head, a row for each commit, and a last line saying how it ended.
struct CommitsPage {
    commits: ReadableStreamDefaultReader<Commit>,
    rows: usize,
    slow: bool,
}

impl ReadableSource<Bytes> for CommitsPage {
    async fn start(
        &mut self,
        controller: &mut ReadableStreamDefaultController<Bytes>,
    ) -> StreamResult<()> {
        controller.enqueue(Bytes::from_static(HEAD.as_bytes()))
    }

    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<Bytes>,
    ) -> StreamResult<()> {
        let last = match self.commits.read().await {
            Ok(Some(commit)) => {
                self.rows += 1;
                if self.slow && self.rows.is_multiple_of(GROUP) {
                    let waited = page::sleep(GROUP_MILLISECONDS).map_err(stream_error)?;
                    JsFuture::from(waited).await.map_err(stream_error)?;
                }
                return controller.enqueue(row(&commit).into());
            }
            Ok(None) => format!("</table><p id=end>{} commits</p>", self.rows),
            Err(error) => failure(&error.to_string()),
        };
        controller.enqueue(last.into())?;
        controller.close()
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.commits.cancel(reason).await
    }
}

/// The worker's answer for the page, made from its answer for the commits file.
#[wasm_bindgen]
pub fn commits_page(upstream: web_sys::Response, slow: bool) -> Result<web_sys::Response, JsValue> {
    let headers = web_sys::Headers::new()?;
    headers.set("content-type", "text/html; charset=utf-8")?;
    headers.set("cache-control", "no-store")?;
    let init = web_sys::ResponseInit::new();
    init.set_headers(&headers);

    if !upstream.ok() {
        let reason = format!("{}: HTTP {}", upstream.url(), upstream.status());
        let html = format!("{HEAD}{}", failure(&reason));
        return web_sys::Response::new_with_opt_str_and_init(Some(&html), &init);
    }
    let commits = from_js(page::body(&upstream)?)
        .map_err(js_value)?
        .spawn(spawn_local)
        .through(DecodeText::new()?)
        .through(SplitLines::default())
        .through(ParseCommit)
        .get_reader();
    let html = ReadableStream::builder(CommitsPage {
        commits,
        rows: 0,
        slow,
    })
    .spawn(spawn_local);
    web_sys::Response::new_with_opt_readable_stream_and_init(Some(&into_js(html)?), &init)
}

/// Registers `sw.js` beside the page, and resolves once it can answer.
async fn register() -> Result<(), JsValue> {
    let window = web_sys::window().ok_or_else(|| js_sys::Error::new("there is no window"))?;
    let navigator = window.navigator();
    // It is missing on a page served neither over HTTPS nor from this machine.
    if !js_sys::Reflect::has(&navigator, &"serviceWorker".into())? {
        return Err(js_sys::Error::new("this page cannot have a service worker").into());
    }
    let container = navigator.service_worker();
    let options = web_sys::RegistrationOptions::new();
    options.set_type("module");
    JsFuture::from(container.register_with_options("sw.js", &options))
        .await
        .map_err(|error| {
            let error = String::from(js_sys::Object::from(error).to_string());
            js_sys::Error::new(&format!(
                "the service worker did not register, which needs module workers: {error}"
            ))
        })?;
    JsFuture::from(container.ready()?).await?;
    Ok(())
}

#[wasm_bindgen]
pub async fn service_worker(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    let slow: HtmlInputElement = page::document()?
        .get_element_by_id("slow")
        .ok_or_else(|| js_sys::Error::new("the page has no slow network switch"))?
        .dyn_into()?;
    register().await?;
    if signal.aborted() {
        return Err(signal.reason());
    }

    let frame: HtmlIFrameElement = page::document()?.create_element("iframe")?.dyn_into()?;
    frame.set_title("Commits, streamed by the service worker");
    frame.set_src(if slow.checked() {
        "commits?slow"
    } else {
        "commits"
    });
    let mut listening = Ok(());
    let over = js_sys::Promise::new(&mut |resolve, _| {
        frame.set_onload(Some(&resolve));
        listening = signal.add_event_listener_with_callback("abort", &resolve);
    });
    listening?;
    output.append_child(&frame)?;
    JsFuture::from(over).await?;

    if signal.aborted() {
        // Keeps the rows that are shown, and closes the response.
        if let Some(window) = frame.content_window() {
            window.stop()?;
        }
        return Err(signal.reason());
    }
    let document = frame
        .content_document()
        .ok_or_else(|| js_sys::Error::new("the frame did not load"))?;
    if document.get_element_by_id("end").is_some() {
        return Ok(());
    }
    let reason = document
        .get_element_by_id("failed")
        .and_then(|failed| failed.text_content())
        .unwrap_or_else(|| "the response ended early".to_owned());
    Err(js_sys::Error::new(&reason).into())
}
