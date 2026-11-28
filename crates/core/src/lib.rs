pub mod media;
pub mod pcm;
pub mod protocol;
pub mod session;
pub mod transport;
pub mod wake;

/// Waits for `future`, or forever when there is none, so a `select!` branch
/// can follow an optional task without a guard and an unwrap.
pub async fn optional<F: Future>(future: Option<F>) -> F::Output {
    match future {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}
