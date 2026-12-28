//! A bidirectional WebSocket proxy built from byte streams.
//!
//! Everything runs locally, on free ports, so the demo is self-contained:
//!   - an echo server (the upstream),
//!   - a proxy that forwards binary frames client <-> upstream,
//!   - a built-in test client that connects to the proxy, sends a payload, and reads the
//!     echoed reply back.
//!
//! Each WebSocket half is wrapped in the streams API: the receive half becomes a byte
//! `ReadableStream` (read via a BYOB reader), the send half a `WritableStream` sink. Each
//! accepted client spawns two forwarding tasks, one per direction.
//!
//! The proxy forwards bytes and not messages: a frame over 4096 bytes, the size of its read
//! buffer, leaves as several frames.
//!
//! Run with: `cargo run --example websocket_proxy`

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use std::fmt::Display;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::sleep;
use tokio_tungstenite::{accept_async, connect_async, tungstenite::protocol::Message};
use whatwg_streams::{
    ReadableByteSource, ReadableByteStreamController, ReadableStream, StreamResult, WritableSink,
    WritableStream, WritableStreamDefaultController,
};

/// BYOB source over the receive half of a WebSocket, yielding binary frame bytes.
pub struct WebSocketByobSource<S> {
    ws_stream: S,
}

impl<S> WebSocketByobSource<S> {
    pub fn new(ws_stream: S) -> Self {
        Self { ws_stream }
    }
}

impl<S> ReadableByteSource for WebSocketByobSource<S>
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send
        + 'static,
{
    async fn pull(&mut self, controller: &mut ReadableByteStreamController) -> StreamResult<()> {
        // A pull that enqueues nothing is not repeated for the read that is waiting, so frames without
        // bytes for the reader are skipped here.
        loop {
            match self.ws_stream.next().await {
                // The whole frame transfers into the queue; a BYOB consumer drains it
                // across reads.
                Some(Ok(Message::Binary(data))) if !data.is_empty() => {
                    let bytes: Vec<u8> = data.into();
                    return controller.enqueue(bytes);
                }
                Some(Ok(Message::Close(_))) | None => return controller.close(),
                // A peer hanging up without a close handshake is a normal end-of-stream here.
                Some(Err(e)) if e.to_string().contains("Connection reset without closing") => {
                    return controller.close();
                }
                Some(Err(e)) => return Err(format!("WebSocket read error: {e}").into()),
                // Text, ping, pong and empty binary frames.
                Some(Ok(_)) => {}
            }
        }
    }
}

/// Sink over the send half of a WebSocket, writing each chunk as a binary frame.
pub struct WebSocketSink<S> {
    ws_sink: S,
}

impl<S> WebSocketSink<S> {
    pub fn new(ws_sink: S) -> Self {
        Self { ws_sink }
    }
}

impl<S> WritableSink<Vec<u8>> for WebSocketSink<S>
where
    S: Sink<Message> + Unpin + Send + 'static,
    <S as Sink<Message>>::Error: Display,
{
    async fn write(
        &mut self,
        chunk: Vec<u8>,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.ws_sink
            .send(Message::Binary(chunk.into()))
            .await
            .map_err(|e| format!("WebSocket send error: {e}"))?;
        Ok(())
    }

    async fn close(mut self) -> StreamResult<()> {
        let _ = self.ws_sink.send(Message::Close(None)).await;
        Ok(())
    }
}

/// Accepts proxy clients; each spawns two forwarding tasks (client->upstream, upstream->client).
pub async fn start_proxy(
    upstream: SocketAddr,
) -> Result<SocketAddr, Box<dyn std::error::Error + Send + Sync>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    println!("proxy listening on ws://{address}");

    tokio::spawn(async move {
        while let Ok((tcp, _peer)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(client_ws) = accept_async(tcp).await else {
                    return;
                };
                let Ok((upstream_ws, _)) = connect_async(format!("ws://{upstream}")).await else {
                    eprintln!("proxy: upstream connect failed");
                    return;
                };

                let (client_sink, client_stream) = client_ws.split();
                let (upstream_sink, upstream_stream) = upstream_ws.split();

                // client -> upstream
                let c2u_read =
                    ReadableStream::builder_bytes(WebSocketByobSource::new(client_stream))
                        .spawn(tokio::spawn);
                let client_reader = c2u_read.get_byob_reader();
                let u_write =
                    WritableStream::builder(WebSocketSink::new(upstream_sink)).spawn(tokio::spawn);
                let upstream_writer = u_write.get_writer();

                // upstream -> client
                let u2c_read =
                    ReadableStream::builder_bytes(WebSocketByobSource::new(upstream_stream))
                        .spawn(tokio::spawn);
                let upstream_reader = u2c_read.get_byob_reader();
                let c_write =
                    WritableStream::builder(WebSocketSink::new(client_sink)).spawn(tokio::spawn);
                let client_writer = c_write.get_writer();

                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    while let Ok(n) = client_reader.read(&mut buf).await {
                        if n == 0 || upstream_writer.write(buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                    let _ = upstream_writer.close().await;
                });
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    while let Ok(n) = upstream_reader.read(&mut buf).await {
                        if n == 0 || client_writer.write(buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                    let _ = client_writer.close().await;
                });
            });
        }
    });

    Ok(address)
}

/// Local echo server: sends every binary/text frame straight back.
pub async fn start_echo_server() -> Result<SocketAddr, Box<dyn std::error::Error + Send + Sync>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    println!("echo server listening on ws://{address}");

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(ws) = accept_async(tcp).await else {
                    return;
                };
                let (mut sink, mut stream) = ws.split();
                while let Some(Ok(msg)) = stream.next().await {
                    if (msg.is_binary() || msg.is_text()) && sink.send(msg).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    Ok(address)
}

/// Connects to the proxy, sends a binary payload, and waits for the echoed reply.
async fn run_test_client(proxy: SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
    let (mut ws, _) = connect_async(format!("ws://{proxy}")).await?;
    println!("client connected to proxy");

    let payload = b"Hello from client through proxy".to_vec();
    ws.send(Message::Binary(payload.clone().into())).await?;
    println!("client sent {} bytes", payload.len());

    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Binary(data) => {
                let matched = data == payload;
                println!(
                    "client received {} bytes (echo match: {matched})",
                    data.len()
                );
                break;
            }
            Message::Close(_) => break,
            _ => {} // keep waiting for the binary echo
        }
    }

    let _ = ws.close(None).await;
    Ok(())
}

#[tokio::main]
async fn main() {
    let upstream = start_echo_server().await.expect("start echo server");
    let proxy = start_proxy(upstream).await.expect("start proxy");

    run_test_client(proxy).await.expect("test client");

    sleep(Duration::from_millis(200)).await; // let background tasks drain
    println!("done.");
}
