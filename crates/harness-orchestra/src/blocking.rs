//! Blocking work (git, tree clones, tree walks) off the run's async thread (H6).
//!
//! A run is driven by one single-threaded runtime: a step's git snapshot or a sandbox clone run inline would stop every
//! sibling step's worker from being read and its timers from firing until it returned. [`run`] hands such work to the
//! runtime's blocking pool and waits for it without holding the thread; outside a runtime it runs in place.

/// Runs `f` on the runtime's blocking pool (`spawn_blocking`) and awaits it; inline when no runtime is running. A panic
/// in `f` resumes here, as if it had run inline.
pub async fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    if tokio::runtime::Handle::try_current().is_err() {
        return f();
    }
    match tokio::task::spawn_blocking(f).await {
        Ok(value) => value,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => panic!("a blocking task was cancelled: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn blocking_work_leaves_the_single_thread_free_for_its_siblings() {
        let ticked = Arc::new(AtomicBool::new(false));
        let seen = ticked.clone();
        let slow = super::run(move || {
            std::thread::sleep(Duration::from_millis(200));
            seen.load(Ordering::SeqCst)
        });
        let sibling = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            ticked.store(true, Ordering::SeqCst);
        };
        let (saw_sibling, ()) = tokio::join!(slow, sibling);
        assert!(saw_sibling, "the sibling ran while the blocking call was in progress");
    }
}
