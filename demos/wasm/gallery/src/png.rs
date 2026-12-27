//! The chunks of a PNG, read from and written to bytes: after an 8 byte signature, each chunk
//! is `length, type, data, CRC`.

use whatwg_streams::Bytes;
use whatwg_streams::local::{
    StreamError, StreamResult, TransformStreamDefaultController, Transformer,
};

pub const SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";

/// The most a chunk's length field may say, set by the PNG specification.
const MAX_LENGTH: usize = 0x7FFF_FFFF;

#[derive(Clone)]
pub struct Chunk {
    pub kind: [u8; 4],
    pub data: Bytes,
}

impl Chunk {
    pub fn name(&self) -> String {
        String::from_utf8_lossy(&self.kind).into_owned()
    }

    /// Width and height, from an `IHDR` chunk.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        match (&self.kind, self.data.first_chunk(), self.data.get(4..)) {
            (b"IHDR", Some(width), Some(rest)) => Some((
                u32::from_be_bytes(*width),
                u32::from_be_bytes(*rest.first_chunk()?),
            )),
            _ => None,
        }
    }
}

/// The bytes of one chunk.
pub fn encode(kind: [u8; 4], data: &[u8]) -> StreamResult<Bytes> {
    let length = u32::try_from(data.len()).map_err(StreamError::other)?;
    let mut bytes = Vec::with_capacity(data.len() + 12);
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(&kind);
    bytes.extend_from_slice(data);
    let crc = crc32fast::hash(&bytes[4..]);
    bytes.extend_from_slice(&crc.to_be_bytes());
    Ok(bytes.into())
}

/// Turns the bytes of a PNG into its chunks, each sent as soon as it has arrived whole.
///
/// The stream errors if the bytes do not start with the signature, a chunk fails its CRC or
/// claims more than the format allows, anything follows `IEND`, or the input ends before it.
#[derive(Default)]
pub struct ReadChunks {
    buffer: Vec<u8>,
    signed: bool,
    ended: bool,
}

impl ReadChunks {
    /// The next whole chunk of the buffer from `at`, and where the one after it starts.
    fn next(&mut self, at: usize) -> StreamResult<Option<(Chunk, usize)>> {
        let rest = &self.buffer[at..];
        if self.ended {
            return match rest {
                [] => Ok(None),
                _ => Err("there are bytes after the end of the PNG".into()),
            };
        }
        let Some((length, after)) = rest.split_first_chunk() else {
            return Ok(None);
        };
        let length = u32::from_be_bytes(*length) as usize;
        if length > MAX_LENGTH {
            return Err(format!("a chunk claims {length} bytes, more than a PNG allows").into());
        }
        // Type and data, which the CRC covers, then the CRC.
        let Some((covered, after)) = after.split_at_checked(length + 4) else {
            return Ok(None);
        };
        let (Some(crc), Some((kind, data))) = (after.first_chunk(), covered.split_first_chunk())
        else {
            return Ok(None);
        };
        let chunk = Chunk {
            kind: *kind,
            data: Bytes::copy_from_slice(data),
        };
        if crc32fast::hash(covered) != u32::from_be_bytes(*crc) {
            return Err(format!("the {} chunk is damaged", chunk.name()).into());
        }
        self.ended = chunk.kind == *b"IEND";
        Ok(Some((chunk, at + length + 12)))
    }
}

impl Transformer<Bytes, Chunk> for ReadChunks {
    async fn transform(
        &mut self,
        bytes: Bytes,
        controller: &mut TransformStreamDefaultController<Chunk>,
    ) -> StreamResult<()> {
        self.buffer.extend_from_slice(&bytes);
        let mut at = 0;
        if !self.signed {
            let Some(start) = self.buffer.first_chunk::<8>() else {
                return Ok(());
            };
            if *start != SIGNATURE {
                return Err("this is not a PNG".into());
            }
            self.signed = true;
            at = SIGNATURE.len();
        }
        while let Some((chunk, next)) = self.next(at)? {
            controller.enqueue(chunk)?;
            at = next;
        }
        self.buffer.drain(..at);
        Ok(())
    }

    async fn flush(
        &mut self,
        _controller: &mut TransformStreamDefaultController<Chunk>,
    ) -> StreamResult<()> {
        if self.ended {
            Ok(())
        } else {
            Err("the PNG is cut short".into())
        }
    }
}
