//! Wrapping the two halves of a TCP socket as a stream source and a stream sink.
//!
//! The read half is a byte `ReadableStream`, read through a BYOB reader that fills a caller
//! buffer. The write half is a `WritableStream` sink. A message written to the sink is echoed
//! by the server and read back through the source: the two halves a relay is built from.
//!
//! The echo server is in the same program, on a free port.
//!
//! Run with: `cargo run --example tcp_relay`

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{
    TcpListener, TcpStream,
    tcp::{OwnedReadHalf, OwnedWriteHalf},
};
use whatwg_streams::{
    ReadableByteSource, ReadableByteStreamController, ReadableStream, StreamResult, WritableSink,
    WritableStream, WritableStreamDefaultController,
};

/// Byte source over the read half of a socket.
pub struct TcpSource {
    socket: OwnedReadHalf,
}

impl ReadableByteSource for TcpSource {
    async fn pull(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        let mut buf = vec![0u8; 8192];
        let n = self.socket.read(&mut buf).await?;
        if n == 0 {
            controller.close()?;
        } else {
            buf.truncate(n);
            controller.enqueue(buf)?;
        }
        Ok(())
    }
}

/// Sink that writes each chunk to a TCP socket.
pub struct TcpSink {
    socket: OwnedWriteHalf,
}

impl WritableSink<Vec<u8>> for TcpSink {
    async fn write(
        &mut self,
        chunk: Vec<u8>,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.socket.write_all(&chunk).await?;
        Ok(())
    }

    async fn close(mut self) -> StreamResult<()> {
        self.socket.shutdown().await?;
        Ok(())
    }
}

/// Sends one connection's bytes back to it.
async fn echo(listener: TcpListener) -> std::io::Result<()> {
    let (mut socket, _) = listener.accept().await?;
    let (mut read, mut write) = socket.split();
    tokio::io::copy(&mut read, &mut write).await?;
    Ok(())
}

#[tokio::main]
async fn main() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a free port");
    let address = listener.local_addr().expect("the bound address");
    tokio::spawn(echo(listener));

    let socket = TcpStream::connect(address).await.expect("connect");
    let (read, write) = socket.into_split();
    let source = ReadableStream::builder_bytes(TcpSource { socket: read }).spawn(tokio::spawn);
    let reader = source.get_byob_reader();
    let sink = WritableStream::builder(TcpSink { socket: write }).spawn(tokio::spawn);
    let writer = sink.get_writer();

    let message = b"hello relay!".to_vec();
    println!("sending: {}", String::from_utf8_lossy(&message));
    writer.write(message).await.expect("write to sink");

    let mut buf = vec![0u8; 64];
    let n = reader.read(&mut buf).await.expect("read from source");
    println!("received: {}", String::from_utf8_lossy(&buf[..n]));

    writer.close().await.expect("close sink");
}
