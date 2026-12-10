use std::sync::{Arc, LazyLock};

use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::{Result, RusshError};

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .thread_name("russh-ffi")
        .enable_all()
        .build()
        .expect("failed to start the tokio runtime")
});

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Stops work from Swift. UniFFI doesn't tell Rust when a Swift task is
/// cancelled, so the task has to cancel one of these itself.
#[derive(uniffi::Object)]
pub struct Cancellation {
    pub(crate) token: CancellationToken,
}

#[uniffi::export]
impl Cancellation {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self { token: CancellationToken::new() })
    }

    pub fn cancel(&self) {
        self.token.cancel();
    }
}

pub(crate) async fn run_until_cancelled<F, T>(token: CancellationToken, future: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    run(async move {
        token.run_until_cancelled(future).await.unwrap_or_else(|| Err(RusshError::closed("Cancelled")))
    })
    .await
}

/// Runs `future` on the shared runtime. Dropping the returned future aborts the
/// work.
pub(crate) async fn run<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let mut task = AbortOnDrop(RUNTIME.spawn(future));
    match (&mut task.0).await {
        Ok(output) => output,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => panic!("russh-ffi task ended unexpectedly: {error}"),
    }
}

pub(crate) fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    RUNTIME.spawn(future)
}
