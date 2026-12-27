//! A PNG is turned to grayscale: bytes to chunks, chunks to a gray PNG's bytes, a row of pixels
//! at a time. The whole image is never decoded at once.

use crate::{
    page,
    png::{self, Chunk, ReadChunks},
};
use flate2::{Compression, write::ZlibDecoder, write::ZlibEncoder};
use std::io::Write;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;
use whatwg_streams::Bytes;
use whatwg_streams::local::{StreamResult, TransformStreamDefaultController, Transformer};
use whatwg_streams_web::{ReadableStreamExt, from_js, js_value};

/// The most pixels a picture may have. A small file can hold a huge one, and its rows are written
/// without yielding, so neither a click nor a repaint gets in between.
const MAX_PIXELS: u64 = 1 << 26;

/// How much compressed data is inflated before its rows are written out, which bounds what one
/// large `IDAT` chunk can take in memory.
const PIECE: usize = 1024;

/// The chunks, other than the image itself, that mean the same for the gray picture.
const KEPT: [&[u8; 4]; 6] = [b"cHRM", b"gAMA", b"iCCP", b"sBIT", b"sRGB", b"pHYs"];

/// The rows of a picture of 8 bit RGB or RGBA pixels on their way to gray.
struct Image {
    pixel: usize,
    /// The row being filled: its filter byte, then its pixels.
    row: Vec<u8>,
    filled: usize,
    /// The colours of the row above, which filters refer to.
    above: Vec<u8>,
    rows_left: u32,
    inflate: ZlibDecoder<Vec<u8>>,
    deflate: ZlibEncoder<Vec<u8>>,
}

impl Image {
    fn new(header: &Chunk) -> StreamResult<Self> {
        let (Some((width, height)), [8, colour, 0, 0, interlace]) = (
            header.dimensions(),
            header.data.get(8..).unwrap_or_default(),
        ) else {
            return Err("only 8 bits a channel is supported".into());
        };
        let pixel = match colour {
            2 => 3,
            6 => 4,
            _ => return Err("only RGB and RGBA pictures are supported".into()),
        };
        if *interlace != 0 {
            return Err("interlaced pictures are not supported".into());
        }
        let pixels = u64::from(width) * u64::from(height);
        if !(1..=MAX_PIXELS).contains(&pixels) {
            return Err(format!("a picture of {width} × {height} is not supported").into());
        }
        let stride = width as usize * pixel;
        Ok(Self {
            pixel,
            row: vec![0; stride + 1],
            filled: 0,
            above: vec![0; stride],
            rows_left: height,
            inflate: ZlibDecoder::new(Vec::new()),
            deflate: ZlibEncoder::new(Vec::new(), Compression::default()),
        })
    }

    /// Takes compressed bytes of the picture, and writes out every row they complete.
    fn take(&mut self, compressed: &[u8]) -> StreamResult<()> {
        for piece in compressed.chunks(PIECE) {
            self.inflate.write_all(piece)?;
            self.inflate.flush()?;
            let inflated = std::mem::take(self.inflate.get_mut());
            let mut inflated = &inflated[..];
            while !inflated.is_empty() {
                if self.rows_left == 0 {
                    return Err("the picture holds more rows than its header says".into());
                }
                let count = inflated.len().min(self.row.len() - self.filled);
                let (now, later) = inflated.split_at(count);
                self.row[self.filled..][..count].copy_from_slice(now);
                self.filled += count;
                inflated = later;
                if self.filled == self.row.len() {
                    self.finish_row()?;
                }
            }
        }
        Ok(())
    }

    /// Undoes the row's filter, and writes its gray version, unfiltered.
    fn finish_row(&mut self) -> StreamResult<()> {
        let (filter, colours) = self.row.split_at_mut(1);
        unfilter(filter[0], colours, &self.above, self.pixel)?;
        self.above.copy_from_slice(colours);
        for pixel in colours.chunks_exact_mut(self.pixel) {
            let sum: u16 = pixel[..3].iter().map(|&value| u16::from(value)).sum();
            pixel[..3].fill((sum / 3) as u8);
        }
        filter[0] = 0;
        self.deflate.write_all(&self.row)?;
        self.filled = 0;
        self.rows_left -= 1;
        Ok(())
    }

    /// The compressed bytes of the gray picture that are ready.
    fn ready(&mut self) -> Vec<u8> {
        std::mem::take(self.deflate.get_mut())
    }

    /// The last compressed bytes. Fails if rows are missing, or the compressed data has not ended.
    fn finish(mut self) -> StreamResult<Vec<u8>> {
        if self.rows_left != 0 || self.filled != 0 {
            return Err("the picture holds fewer rows than its header says".into());
        }
        // A decoder that has reached the end of its data takes no more.
        if self.inflate.write(&[0])? != 0 {
            return Err("the picture's data is cut short".into());
        }
        Ok(self.deflate.finish()?)
    }
}

fn unfilter(filter: u8, row: &mut [u8], above: &[u8], pixel: usize) -> StreamResult<()> {
    if filter > 4 {
        return Err(format!("there is no row filter {filter}").into());
    }
    for i in 0..row.len() {
        // Left, above, and above left, each 0 outside the picture.
        let a = i.checked_sub(pixel).map_or(0, |left| row[left]);
        let b = above[i];
        let c = i.checked_sub(pixel).map_or(0, |left| above[left]);
        row[i] = row[i].wrapping_add(match filter {
            1 => a,
            2 => b,
            3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
            4 => paeth(a, b, c),
            _ => 0,
        });
    }
    Ok(())
}

/// The neighbour closest to `a + b - c`, with ties going to `a`, then `b`.
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let guess = i16::from(a) + i16::from(b) - i16::from(c);
    let distance = |value: u8| (guess - i16::from(value)).abs();
    if distance(a) <= distance(b) && distance(a) <= distance(c) {
        a
    } else if distance(b) <= distance(c) {
        b
    } else {
        c
    }
}

/// Turns the chunks of a colour PNG into the bytes of a gray one.
#[derive(Default)]
struct Grayscale {
    image: Option<Image>,
}

impl Transformer<Chunk, Bytes> for Grayscale {
    async fn transform(
        &mut self,
        chunk: Chunk,
        controller: &mut TransformStreamDefaultController<Bytes>,
    ) -> StreamResult<()> {
        match (&chunk.kind, &mut self.image) {
            (b"IHDR", None) => {
                self.image = Some(Image::new(&chunk)?);
                controller.enqueue(Bytes::from_static(&png::SIGNATURE))?;
                controller.enqueue(png::encode(chunk.kind, &chunk.data)?)
            }
            (_, None) => Err("the PNG does not start with its header".into()),
            (b"IHDR", Some(_)) => Err("the PNG has two headers".into()),
            (b"IDAT", Some(image)) => {
                image.take(&chunk.data)?;
                let ready = image.ready();
                if ready.is_empty() {
                    return Ok(());
                }
                controller.enqueue(png::encode(*b"IDAT", &ready)?)
            }
            (b"IEND", Some(_)) => {
                let Some(image) = self.image.take() else {
                    return Ok(());
                };
                controller.enqueue(png::encode(*b"IDAT", &image.finish()?)?)?;
                controller.enqueue(png::encode(*b"IEND", &[])?)
            }
            (b"tRNS", Some(_)) => Err("a transparent colour is not supported".into()),
            (kind, Some(_)) if KEPT.contains(&kind) => {
                controller.enqueue(png::encode(chunk.kind, &chunk.data)?)
            }
            _ => Ok(()),
        }
    }
}

#[wasm_bindgen]
pub async fn grayscale_png(
    output: HtmlElement,
    signal: web_sys::AbortSignal,
) -> Result<(), JsValue> {
    const TORTOISE: &str = "../assets/tortoise.png";
    let original = page::image(TORTOISE, "Tortoise original", 150, 84)?;
    output.append_child(&original)?;

    let response = page::fetch(TORTOISE, &signal).await?;
    let gray = from_js(page::body(&response)?)
        .map_err(js_value)?
        .spawn(spawn_local)
        .through(ReadChunks::default())
        .through(Grayscale::default());
    let copy = page::image("", "Tortoise in gray", 150, 84)?;
    // Read here, not through a `Response`: Chrome's `blob()` answers any error of a stream with
    // "Failed to fetch", and the reason would be lost.
    let reader = gray.get_reader();
    let parts = js_sys::Array::new();
    while let Some(bytes) = reader.read().await.map_err(js_value)? {
        parts.push(&js_sys::Uint8Array::from(&bytes[..]));
    }
    let blob = web_sys::Blob::new_with_u8_array_sequence(&parts)?;
    page::show_picture(&output, copy, &blob).await
}
