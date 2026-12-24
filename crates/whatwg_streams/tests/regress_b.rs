//! Byte streams: when the source is pulled, what a dropped read, request or handle leaves behind,
//! and how a stream closes, errors and cancels.

mod support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use support::{run, spawn};
use tokio::task::yield_now;
use whatwg_streams::{
    CountQueuingStrategy, ReadableSource, ReadableStream, ReadableStreamDefaultController,
    StreamResult,
};

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

mod demand {
    use super::*;

    #[test]
    fn hwm_above_isize_max_still_prefills() {
        struct One(Arc<AtomicUsize>);
        impl ReadableSource<u32> for One {
            async fn pull(
                &mut self,
                controller: &mut ReadableStreamDefaultController<u32>,
            ) -> StreamResult<()> {
                self.0.fetch_add(1, SeqCst);
                assert_eq!(controller.desired_size(), Some(isize::MAX));
                Ok(())
            }
        }

        run(|| async {
            let pulls = Arc::new(AtomicUsize::new(0));
            let _stream = ReadableStream::builder(One(pulls.clone()))
                .strategy(CountQueuingStrategy::new(usize::MAX))
                .spawn(spawn);
            settle().await;
            assert_eq!(pulls.load(SeqCst), 1);
        });
    }
}
