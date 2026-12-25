use bytes::Bytes;

pub(crate) mod byte_source_trait;
mod byte_state;
pub(crate) mod error;
pub(crate) mod readable;
pub(crate) mod shared;
pub(crate) mod transform;
pub(crate) mod writable;

/// Measures the chunks of a stream, and says how much of them its queue should hold.
///
/// Under the `send` feature a strategy has to be `Send + Sync`. Whoever enqueues a chunk measures it, and
/// two threads can do that at the same time. State of its own goes in an atomic or a `Mutex`.
pub trait QueuingStrategy<T> {
    /// The size of a chunk. Called when the chunk is enqueued, and again if a read or a pipe that was
    /// given up puts it back.
    ///
    /// It may use the stream that the chunk is for, or another one.
    fn size(&self, chunk: &T) -> usize;
    /// The queued size at which the stream asks for no more. Read once, when the stream is built.
    fn high_water_mark(&self) -> usize;
}

/// Counts chunks: the size of each is 1.
#[derive(Debug, Clone)]
pub struct CountQueuingStrategy {
    high_water_mark: usize,
}

impl CountQueuingStrategy {
    /// `high_water_mark` is a number of chunks.
    pub const fn new(high_water_mark: usize) -> Self {
        Self { high_water_mark }
    }
}

impl<T> QueuingStrategy<T> for CountQueuingStrategy {
    fn size(&self, _chunk: &T) -> usize {
        1
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}

/// Counts bytes, for chunks that know their length.
///
/// A byte stream counts bytes already, and takes a mark through
/// [`high_water_mark`](crate::ReadableStreamBuilder::high_water_mark) instead.
#[derive(Debug, Clone)]
pub struct ByteLengthQueuingStrategy {
    high_water_mark: usize,
}

impl ByteLengthQueuingStrategy {
    /// `high_water_mark` is a number of bytes.
    pub const fn new(high_water_mark: usize) -> Self {
        Self { high_water_mark }
    }
}

impl QueuingStrategy<Bytes> for ByteLengthQueuingStrategy {
    fn size(&self, chunk: &Bytes) -> usize {
        chunk.len()
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}

impl QueuingStrategy<Vec<u8>> for ByteLengthQueuingStrategy {
    fn size(&self, chunk: &Vec<u8>) -> usize {
        chunk.len()
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}

impl QueuingStrategy<String> for ByteLengthQueuingStrategy {
    fn size(&self, chunk: &String) -> usize {
        chunk.len()
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}

impl QueuingStrategy<&[u8]> for ByteLengthQueuingStrategy {
    fn size(&self, chunk: &&[u8]) -> usize {
        chunk.len()
    }

    fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }
}
