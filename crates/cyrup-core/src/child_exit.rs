//! Waiting for a child process without trusting a single wake-up.

use std::future::Future;
use std::time::Duration;

/// How long an exited child may go unnoticed when the wake-up for it was missed.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// Wait for `exit`, a `tokio::process::Child::wait()`, and also ask it again every so often.
///
/// `[CYRUP-DELTA]` — tokio learns that a child ended from one `SIGCHLD` wake-up. When that is
/// missed the exited child stays a zombie and the wait never ends. Seen on macOS: `cat` of a small
/// file finished at once, its pipes closed, and the `bash` tool showed it as running until it was
/// stopped by hand. Node, which pi runs on, has no such wait to lose. Every poll of `Child::wait()`
/// asks the kernel anew, so polling it again is all it takes.
pub async fn child_exit<T>(exit: impl Future<Output = T>) -> T {
    tokio::pin!(exit);
    loop {
        if let Ok(status) = tokio::time::timeout(LOOK_AGAIN, &mut exit).await {
            return status;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;
    use std::time::Instant;

    /// A wait whose child exits after a moment, and whose waker nobody ever calls.
    #[tokio::test]
    async fn an_exit_nobody_reported_is_still_noticed() {
        let exits = Instant::now() + Duration::from_millis(20);
        let silent = std::future::poll_fn(move |_| {
            if Instant::now() >= exits {
                Poll::Ready(7)
            } else {
                Poll::Pending
            }
        });
        let status = tokio::time::timeout(Duration::from_secs(10), child_exit(silent)).await;
        assert_eq!(status, Ok(7));
    }
}
