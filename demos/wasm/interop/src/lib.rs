//! Converts between browser streams and the streams of [`whatwg_streams::local`].
//!
//! [`from_js`] brings a browser `ReadableStream` of bytes, such as a `fetch` body, into the crate.
//! [`into_js`] hands a crate stream back to the browser, for a `Response` or a service worker.
//! [`abort_signal`] carries a browser `AbortSignal` over, and [`ReadableStreamExt::through`]
//! chains transformers.
//!
//! JavaScript values pass through both directions unchanged: an error or a cancel reason that
//! crosses into the crate and back is the same object. [`stream_error`] and [`js_value`] do the
//! wrapping, for sources, sinks and transformers that call browser APIs.

use js_sys::{Promise, Uint8Array};
use std::{cell::RefCell, fmt, rc::Rc};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, future_to_promise, spawn_local};
use whatwg_streams::local::{
    AbortController, AbortSignal, ReadableByteSource, ReadableByteStreamController, ReadableStream,
    ReadableStreamBuilder, StreamError, StreamResult, StreamTypeMarker, TransformStream,
    Transformer,
};
use whatwg_streams::{ByteStream, Bytes};

/// A JavaScript value carried inside a [`StreamError`].
///
/// [`stream_error`] makes one. Get it back with `error.downcast_ref::<JsError>()`, or take the
/// value itself with [`js_value`].
#[derive(Debug, Clone)]
pub struct JsError(JsValue);

impl JsError {
    /// The JavaScript value that was wrapped.
    pub fn value(&self) -> &JsValue {
        &self.0
    }
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(error) = self.0.dyn_ref::<js_sys::Error>() {
            f.write_str(&String::from(error.to_string()))
        } else if let Some(text) = self.0.as_string() {
            f.write_str(&text)
        } else {
            write!(f, "{:?}", self.0)
        }
    }
}

impl std::error::Error for JsError {}

/// Wraps a JavaScript value, such as a rejection, as a [`StreamError`].
pub fn stream_error(value: JsValue) -> StreamError {
    StreamError::other(JsError(value))
}

/// The JavaScript value for a [`StreamError`].
///
/// An error made by [`stream_error`] gives back the value it wrapped. Any other error becomes a
/// new JavaScript `Error` with the same message.
pub fn js_value(error: StreamError) -> JsValue {
    match error.downcast_ref::<JsError>() {
        Some(wrapped) => wrapped.0.clone(),
        None => js_sys::Error::new(&error.to_string()).into(),
    }
}

/// The source behind [`from_js`]: reads a browser `ReadableStream` of bytes.
///
/// Cancelling the crate stream cancels the browser stream with the same reason. Dropping the
/// source before the browser stream has ended cancels it too, with no reason, so an abandoned
/// download stops.
pub struct JsByteSource {
    reader: web_sys::ReadableStreamDefaultReader,
    ended: bool,
}

impl ReadableByteSource for JsByteSource {
    async fn pull(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        loop {
            let result = match JsFuture::from(self.reader.read()).await {
                Ok(result) => result.unchecked_into::<web_sys::ReadableStreamReadResult>(),
                Err(error) => {
                    self.ended = true;
                    return Err(stream_error(error));
                }
            };
            if result.get_done().unwrap_or(false) {
                self.ended = true;
                return controller.close();
            }
            let chunk: Uint8Array = result.get_value().dyn_into().map_err(|_| {
                StreamError::from("the browser stream held a chunk that is not a Uint8Array")
            })?;
            // A byte stream refuses an empty chunk, and a browser stream may hold one.
            if chunk.length() > 0 {
                return controller.enqueue(chunk.to_vec());
            }
        }
    }

    async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
        self.ended = true;
        let reason = reason.map_or(JsValue::UNDEFINED, js_value);
        JsFuture::from(self.reader.cancel_with_reason(&reason))
            .await
            .map(drop)
            .map_err(stream_error)
    }
}

impl Drop for JsByteSource {
    fn drop(&mut self) {
        if !self.ended {
            // The promise is awaited so that a rejection is not reported as unhandled.
            let cancel = JsFuture::from(self.reader.cancel());
            spawn_local(async move {
                let _ = cancel.await;
            });
        }
    }
}

/// Turns a browser `ReadableStream` of `Uint8Array` chunks, such as a `fetch` body, into a byte
/// stream of this crate.
///
/// The builder is returned unspawned, so the caller picks the queuing strategy. Every chunk is
/// copied once, from JavaScript memory into wasm memory. A chunk of any other type errors the
/// stream.
///
/// The browser stream is locked at once. Dropping the builder unspawned cancels it, and it stays
/// locked.
///
/// # Errors
///
/// Fails if the browser stream is already locked to a reader.
///
/// # Examples
///
/// ```no_run
/// use wasm_bindgen_futures::spawn_local;
/// use whatwg_streams::local::StreamResult;
/// use whatwg_streams_web::from_js;
///
/// async fn length(body: web_sys::ReadableStream) -> StreamResult<usize> {
///     let stream = from_js(body)?.spawn(spawn_local);
///     let reader = stream.get_reader();
///     let mut length = 0;
///     while let Some(chunk) = reader.read().await? {
///         length += chunk.len();
///     }
///     Ok(length)
/// }
/// ```
pub fn from_js(
    stream: web_sys::ReadableStream,
) -> StreamResult<ReadableStreamBuilder<Bytes, JsByteSource, ByteStream>> {
    if stream.locked() {
        return Err("the browser stream is locked to another reader".into());
    }
    let reader = stream.get_reader().unchecked_into();
    Ok(ReadableStream::builder_bytes(JsByteSource {
        reader,
        ended: false,
    }))
}

/// Turns a crate stream of bytes into a browser `ReadableStream` of `Uint8Array` chunks.
///
/// The browser stream has a high-water mark of 0, so it reads from the crate stream only when its
/// consumer asks and queues nothing of its own. It learns of the end or of an error from such a
/// read, so the `closed` promise of its reader does not settle before the consumer reads that far.
/// Cancelling it cancels the crate stream with the same reason. An error of the crate stream
/// reaches a reader of the browser stream as [`js_value`] gives it. A `Response` built on the
/// stream may replace it: in Chrome its `blob()` rejects with "Failed to fetch".
///
/// It is a default stream: a BYOB reader cannot be taken on it, also when `stream` is a byte
/// stream.
///
/// Cancel it or read it to the end to release the crate stream. An abandoned one is released only
/// when the browser collects it, which may be late, and not while a read is waiting on the source.
///
/// # Errors
///
/// Fails if the browser refuses to construct the `ReadableStream`.
pub fn into_js<K: StreamTypeMarker>(
    stream: ReadableStream<Bytes, K>,
) -> Result<web_sys::ReadableStream, JsValue> {
    // `None` once the stream has ended or been cancelled.
    let reader = Rc::new(RefCell::new(Some(stream.get_reader())));
    let pulled = Rc::clone(&reader);
    let pull = Closure::<dyn FnMut(web_sys::ReadableStreamDefaultController) -> Promise>::new(
        move |controller: web_sys::ReadableStreamDefaultController| {
            let read = pulled.borrow().as_ref().map(|reader| reader.read());
            let pulled = Rc::clone(&pulled);
            future_to_promise(async move {
                let Some(read) = read else {
                    return Ok(JsValue::UNDEFINED);
                };
                match read.await {
                    Ok(Some(chunk)) => {
                        controller.enqueue_with_chunk(&Uint8Array::from(&chunk[..]))?
                    }
                    Ok(None) => {
                        // A cancel that came first has taken the reader and closed the stream.
                        if pulled.borrow_mut().take().is_some() {
                            controller.close()?;
                        }
                    }
                    Err(error) => {
                        pulled.borrow_mut().take();
                        return Err(js_value(error));
                    }
                }
                Ok(JsValue::UNDEFINED)
            })
        },
    );
    let cancel = Closure::<dyn FnMut(JsValue) -> Promise>::new(move |reason: JsValue| {
        let cancelled = reader
            .borrow_mut()
            .take()
            .map(|reader| reader.cancel(Some(stream_error(reason))));
        future_to_promise(async move {
            if let Some(cancelled) = cancelled {
                cancelled.await.map_err(js_value)?;
            }
            Ok(JsValue::UNDEFINED)
        })
    });

    let source = web_sys::UnderlyingSource::new();
    source.set_pull(pull.into_js_value().unchecked_ref());
    source.set_cancel(cancel.into_js_value().unchecked_ref());
    let strategy = web_sys::QueuingStrategy::new();
    strategy.set_high_water_mark(0.0);
    web_sys::ReadableStream::new_with_underlying_source_and_strategy(
        source.unchecked_ref(),
        &strategy,
    )
}

/// An [`AbortSignal`] that fires when the browser's `signal` does, with the same reason.
///
/// Pass the browser signal to `fetch` and the returned one to
/// [`StreamPipeOptions::signal`](whatwg_streams::local::StreamPipeOptions::signal), and one button
/// stops both. A `signal` that has already fired gives a signal that has fired.
///
/// Each call adds a listener that stays until `signal` fires, so make one signal per run and not
/// one per chunk.
///
/// # Errors
///
/// Fails if the browser refuses the listener.
pub fn abort_signal(signal: &web_sys::AbortSignal) -> Result<AbortSignal, JsValue> {
    let controller = AbortController::new();
    let ours = controller.signal();
    if signal.aborted() {
        controller.abort(Some(stream_error(signal.reason())));
        return Ok(ours);
    }
    let theirs = signal.clone();
    let on_abort =
        Closure::once_into_js(move || controller.abort(Some(stream_error(theirs.reason()))));
    signal.add_event_listener_with_callback("abort", on_abort.unchecked_ref())?;
    Ok(ours)
}

/// Chains transformers on a stream that lives on the browser's event loop.
pub trait ReadableStreamExt<T: 'static> {
    /// Pipes the stream through `transformer` and returns the transform's readable side.
    ///
    /// Both the transform and the pipe run under `spawn_local`, with the default strategies and
    /// pipe options. Use [`ReadableStream::pipe_through`] to choose either. Errors and cancels
    /// travel along the chain as they do there.
    fn through<O: 'static, X: Transformer<T, O> + 'static>(
        self,
        transformer: X,
    ) -> ReadableStream<O>;
}

impl<T: 'static, K: StreamTypeMarker> ReadableStreamExt<T> for ReadableStream<T, K> {
    fn through<O: 'static, X: Transformer<T, O> + 'static>(
        self,
        transformer: X,
    ) -> ReadableStream<O> {
        let transform = TransformStream::builder(transformer).spawn(spawn_local);
        self.pipe_through(transform, None).spawn(spawn_local)
    }
}
