//! Transform streams whose transformer is stuck in a call.

mod support;

use std::sync::{Arc, Mutex};
use support::{run, spawn, timeout};
use tokio::task::yield_now;
use whatwg_streams::{
    CountQueuingStrategy, ReadableStream, StreamResult, TransformStream,
    TransformStreamDefaultController, Transformer, WritableSink, WritableStream,
    WritableStreamDefaultController,
};

type Controller = TransformStreamDefaultController<u32>;

/// Lets every task that can make progress do so, on the single thread `run` provides.
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

/// `StreamError::Other` compares by identity, so an error made from a string is told by its text.
fn message<T: std::fmt::Debug>(result: StreamResult<T>) -> String {
    result.expect_err("expected an error").to_string()
}

mod stuck_call {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Call {
        Start,
        Transform,
    }

    /// What happened to the transformer, in order.
    type Events = Arc<Mutex<Vec<String>>>;

    /// Records the end of the call it was created in.
    struct InCall(Events);
    impl Drop for InCall {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("call dropped".into());
        }
    }

    /// Never returns from `stuck_in`.
    struct Stuck {
        stuck_in: Call,
        events: Events,
    }

    impl Stuck {
        async fn enter(&self, call: Call) {
            if call == self.stuck_in {
                let _in_call = InCall(self.events.clone());
                std::future::pending::<()>().await;
            }
        }
    }

    impl Transformer<u32, u32> for Stuck {
        async fn start(&mut self, _: &mut Controller) -> StreamResult<()> {
            self.enter(Call::Start).await;
            Ok(())
        }

        async fn transform(&mut self, _: u32, _: &mut Controller) -> StreamResult<()> {
            self.enter(Call::Transform).await;
            Ok(())
        }

        async fn cancel(&mut self, reason: Option<String>) -> StreamResult<()> {
            let event = format!("cancel({})", reason.unwrap_or_default());
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }

    fn stuck_in(call: Call) -> (TransformStream<u32, u32>, Events) {
        let events = Events::default();
        let stream = TransformStream::builder(Stuck {
            stuck_in: call,
            events: events.clone(),
        })
        .readable_strategy(CountQueuingStrategy::new(1))
        .spawn(spawn);
        (stream, events)
    }

    fn cancel_drops_the_call(call: Call) {
        run(move || async move {
            let (stream, events) = stuck_in(call);
            let (readable, writable) = stream.split();
            let (_locked, reader) = readable.get_reader().unwrap();
            let (_locked, writer) = writable.get_writer().unwrap();
            let write = writer.write(1);
            settle().await;

            let cancelled = timeout(reader.cancel(Some("enough".into()))).await;
            assert_eq!(cancelled, Ok(()));
            assert_eq!(*events.lock().unwrap(), ["call dropped", "cancel(enough)"]);
            assert_eq!(message(timeout(write).await), "enough");
            assert_eq!(message(timeout(writer.closed()).await), "enough");
        });
    }

    #[test]
    fn cancel_does_not_wait_for_a_stuck_transform() {
        cancel_drops_the_call(Call::Transform);
    }

    #[test]
    fn cancel_does_not_wait_for_a_stuck_start() {
        cancel_drops_the_call(Call::Start);
    }

    /// An `abort()` waits for the call, as in the spec, so a cancel that frees the call has to
    /// settle the abort too.
    #[test]
    fn cancel_releases_an_abort_that_waits_for_a_stuck_transform() {
        run(|| async {
            let (stream, events) = stuck_in(Call::Transform);
            let (readable, writable) = stream.split();
            let (_locked, reader) = readable.get_reader().unwrap();
            let (_locked, writer) = writable.get_writer().unwrap();
            let write = writer.write(1);
            settle().await;

            let mut abort = Box::pin(writer.abort(Some("stop".into())));
            assert!(futures::poll!(&mut abort).is_pending());
            settle().await;
            assert!(futures::poll!(&mut abort).is_pending());
            assert!(events.lock().unwrap().is_empty(), "abort() interrupted it");

            assert_eq!(timeout(reader.cancel(Some("enough".into()))).await, Ok(()));
            assert_eq!(timeout(abort).await, Ok(()));
            assert!(timeout(write).await.is_err());
            assert_eq!(*events.lock().unwrap(), ["call dropped", "cancel(enough)"]);
        });
    }

    /// The failure travels up a `pipe_through` as a cancel, past the stuck call, to the source.
    #[test]
    fn a_failed_destination_ends_a_pipeline_with_a_stuck_transform() {
        type Captured = Arc<Mutex<Option<WritableStreamDefaultController>>>;

        /// Hands out its controller, through which the test errors the stream.
        struct Fails(Captured);
        impl WritableSink<u32> for Fails {
            async fn start(
                &mut self,
                controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                *self.0.lock().unwrap() = Some(controller.clone());
                Ok(())
            }

            async fn write(
                &mut self,
                _: u32,
                _: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Ok(())
            }
        }
        run(|| async {
            let (transform, events) = stuck_in(Call::Transform);
            let (output, upstream) = ReadableStream::from_vec(vec![1, 2, 3])
                .spawn(spawn)
                .pipe_through(transform, None)
                .prepare();
            let upstream = spawn(upstream);
            let sink = Captured::default();
            let destination = WritableStream::builder(Fails(sink.clone())).spawn(spawn);

            let (piped, ()) = timeout(async {
                futures::join!(output.pipe_to(&destination, None), async {
                    settle().await;
                    let controller = sink.lock().unwrap().clone().expect("start() has run");
                    controller.error("disk full".into());
                })
            })
            .await;
            assert_eq!(message(piped), "disk full");
            assert_eq!(message(timeout(upstream).await.unwrap()), "disk full");
            assert_eq!(
                *events.lock().unwrap(),
                ["call dropped", "cancel(disk full)"]
            );
        });
    }
}
