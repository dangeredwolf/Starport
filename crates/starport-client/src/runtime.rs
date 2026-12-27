use std::{
    any::Any,
    fmt::Display,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::{Pin, pin},
    sync::LazyLock,
    task::{Context, Poll},
};

use starport_core::{Error, ErrorKind, Result};
use starport_text::text;
use tokio::{runtime::Runtime, task::JoinHandle};

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .thread_name("starport")
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("the system can start threads")
});

/// Something going on in our own threads. Await it from anywhere, or drop it to cancel it.
#[must_use = "dropping it cancels it"]
pub struct Running<T>(JoinHandle<Result<T>>);

pub fn run<T: Send + 'static>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Running<T> {
    Running(RUNTIME.spawn(work))
}

/// For work that has to wait for the disk. Dropping this does not end it, but nobody learns what came of it.
pub fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Running<T> {
    Running(RUNTIME.spawn_blocking(work))
}

/// For what goes on until it is done.
pub fn detach(work: impl Future<Output = ()> + Send + 'static) {
    RUNTIME.spawn(work);
}

/// For threads that belong to the system, which wants an answer before it goes on. Never call this from
/// anything that is going on in ours.
pub fn wait<T>(work: impl Future<Output = T>) -> T {
    RUNTIME.block_on(work)
}

/// Closing connections starts tasks, which takes this wherever it is done.
pub fn enter() -> tokio::runtime::EnterGuard<'static> {
    RUNTIME.enter()
}

impl<T> Drop for Running<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> Future for Running<T> {
    type Output = Result<T>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(context).map(|joined| {
            joined.unwrap_or_else(|error| {
                Err(match error.is_cancelled() {
                    true => cancelled(),
                    false => internal(error),
                })
            })
        })
    }
}

/// For work that others wait for, or that something has to follow. A bug in there, or in what an app does
/// when asked, becomes an error instead of ending everything around it.
pub async fn caught<T>(work: impl Future<Output = T>) -> Result<T> {
    let mut work = pin!(work);
    std::future::poll_fn(|context| {
        let polled = catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(context)));
        // It is not polled again after this.
        polled.map_or_else(|panic| Poll::Ready(Err(panicked(&*panic))), |polled| polled.map(Ok))
    })
    .await
}

/// The same for what does not wait.
pub fn caught_now<T>(work: impl FnOnce() -> T) -> Result<T> {
    catch_unwind(AssertUnwindSafe(work)).map_err(|panic| panicked(&*panic))
}

fn panicked(panic: &(dyn Any + Send)) -> Error {
    let message = panic.downcast_ref::<String>().map(String::as_str);
    let message = message.or_else(|| panic.downcast_ref::<&str>().copied()).unwrap_or("panic");
    tracing::error!("caught a panic: {message}");
    internal(message)
}

fn internal(error: impl Display) -> Error {
    Error::new(ErrorKind::Server, text!("internal error: {error}"))
}

pub fn cancelled() -> Error {
    Error::new(ErrorKind::Cancelled, "cancelled")
}
