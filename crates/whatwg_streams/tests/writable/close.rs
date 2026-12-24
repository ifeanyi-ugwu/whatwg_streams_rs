// WPT: streams/writable-streams/close.any.js

use crate::helpers::{CollectSink, LifecycleSink};
use whatwg_streams::{
    CountQueuingStrategy, StreamResult, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

// "Closing a WritableStream calls close() on the underlying sink"
#[cfg(feature = "send")]
#[tokio::test]
async fn close_calls_sink_close() {
    let closed = std::sync::Arc::new(std::sync::Mutex::new(false));
    let sink = LifecycleSink {
        closed: closed.clone(),
        ..Default::default()
    };
    let stream = WritableStream::builder(sink).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    writer.close().await.unwrap();
    assert!(*closed.lock().unwrap());
}

// "Closing a WritableStream fulfills the writer's closed promise"
#[cfg(feature = "send")]
#[tokio::test]
async fn close_fulfills_writer_closed_promise() {
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    writer.close().await.unwrap();
    writer.closed().await.unwrap();
}

// "Writes before close() all land in the sink before close() is called"
#[cfg(feature = "send")]
#[tokio::test]
async fn close_drains_writes_first() {
    let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u32>::new()));
    let sink = CollectSink {
        collected: collected.clone(),
        closed: Default::default(),
        aborted: Default::default(),
    };
    let stream = WritableStream::builder(sink)
        .strategy(CountQueuingStrategy::new(10))
        .spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();

    writer.write(1u32).await.unwrap();
    writer.write(2u32).await.unwrap();
    writer.write(3u32).await.unwrap();
    writer.close().await.unwrap();

    assert_eq!(*collected.lock().unwrap(), vec![1, 2, 3]);
}

// "WritableStream: write() after close() returns an error"
#[cfg(feature = "send")]
#[tokio::test]
async fn write_after_close_errors() {
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    writer.close().await.unwrap();
    assert!(writer.write(99u32).await.is_err());
}

// "close() on an already-closed stream should reject"
// WPT close.any.js test 24
#[cfg(feature = "send")]
#[tokio::test]
async fn close_on_already_closed_stream_rejects() {
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    writer.close().await.unwrap();
    assert!(writer.close().await.is_err(), "second close() must reject");
}

// "close() on an errored stream should reject"
// WPT close.any.js test 23
#[cfg(feature = "send")]
#[tokio::test]
async fn close_on_errored_stream_rejects() {
    struct FailCloseSink;
    impl WritableSink<u32> for FailCloseSink {
        async fn write(
            &mut self,
            _c: u32,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
        async fn close(self) -> StreamResult<()> {
            Err("close failed".into())
        }
    }

    let stream = WritableStream::builder(FailCloseSink).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    // Drive stream into errored state via a failed close
    let _ = writer.close().await;
    // Any subsequent close must also reject
    assert!(
        writer.close().await.is_err(),
        "close() on errored stream must reject"
    );
}

// "a second close() while one is already in flight should reject"
// WPT close.any.js test 25
#[cfg(feature = "send")]
#[tokio::test]
async fn concurrent_close_calls_second_rejects() {
    use std::sync::Arc;
    let unblock = Arc::new(tokio::sync::Notify::new());
    let unblock2 = unblock.clone();

    struct SlowCloseSink {
        unblock: Arc<tokio::sync::Notify>,
    }
    impl WritableSink<u32> for SlowCloseSink {
        async fn write(
            &mut self,
            _c: u32,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
        async fn close(self) -> StreamResult<()> {
            self.unblock.notified().await;
            Ok(())
        }
    }

    let stream = WritableStream::builder(SlowCloseSink { unblock: unblock2 }).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    let w = Arc::new(writer);
    let wc = w.clone();
    let close1 = tokio::spawn(async move { wc.close().await });
    tokio::task::yield_now().await;
    // Second close while first is still in flight
    let close2_result = w.close().await;
    // Second must reject
    assert!(
        close2_result.is_err(),
        "second concurrent close() must reject"
    );
    // Unblock and let first complete
    unblock.notify_one();
    close1.await.unwrap().unwrap();
}

// "when close is called on a WritableStream in writable state, ready should be fulfilled"
// WPT close.any.js test 7
#[cfg(feature = "send")]
#[tokio::test]
async fn ready_is_fulfilled_when_close_is_called() {
    use futures::FutureExt;
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    // ready() should be immediately fulfilled when no backpressure
    assert!(
        writer.ready().now_or_never().is_some(),
        "ready() must be immediately fulfilled in writable state"
    );
    writer.close().await.unwrap();
    // ready() should still be fulfilled (or stream is now closed — not pending)
    let ready_result = writer.ready().now_or_never();
    assert!(
        ready_result.is_some(),
        "ready() must not be Pending after close()"
    );
}

// "close() should not reject until no sink methods are in flight"
// WPT close.any.js test 18 (structural: verifies close waits for pending writes)
// Already covered by close_drains_writes_first — confirmed.

// "the abort() promise during a pending close() should resolve"
// WPT close.any.js test 14
// The close has started, so its outcome decides: abort() waits for it, both resolve, and the
// stream ends up closed.
#[cfg(feature = "send")]
#[tokio::test]
async fn abort_during_pending_close_resolves() {
    use std::sync::Arc;
    let unblock = Arc::new(tokio::sync::Notify::new());
    let unblock2 = unblock.clone();

    struct SlowCloseSink {
        unblock: Arc<tokio::sync::Notify>,
    }
    impl WritableSink<u32> for SlowCloseSink {
        async fn write(
            &mut self,
            _c: u32,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
        async fn close(self) -> StreamResult<()> {
            self.unblock.notified().await;
            Ok(())
        }
    }

    let stream = WritableStream::builder(SlowCloseSink { unblock: unblock2 }).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    let w = Arc::new(writer);

    // Start a slow close
    let wc = w.clone();
    let close_fut = tokio::spawn(async move { wc.close().await });
    tokio::task::yield_now().await;

    // Abort while close is pending
    let wa = w.clone();
    let abort_fut = tokio::spawn(async move { wa.abort(Some("abort during close".into())).await });
    tokio::task::yield_now().await;
    assert!(!abort_fut.is_finished(), "abort() must wait for the close");

    unblock.notify_one();
    close_fut.await.unwrap().expect("close() must resolve");
    abort_fut.await.unwrap().expect("abort() must resolve");
    w.closed().await.expect("the stream must end up closed");
}

// "ready promise should be initialized as fulfilled for a writer on a closed stream"
// WPT close.any.js test 19
#[cfg(feature = "send")]
#[tokio::test]
async fn ready_is_fulfilled_for_writer_on_closed_stream() {
    use futures::FutureExt;
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    writer.close().await.unwrap();
    // After close, ready() should resolve immediately (not pend)
    assert!(
        writer.ready().now_or_never().is_some(),
        "ready() must not be Pending after stream is closed"
    );
}

// WPT: close.any.js — "when sink calls error synchronously while closing, the stream should not
// become errored". A controller.error() raised from inside close() is discarded once the close
// succeeds: the stream ends up closed (close() and closed() both resolve), not errored.
// Expressible now that WritableStreamDefaultController is Clone — the sink captures it in start().
#[cfg(feature = "send")]
#[tokio::test]
async fn controller_error_during_close_is_discarded() {
    use std::sync::{Arc, Mutex};

    struct ErrorOnCloseSink {
        ctrl: Arc<Mutex<Option<WritableStreamDefaultController>>>,
    }
    impl WritableSink<u32> for ErrorOnCloseSink {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.ctrl.lock().unwrap() = Some(controller.clone());
            Ok(())
        }
        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
        async fn close(self) -> StreamResult<()> {
            if let Some(c) = self.ctrl.lock().unwrap().clone() {
                c.error("error me".into());
            }
            Ok(())
        }
    }

    let ctrl = Arc::new(Mutex::new(None));
    let stream =
        WritableStream::builder(ErrorOnCloseSink { ctrl: ctrl.clone() }).spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();

    writer.close().await.expect("close() must resolve");
    writer.closed().await.expect(
        "closed() must resolve — an error raised during close is discarded once close succeeds",
    );
}

// WPT: close.any.js — "when sink calls error asynchronously while sink close is in-flight, the
// stream should not become errored". A controller.error() raised while the sink's close() is still
// pending is discarded when that close later succeeds: the stream closes cleanly.
#[cfg(feature = "send")]
#[tokio::test]
async fn controller_error_during_inflight_close_is_discarded() {
    use std::sync::{Arc, Mutex};

    struct SlowCloseSink {
        ctrl: Arc<Mutex<Option<WritableStreamDefaultController>>>,
        close_started: Arc<tokio::sync::Notify>,
        resolve_close: Arc<tokio::sync::Notify>,
    }
    impl WritableSink<u32> for SlowCloseSink {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            *self.ctrl.lock().unwrap() = Some(controller.clone());
            Ok(())
        }
        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Ok(())
        }
        async fn close(self) -> StreamResult<()> {
            self.close_started.notify_one();
            self.resolve_close.notified().await;
            Ok(())
        }
    }

    let ctrl_slot = Arc::new(Mutex::new(None));
    let close_started = Arc::new(tokio::sync::Notify::new());
    let resolve_close = Arc::new(tokio::sync::Notify::new());
    let stream = WritableStream::builder(SlowCloseSink {
        ctrl: ctrl_slot.clone(),
        close_started: close_started.clone(),
        resolve_close: resolve_close.clone(),
    })
    .spawn(tokio::spawn);
    let (_locked, writer) = stream.get_writer().unwrap();
    let w = Arc::new(writer);

    let wc = w.clone();
    let close_fut = tokio::spawn(async move { wc.close().await });

    // The sink's close() is now in flight (blocked). Error the controller mid-close.
    close_started.notified().await;
    let ctrl = ctrl_slot.lock().unwrap().clone().unwrap();
    ctrl.error("error1".into());
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // Let the close complete: it wins, discarding the error.
    resolve_close.notify_one();
    close_fut.await.unwrap().expect("close() must resolve");
    w.closed()
        .await
        .expect("closed() must resolve — the mid-close error is discarded");
}
