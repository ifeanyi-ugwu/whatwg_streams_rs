//! Lifecycle of the default readable stream: what a controller call, a dropped future, a
//! dropped handle or a dead task leaves behind.

mod support;

use futures::poll;
use std::sync::Arc;
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    ReadableSource, ReadableStream, ReadableStreamDefaultController, StreamError, StreamResult,
};

type Controller = ReadableStreamDefaultController<u32>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

mod dead_task {
    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum Death {
        Panic,
        Aborted,
        NeverPolled,
    }

    struct Dying {
        panic: bool,
        go: Arc<Notify>,
    }

    impl ReadableSource<u32> for Dying {
        async fn pull(&mut self, _controller: &mut Controller) -> StreamResult<()> {
            self.go.notified().await;
            assert!(!self.panic, "expected by the test");
            Ok(())
        }
    }

    #[test]
    fn readable_waiters_get_task_dropped() {
        run(|| async {
            for death in [Death::Panic, Death::Aborted, Death::NeverPolled] {
                let go = Arc::new(Notify::new());
                let (stream, task) = ReadableStream::builder(Dying {
                    panic: matches!(death, Death::Panic),
                    go: go.clone(),
                })
                .prepare();
                let (_locked, reader) = stream.get_reader().unwrap();

                let mut closed = Box::pin(reader.closed());
                let mut ready = Box::pin(reader.ready());
                let mut read = Box::pin(reader.read());
                assert!(poll!(&mut closed).is_pending());
                assert!(poll!(&mut ready).is_pending());
                assert!(poll!(&mut read).is_pending());

                match death {
                    Death::NeverPolled => drop(task),
                    Death::Panic => {
                        let handle = spawn(task);
                        settle().await;
                        go.notify_one();
                        assert!(timeout(handle).await.unwrap_err().is_panic());
                    }
                    Death::Aborted => {
                        let handle = spawn(task);
                        settle().await;
                        handle.abort();
                    }
                }

                let dropped = StreamError::TaskDropped;
                assert_eq!(timeout(closed).await, Err(dropped.clone()), "{death:?}");
                assert_eq!(timeout(ready).await, Err(dropped.clone()), "{death:?}");
                assert_eq!(timeout(read).await, Err(dropped.clone()), "{death:?}");

                assert_eq!(timeout(reader.closed()).await, Err(dropped.clone()));
                assert_eq!(timeout(reader.ready()).await, Err(dropped.clone()));
                assert_eq!(timeout(reader.read()).await, Err(dropped.clone()));
                assert_eq!(timeout(reader.cancel(None)).await, Err(dropped));
            }
        });
    }

    #[test]
    fn a_closed_stream_stays_closed_after_its_task_ends() {
        run(|| async {
            let mut handle = None;
            let stream = ReadableStream::from_vec(Vec::<u32>::new())
                .spawn(|task| handle = Some(spawn(task)));
            let (_locked, reader) = stream.get_reader().unwrap();
            assert_eq!(timeout(reader.closed()).await, Ok(()));
            let handle = handle.unwrap();
            handle.abort();
            let _ = timeout(handle).await;
            assert_eq!(timeout(reader.closed()).await, Ok(()));
        });
    }
}
