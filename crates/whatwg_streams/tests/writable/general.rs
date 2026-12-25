// WPT: streams/writable-streams/general.any.js

use crate::helpers::LifecycleSink;
use futures::FutureExt;
use whatwg_streams::{StreamResult, WritableSink, WritableStream, WritableStreamDefaultController};

struct FailingStartSink;

impl WritableSink<u32> for FailingStartSink {
    async fn start(
        &mut self,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Err("start rejected".into())
    }

    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Ok(())
    }
}

struct FailingWriteSink;

impl WritableSink<u32> for FailingWriteSink {
    async fn write(
        &mut self,
        _chunk: u32,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        Err("sink write failed".into())
    }
}

// "WritableStream: if start() rejects, writes are rejected"
#[cfg(feature = "send")]
#[tokio::test]
async fn start_rejection_rejects_writes() {
    let stream = WritableStream::builder(FailingStartSink).spawn(tokio::spawn);
    let writer = stream.get_writer();
    assert!(writer.write(1u32).await.is_err());
}

// ── WPT gaps: writable-streams/general.any.js ────────────────────────────────

// "desiredSize initial value"
// writer.desired_size() must equal HWM (default 1) when the queue is empty.
#[cfg(feature = "send")]
#[tokio::test]
async fn desired_size_initial_value() {
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let writer = stream.get_writer();
    assert_eq!(
        writer.desired_size(),
        Some(1),
        "desiredSize must equal HWM=1 initially"
    );
}

// "desiredSize on a writer for a closed stream"
// After stream closes, desiredSize must be 0 (not null/None).
#[cfg(feature = "send")]
#[tokio::test]
async fn desired_size_is_zero_on_closed_stream() {
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let writer = stream.get_writer();
    writer.close().await.unwrap();
    assert_eq!(
        writer.desired_size(),
        Some(0),
        "desiredSize must be 0 (not None) after stream is closed"
    );
}

// "ws.getWriter() on a closing WritableStream"
// A close that has been requested does not stop release_lock() from giving back a stream
// that yields a new writer.
#[cfg(feature = "send")]
#[tokio::test]
async fn get_writer_on_closing_stream_succeeds() {
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let writer = stream.get_writer();
    let _ = writer.close().now_or_never();
    let writer = writer.release_lock().get_writer();
    writer.closed().await.unwrap();
}

// "ws.getWriter() on a closed WritableStream"
// After stream closes and lock is released, getWriter() must succeed.
#[cfg(feature = "send")]
#[tokio::test]
async fn get_writer_on_closed_stream_succeeds() {
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let writer = stream.get_writer();
    writer.close().await.unwrap();
    let writer = writer.release_lock().get_writer();
    assert_eq!(writer.closed().await, Ok(()));
}

// "desiredSize on a writer for an errored stream"
// Spec: an errored stream's desiredSize is null. The Rust mapping is None
// (closed → Some(0), errored → None — the two terminal states are distinguishable).
#[cfg(feature = "send")]
#[tokio::test]
async fn desired_size_is_none_on_errored_stream() {
    let stream = WritableStream::builder(FailingWriteSink).spawn(tokio::spawn);
    let writer = stream.get_writer();
    assert!(
        writer.write(1u32).await.is_err(),
        "the write should error the stream"
    );
    assert_eq!(
        writer.desired_size(),
        None,
        "desiredSize must be None (JS null) on an errored stream"
    );
}

// "ws.getWriter() on an aborted WritableStream"
// Acquiring a writer does not depend on the stream's state: an aborted stream still
// yields one, and its closed() reports the abort.
#[cfg(feature = "send")]
#[tokio::test]
async fn get_writer_on_aborted_stream_succeeds() {
    let stream = WritableStream::builder(LifecycleSink::default()).spawn(tokio::spawn);
    let writer = stream.get_writer();
    writer.abort(Some("boom".into())).await.unwrap();
    let writer = writer.release_lock().get_writer();
    let error = writer.closed().await.unwrap_err();
    assert_eq!(error.to_string(), "boom");
}

// "ws.getWriter() on an errored WritableStream"
// As in the aborted case, an errored stream still yields a writer.
#[cfg(feature = "send")]
#[tokio::test]
async fn get_writer_on_errored_stream_succeeds() {
    let stream = WritableStream::builder(FailingWriteSink).spawn(tokio::spawn);
    let writer = stream.get_writer();
    assert!(
        writer.write(1u32).await.is_err(),
        "the write should error the stream"
    );
    let writer = writer.release_lock().get_writer();
    let error = writer.closed().await.unwrap_err();
    assert_eq!(error.to_string(), "sink write failed");
}

// Skipped from general.any.js — untranslatable to the Rust API, not coverage gaps:
//
// - "desiredSize on a released writer", "closed and ready on a released writer",
//   "ready promise should fire before closed on releaseLock", "redundant
//   releaseLock() is no-op": all observe a writer *after* its lock is released.
//   release_lock(self) consumes the writer by move, so a released writer is
//   unrepresentable — the stale-writer state these tests probe cannot be reached.
// - "call underlying sink methods as methods", "methods should not have .apply()
//   or .call() called": assert JS `this`-binding on sink callbacks. Sinks are Rust
//   trait impls; there is no receiver-rebinding to test.
// - "Subclassing WritableStream should work": JS prototype-chain subclassing has no
//   Rust analogue (composition/generics replace it).
