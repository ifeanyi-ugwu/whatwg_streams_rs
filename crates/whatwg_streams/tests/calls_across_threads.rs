//! A thread that finds a stream ended finds the call that ended it in place, whatever it does next.
//!
//! Each test makes that call on one thread. Another waits in a loop for its first visible effect, and then
//! acts and runs the stream's task, before the call has returned if it can.

use futures::{FutureExt, future::BoxFuture};
use std::{
    hint::spin_loop,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use whatwg_streams::{
    StreamError, StreamResult, WritableSink, WritableStream, WritableStreamDefaultController,
    WritableStreamDefaultWriter,
};

const ROUNDS: usize = 3_000;

type Log = Arc<Mutex<Vec<String>>>;

/// Polls the tasks for longer than any of them has something to do.
fn drive(tasks: &mut [BoxFuture<'static, ()>]) {
    for _ in 0..20 {
        for task in &mut *tasks {
            if poll(task).is_some() {
                *task = std::future::pending().boxed();
            }
        }
    }
}

fn poll<F: Future + Unpin>(future: &mut F) -> Option<F::Output> {
    future.now_or_never()
}

mod writable {
    use super::*;

    #[derive(Default)]
    struct Sink {
        log: Log,
        controller: Arc<OnceLock<WritableStreamDefaultController>>,
        /// Where a write waits for the stream to fail, and then fails too.
        writer: Arc<OnceLock<Arc<WritableStreamDefaultWriter<u32>>>>,
    }

    impl WritableSink<u32> for Sink {
        async fn start(
            &mut self,
            controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.controller.set(controller.clone()).unwrap();
            Ok(())
        }

        async fn write(
            &mut self,
            _chunk: u32,
            _controller: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            wait_for_failure(self.writer.get().unwrap());
            Err("write".into())
        }

        async fn close(self) -> StreamResult<()> {
            self.log.lock().unwrap().push("close".into());
            Ok(())
        }

        async fn abort(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            let reason = reason.unwrap().to_string();
            self.log.lock().unwrap().push(format!("abort: {reason}"));
            Ok(())
        }
    }

    fn wait_for_failure(writer: &WritableStreamDefaultWriter<u32>) {
        while writer.desired_size().is_some() {
            spin_loop();
        }
    }

    /// Fails a stream on another thread, which may already have a chunk to write, and runs `next` beside
    /// that. Returns what the sink was told and how the stream ended.
    fn fail_and(
        fail: fn(&WritableStreamDefaultWriter<u32>, &WritableStreamDefaultController),
        chunk: Option<u32>,
        next: fn(&WritableStreamDefaultWriter<u32>, &mut [BoxFuture<'static, ()>]),
    ) -> (Vec<String>, StreamResult<()>) {
        let sink = Sink::default();
        let (log, controller) = (sink.log.clone(), sink.controller.clone());
        let shared_writer = sink.writer.clone();
        let (stream, task) = WritableStream::builder(sink).prepare();
        let writer = Arc::new(stream.get_writer());
        let mut tasks = [task.boxed()];
        drive(&mut tasks);
        let _ = shared_writer.set(writer.clone());
        let controller = controller.get().unwrap();
        if let Some(chunk) = chunk {
            writer.enqueue(chunk).unwrap();
        }
        thread::scope(|scope| {
            scope.spawn(|| fail(&writer, controller));
            next(&writer, &mut tasks);
        });
        drive(&mut tasks);
        let closed = poll(&mut Box::pin(writer.closed())).expect("the stream has ended");
        let log = log.lock().unwrap().clone();
        (log, closed)
    }

    /// The abort and the failing write come in either order, but the first one decides both what the stream
    /// reports and whether the sink hears of the abort.
    #[test]
    fn a_sink_is_told_of_the_abort_that_its_stream_reports() {
        struct Broken(Log);

        impl WritableSink<u32> for Broken {
            async fn write(
                &mut self,
                _chunk: u32,
                _controller: &mut WritableStreamDefaultController,
            ) -> StreamResult<()> {
                Err("write".into())
            }

            async fn abort(&mut self, _reason: Option<StreamError>) -> StreamResult<()> {
                self.0.lock().unwrap().push("abort".into());
                Ok(())
            }
        }

        for round in 0..ROUNDS {
            let log = Log::default();
            let (stream, task) = WritableStream::builder(Broken(log.clone())).prepare();
            let writer = stream.get_writer();
            let mut tasks = [task.boxed()];
            drive(&mut tasks);
            writer.enqueue(1).unwrap();
            let aborting = AtomicBool::new(false);
            thread::scope(|scope| {
                scope.spawn(|| {
                    aborting.store(true, Ordering::Release);
                    drop(writer.abort(Some("stop".into())));
                });
                while !aborting.load(Ordering::Acquire) {
                    spin_loop();
                }
                for _ in 0..round % 60 {
                    spin_loop();
                }
                drive(&mut tasks);
            });
            drive(&mut tasks);
            let closed = poll(&mut Box::pin(writer.closed())).expect("the stream has ended");
            let aborted = closed.unwrap_err().to_string() == "stop";
            assert_eq!(!log.lock().unwrap().is_empty(), aborted, "round {round}");
        }
    }

    fn close(writer: &WritableStreamDefaultWriter<u32>, tasks: &mut [BoxFuture<'static, ()>]) {
        wait_for_failure(writer);
        drop(writer.close());
        drive(tasks);
    }

    #[test]
    fn a_close_does_not_overtake_the_abort_before_it() {
        for round in 0..ROUNDS {
            let ended = fail_and(
                |writer, _| drop(writer.abort(Some("stop".into()))),
                None,
                close,
            );
            assert_eq!(ended.0, ["abort: stop"], "round {round}");
            assert_eq!(ended.1.unwrap_err().to_string(), "stop", "round {round}");
        }
    }

    #[test]
    fn a_close_does_not_overtake_the_error_before_it() {
        for round in 0..ROUNDS {
            let ended = fail_and(
                |_, controller| controller.error("broken".into()),
                None,
                close,
            );
            assert!(ended.0.is_empty(), "round {round}: {:?}", ended.0);
            assert_eq!(ended.1.unwrap_err().to_string(), "broken", "round {round}");
        }
    }

    #[test]
    fn a_sink_that_fails_after_an_abort_is_told_of_it() {
        for round in 0..ROUNDS {
            let ended = fail_and(
                |writer, _| drop(writer.abort(Some("stop".into()))),
                Some(1),
                |_, tasks| drive(tasks),
            );
            assert_eq!(ended.0, ["abort: stop"], "round {round}");
            assert_eq!(ended.1.unwrap_err().to_string(), "stop", "round {round}");
        }
    }

    /// The wait looks for the release first and for the end after that, and both can come in between.
    #[test]
    fn a_wait_does_not_take_an_end_for_the_release_before_it() {
        for round in 0..ROUNDS {
            let (stream, task) = WritableStream::builder(Sink::default()).prepare();
            let writer = stream.get_writer();
            let mut tasks = [task.boxed()];
            drive(&mut tasks);
            let mut closed = Box::pin(writer.closed());
            thread::scope(|scope| {
                scope.spawn(move || {
                    let stream = writer.release_lock();
                    drop(stream.abort(Some("stop".into())));
                    drive(&mut tasks);
                });
                let closed = loop {
                    if let Some(closed) = poll(&mut closed) {
                        break closed;
                    }
                };
                assert_eq!(closed, Err(StreamError::WriterReleased), "round {round}");
            });
        }
    }
}

mod readable {
    use super::*;
    use std::sync::mpsc;
    use whatwg_streams::{
        BytesMut, ReadableByteSource, ReadableByteStreamController, ReadableSource, ReadableStream,
        ReadableStreamBYOBReader, ReadableStreamDefaultController, TransformStream,
        TransformStreamDefaultController, Transformer,
    };

    /// Hands its controller out and gives nothing.
    struct Outside<C>(mpsc::Sender<C>);

    impl ReadableSource<u32> for Outside<ReadableStreamDefaultController<u32>> {
        async fn start(
            &mut self,
            controller: &mut ReadableStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            self.0.send(controller.clone()).unwrap();
            Ok(())
        }
    }

    impl ReadableByteSource for Outside<ReadableByteStreamController> {
        async fn start(
            &mut self,
            controller: &mut ReadableByteStreamController,
        ) -> StreamResult<()> {
            self.0.send(controller.clone()).unwrap();
            Ok(())
        }

        async fn pull(&mut self, _: &mut ReadableByteStreamController) -> StreamResult<()> {
            Ok(())
        }
    }

    /// Fills its readable side, waits for that to end, and fails with it.
    struct Pour(Log);

    impl Transformer<u32, u32> for Pour {
        async fn transform(
            &mut self,
            chunk: u32,
            controller: &mut TransformStreamDefaultController<u32>,
        ) -> StreamResult<()> {
            controller.enqueue(chunk)?;
            while controller.desired_size() != Some(0) {
                spin_loop();
            }
            controller.enqueue(chunk)
        }

        async fn cancel(&mut self, reason: Option<StreamError>) -> StreamResult<()> {
            self.0.lock().unwrap().push(reason.unwrap().to_string());
            Ok(())
        }
    }

    #[test]
    fn a_transform_that_fails_after_a_cancel_is_told_of_it() {
        for round in 0..ROUNDS {
            let log = Log::default();
            let (stream, readable_task, writable_task, transform_task) =
                TransformStream::builder(Pour(log.clone())).prepare();
            let (readable, writable) = stream.split();
            let mut tasks = [
                transform_task.boxed(),
                readable_task.boxed(),
                writable_task.boxed(),
            ];
            drive(&mut tasks);
            let reader = readable.get_reader();
            // Asks for a chunk, so that the write is let through.
            let _read = reader.read();
            drive(&mut tasks);
            let writer = writable.get_writer();
            writer.enqueue(1).unwrap();
            thread::scope(|scope| {
                scope.spawn(|| drop(reader.cancel(Some("why".into()))));
                drive(&mut tasks);
            });
            drive(&mut tasks);
            assert_eq!(*log.lock().unwrap(), ["why"], "round {round}");
            let closed = poll(&mut Box::pin(writer.closed())).expect("the stream has ended");
            assert_eq!(closed.unwrap_err().to_string(), "why", "round {round}");
        }
    }

    #[test]
    fn a_read_does_not_overtake_the_cancel_before_it() {
        for round in 0..ROUNDS {
            let (tx, rx) = mpsc::channel();
            let (stream, task) = ReadableStream::builder(Outside(tx)).prepare();
            let mut tasks = [task.boxed()];
            drive(&mut tasks);
            let controller: ReadableStreamDefaultController<u32> = rx.recv().unwrap();
            controller.enqueue(1).unwrap();
            drive(&mut tasks);
            let reader = stream.get_reader();
            let mut read = thread::scope(|scope| {
                scope.spawn(|| drop(reader.cancel(None)));
                while !controller.is_closed_or_errored() {
                    spin_loop();
                }
                Box::pin(reader.read())
            });
            drive(&mut tasks);
            assert_eq!(poll(&mut read), Some(Ok(None)), "round {round}");
        }
    }

    /// Releases the reader of a byte stream on another thread, and runs `next` beside that.
    fn release_and(
        release: impl FnOnce(ReadableStreamBYOBReader, &ReadableByteStreamController) + Send,
        next: impl FnOnce(Waits, &ReadableByteStreamController),
    ) {
        let (tx, rx) = mpsc::channel();
        let (stream, task) = ReadableStream::builder_bytes(Outside(tx)).prepare();
        let mut tasks = [task.boxed()];
        drive(&mut tasks);
        let controller = rx.recv().unwrap();
        let reader = stream.get_byob_reader();
        let waits = Waits {
            read: reader.read_owned(BytesMut::zeroed(1)).boxed(),
            closed: reader.closed().boxed(),
        };
        thread::scope(|scope| {
            let controller = &controller;
            scope.spawn(move || release(reader, controller));
            next(waits, controller);
        });
    }

    struct Waits {
        read: BoxFuture<'static, StreamResult<BytesMut>>,
        closed: BoxFuture<'static, StreamResult<()>>,
    }

    fn outcome<F: Future + Unpin>(future: &mut F) -> F::Output {
        loop {
            if let Some(output) = poll(future) {
                return output;
            }
        }
    }

    /// The wait looks for the release first and for the end after that, and both can come in between.
    #[test]
    fn a_wait_does_not_take_an_end_for_the_release_before_it() {
        for round in 0..ROUNDS {
            release_and(
                |reader, controller| {
                    let _stream = reader.release_lock();
                    controller.close().unwrap();
                },
                |mut waits, _| {
                    let closed = outcome(&mut waits.closed);
                    assert_eq!(closed, Err(StreamError::ReaderReleased), "round {round}");
                },
            );
        }
    }

    #[test]
    fn a_read_does_not_fail_before_the_wait_beside_it() {
        for round in 0..ROUNDS {
            release_and(
                |reader, _| drop(reader.release_lock()),
                |mut waits, controller| {
                    let read = outcome(&mut waits.read);
                    assert_eq!(read, Err(StreamError::ReaderReleased), "round {round}");
                    let _ = controller.close();
                    let closed = outcome(&mut waits.closed);
                    assert_eq!(closed, Err(StreamError::ReaderReleased), "round {round}");
                },
            );
        }
    }
}
