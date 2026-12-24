//! How a pipe and a tee end: what each side hears when the other closes, fails or goes away.

mod support;

use std::sync::Arc;
use support::{run, spawn, timeout};
use tokio::{sync::Notify, task::yield_now};
use whatwg_streams::{
    AbortController, ReadableStream, StreamPipeOptions, StreamResult, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

mod pipe {
    use super::*;

    #[test]
    fn signal_during_final_close_is_ignored() {
        #[derive(Clone, Default)]
        struct SlowClose {
            started: Arc<Notify>,
            finish: Arc<Notify>,
        }
        impl WritableSink<u32> for SlowClose {
            async fn write(
                &mut self,
                _chunk: u32,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Ok(())
            }

            async fn close(self) -> StreamResult<()> {
                self.started.notify_one();
                self.finish.notified().await;
                Ok(())
            }
        }

        run(|| async {
            let sink = SlowClose::default();
            let source = ReadableStream::from_vec(vec![1u32]).spawn(spawn);
            let dest = WritableStream::builder(sink.clone()).spawn(spawn);
            let controller = AbortController::new();
            let options = StreamPipeOptions {
                signal: Some(controller.signal()),
                ..Default::default()
            };
            let pipe = source.pipe_to(&dest, Some(options));
            let stop = async {
                sink.started.notified().await;
                controller.abort(Some("late".into()));
                settle().await;
                sink.finish.notify_one();
            };
            let (result, ()) = timeout(async { futures::join!(pipe, stop) }).await;
            assert_eq!(result, Ok(()));
        });
    }
}
