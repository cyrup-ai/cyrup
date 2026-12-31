//! The stdio server's child process and transport — rmcp's `TokioChildProcess`
//! (`transport/child_process.rs` @3.1.4), with the child's stdout read through
//! [`crate::depth_guard::DepthGuard`].
//!
//! rmcp builds its `AsyncRwTransport` over the raw `ChildStdout` inside `spawn`, so nothing between
//! the pipe and its line codec can be reached from outside; owning the child is the only way to
//! measure a line before the codec drops it (MCP-630). Everything else is rmcp's, line for line: the
//! three pipes, the stderr pipe only when asked for, `graceful_shutdown`'s close-then-wait with the
//! kill after [`MAX_WAIT_ON_DROP`], and a drop that kills a child nobody closed.

use std::process::Stdio;
use std::time::Duration;

use rmcp::RoleClient;
use rmcp::transport::Transport;
use rmcp::transport::async_rw::AsyncRwTransport;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};

use crate::depth_guard::DepthGuard;

/// `MAX_WAIT_ON_DROP_SECS` (`child_process.rs:10`): how long a closed child has to exit before it
/// is killed.
pub const MAX_WAIT_ON_DROP: Duration = Duration::from_secs(3);

type GuardedTransport = AsyncRwTransport<RoleClient, DepthGuard<ChildStdout>, ChildStdin>;

/// A spawned stdio server and the transport over its pipes.
pub struct StdioChild {
    child: KillOnDrop,
    transport: GuardedTransport,
}

/// `ChildWithCleanup` (`child_process.rs:41-57`): a child nobody closed is killed — `kill`, not
/// `start_kill`, so it is also reaped.
struct KillOnDrop {
    child: Option<Child>,
    /// Holds what the child starts, from the spawn on.
    #[cfg(windows)]
    job: Option<cyrup_tools::ops::Job>,
}

impl KillOnDrop {
    fn new(child: Child) -> Self {
        Self {
            #[cfg(windows)]
            job: cyrup_tools::ops::Job::holding(&child),
            child: Some(child),
        }
    }

    /// `Child::start_kill`, and on Windows also everything that the child started.
    ///
    /// [CYRUP-DELTA] A server is often started through another program, such as `npx` or a shell. On
    /// Windows, ending only that program leaves the server running. The server then also keeps the
    /// output pipe open, and the runtime waits for the blocking read of that pipe when it shuts
    /// down. `taskkill` finds only processes whose parent still runs, and a shell from Git for
    /// Windows starts programs through one that does not stay. The job holds those too.
    #[cfg_attr(not(windows), allow(clippy::unused_self))]
    fn start_kill(&self, child: &mut Child) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            cyrup_tools::ops::kill_child_tree(child);
            if let Some(job) = &self.job {
                job.terminate();
            }
            Ok(())
        }
        #[cfg(not(windows))]
        child.start_kill()
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // [CYRUP-DELTA] The kill goes out here and only the wait is left to the task: a runtime that
        // is shutting down drops the task before it runs, and on Windows then waits for the blocking
        // read of the output of a child that nobody ended.
        if let Err(error) = self.start_kill(&mut child) {
            tracing::warn!("Error killing child process: {error}");
        }
        // rmcp's `tokio::spawn` panics without a runtime; there is then nothing to wait on.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(error) = child.wait().await {
                    tracing::warn!("Error waiting for the killed child: {error}");
                }
            });
        }
    }
}

impl StdioChild {
    /// `TokioChildProcessBuilder::spawn` (`child_process.rs:150-165`): stdin and stdout piped,
    /// stderr piped when `pipe_stderr` and inherited otherwise, handed back when piped.
    ///
    /// # Errors
    ///
    /// The spawn's own error, or rmcp's `"stdin was already taken"` / `"stdout was already taken"`.
    pub fn spawn(
        mut command: tokio::process::Command,
        pipe_stderr: bool,
    ) -> std::io::Result<(Self, Option<ChildStderr>)> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if pipe_stderr {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
        let mut child = command.spawn()?;
        let Some(stdin) = child.stdin.take() else {
            return Err(std::io::Error::other("stdin was already taken"));
        };
        let Some(stdout) = child.stdout.take() else {
            return Err(std::io::Error::other("stdout was already taken"));
        };
        let stderr = child.stderr.take();
        Ok((
            Self {
                child: KillOnDrop::new(child),
                transport: AsyncRwTransport::new(DepthGuard::new(stdout), stdin),
            },
            stderr,
        ))
    }

    /// The child's process id, until it is closed.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        self.child.child.as_ref()?.id()
    }

    /// `graceful_shutdown` (`child_process.rs:81-107`): close the transport, which closes the
    /// child's stdin, then wait [`MAX_WAIT_ON_DROP`] for it to exit before killing it.
    ///
    /// # Errors
    ///
    /// The kill's or the wait's error.
    pub async fn graceful_shutdown(&mut self) -> std::io::Result<()> {
        let Some(mut child) = self.child.child.take() else {
            return Ok(());
        };
        self.transport.close().await?;
        tokio::select! {
            () = tokio::time::sleep(MAX_WAIT_ON_DROP) => {
                let killed = match self.child.start_kill(&mut child) {
                    Ok(()) => child.wait().await.map(drop),
                    Err(error) => Err(error),
                };
                if let Err(error) = killed {
                    tracing::warn!("Error killing child: {error}");
                    return Err(error);
                }
            }
            status = child.wait() => match status {
                Ok(status) => tracing::info!("Child exited gracefully {status}"),
                Err(error) => {
                    tracing::warn!("Error waiting for child: {error}");
                    return Err(error);
                }
            },
        }
        Ok(())
    }
}

impl Transport<RoleClient> for StdioChild {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.transport.send(item)
    }

    fn receive(
        &mut self,
    ) -> impl Future<Output = Option<rmcp::service::RxJsonRpcMessage<RoleClient>>> + Send {
        self.transport.receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.graceful_shutdown()
    }
}

#[cfg(all(test, windows))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// The shell stays, and the `sleep` below it holds the output pipe. If only the shell is ended,
    /// the runtime waits for the `sleep`.
    #[test]
    fn dropping_a_server_ends_what_it_started_and_the_runtime_can_shut_down() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut command = tokio::process::Command::new("sh");
            command.args(["-c", "sleep 90; true"]);
            let (mut server, _stderr) = StdioChild::spawn(command, true).unwrap();
            let read = tokio::time::timeout(Duration::from_secs(3), server.receive()).await;
            assert!(read.is_err(), "the server says nothing and stays");
        });
        let started = std::time::Instant::now();
        drop(runtime);
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(30),
            "the runtime waited {took:?} for a process that the server had started"
        );
    }
}
