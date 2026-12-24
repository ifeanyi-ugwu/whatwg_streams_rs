// WPT: streams/writable-streams/
// https://github.com/web-platform-tests/wpt/tree/master/streams/writable-streams
mod abort;
mod async_write;
mod backpressure;
mod close;
mod general;
mod sink_trait; // futures::Sink<T> surface (Rust-specific, no WPT equivalent)
mod start; // WPT: streams/writable-streams/start.any.js
mod write; // WPT: streams/writable-streams/write.any.js // futures::AsyncWrite surface (Rust-specific, no WPT equivalent)
