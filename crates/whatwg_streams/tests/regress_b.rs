//! Byte streams: when the source is pulled, what a dropped read, request or handle leaves behind,
//! and how a stream closes, errors and cancels.

mod support;

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Wake, Waker},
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

mod waiters {
    use super::*;

    #[derive(Default)]
    struct CountWakes(AtomicUsize);

    impl Wake for CountWakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, SeqCst);
        }
    }

    /// How many references to its waker a future leaves behind when it is dropped unfinished.
    fn wakers_left_by(future: impl Future) -> usize {
        let waker = Arc::new(CountWakes::default());
        {
            let mut future = pin!(future);
            let task_waker = Waker::from(waker.clone());
            let mut cx = Context::from_waker(&task_waker);
            assert!(future.as_mut().poll(&mut cx).is_pending());
        }
        Arc::strong_count(&waker) - 1
    }

    #[test]
    fn dropped_waiters_leave_no_waker() {
        struct Idle;
        impl ReadableSource<u32> for Idle {}

        run(|| async {
            let stream = ReadableStream::builder(Idle).spawn(spawn);
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(wakers_left_by(reader.closed()), 0, "default closed()");
            assert_eq!(wakers_left_by(reader.ready()), 0, "default ready()");
        });
    }
}
