//! Lets one test body run on the root types and, in `crates/local_tests`, on the `local` ones, and turns
//! a hang into a failure.

// Each test target compiles its own copy and uses only part of it.
#![allow(dead_code)]

use std::{
    future::Future,
    panic::Location,
    sync::mpsc::{RecvTimeoutError, channel},
    thread,
    time::Duration,
};
use tokio::task::JoinHandle;

/// Limit for one awaited step, applied by [`timeout`].
const STEP_LIMIT: Duration = Duration::from_secs(5);

/// Limit for a whole test, applied by [`run`]. Longer than [`STEP_LIMIT`], so a stuck step
/// is reported by its own line first.
const TEST_LIMIT: Duration = Duration::from_secs(30);

/// Spawns onto the current runtime. Pass it to a builder, as in `.spawn(support::spawn)`.
#[cfg(feature = "send")]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(future)
}

/// Spawns onto the current `LocalSet`, which [`run`] provides. Pass it to a builder, as in
/// `.spawn(support::spawn)`.
#[cfg(not(feature = "send"))]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    tokio::task::spawn_local(future)
}

/// Runs a test body to completion, and panics if it takes longer than [`TEST_LIMIT`].
///
/// The body gets a thread of its own because a task that spins without yielding never lets
/// a timer on the same runtime fire. After such a failure the thread keeps spinning until
/// the test process exits.
pub fn run<Body, Fut>(body: Body)
where
    Body: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (done_tx, done_rx) = channel();
    let worker = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build the test runtime");
        tokio::task::LocalSet::new().block_on(&runtime, body());
        let _ = done_tx.send(());
    });

    match done_rx.recv_timeout(TEST_LIMIT) {
        Err(RecvTimeoutError::Timeout) => panic!("test still running after {TEST_LIMIT:?}"),
        // A disconnect means the body panicked. Joining recovers its message.
        Ok(()) | Err(RecvTimeoutError::Disconnected) => {
            if let Err(panic) = worker.join() {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

/// Awaits one step, and panics with the caller's location if it takes longer than
/// [`STEP_LIMIT`].
#[track_caller]
pub fn timeout<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let caller = Location::caller();
    async move {
        match tokio::time::timeout(STEP_LIMIT, future).await {
            Ok(output) => output,
            Err(_) => panic!("step at {caller} still pending after {STEP_LIMIT:?}"),
        }
    }
}
