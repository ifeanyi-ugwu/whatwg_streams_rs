//! Streaming an HTTP response body through a `ReadableStream`.
//!
//! A raw `TcpStream` is wrapped as a byte-producing source: each `pull` reads up to
//! `buffer_size` bytes off the socket and enqueues them, closing when the server hangs up
//! (the request asks for `Connection: close`). The reader consumes the response in chunks
//! as they arrive off the wire, rather than buffering the whole body first.
//!
//! The server is in the same program, on a free port, and sends the body in pieces.
//!
//! Run with: `cargo run --example http_response`

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::sleep;
use whatwg_streams::{
    ReadableSource, ReadableStream, ReadableStreamDefaultController, StreamResult,
};

/// Reads an HTTP response body off a TCP socket, one buffer at a time.
pub struct HttpResponseSource {
    stream: TcpStream,
    buffer_size: usize,
}

impl HttpResponseSource {
    pub fn new(stream: TcpStream, buffer_size: usize) -> Self {
        Self {
            stream,
            buffer_size,
        }
    }
}

impl ReadableSource<Vec<u8>> for HttpResponseSource {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<Vec<u8>>,
    ) -> StreamResult<()> {
        let mut buf = vec![0u8; self.buffer_size];
        let n = self.stream.read(&mut buf).await?;
        if n == 0 {
            controller.close()?;
        } else {
            buf.truncate(n);
            controller.enqueue(buf)?;
        }
        Ok(())
    }
}

/// Answers one request with three lines, a moment apart, then hangs up.
async fn serve(listener: TcpListener) -> std::io::Result<()> {
    let (mut socket, _) = listener.accept().await?;
    // A request this small arrives in one read on a local socket.
    let mut request = [0; 1024];
    if socket.read(&mut request).await? == 0 {
        return Ok(());
    }
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
        .await?;
    for line in ["first\n", "second\n", "third\n"] {
        sleep(Duration::from_millis(100)).await;
        socket.write_all(line.as_bytes()).await?;
    }
    socket.shutdown().await
}

#[tokio::main]
async fn main() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a free port");
    let address = listener.local_addr().expect("the bound address");
    tokio::spawn(serve(listener));

    let mut stream = TcpStream::connect(address).await.expect("connect");
    let request = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    stream.write_all(request).await.expect("send request");

    let response =
        ReadableStream::builder(HttpResponseSource::new(stream, 1024)).spawn(tokio::spawn);
    let reader = response.get_reader();

    let mut total = 0;
    while let Some(chunk) = reader.read().await.expect("read should not error") {
        total += chunk.len();
        println!("received {} bytes", chunk.len());
    }
    println!("response complete: {total} bytes total");
}
