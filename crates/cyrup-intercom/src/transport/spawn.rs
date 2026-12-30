//! Broker discovery + auto-spawn — a port of `pi-intercom/broker/spawn.ts:179-387`.
//!
//! Discovery is **transport-agnostic**: `check_target_connectable` probes whichever
//! [`crate::transport::target::BrokerConnectTarget`] the platform + environment selects (Unix
//! socket, Windows named pipe, or the opt-in loopback TCP endpoint), and echoes the endpoint's
//! `stateId` credential when the target is TCP (`spawn.ts:274,288-291`). `ensure_broker` re-resolves
//! that target on **every** probe, exactly as pi's argument-less `checkSocketConnectable()` re-calls
//! `getBrokerConnectTarget()` (`spawn.ts:268-273`) — under TCP the target does not exist until the
//! broker has published `broker.port.json`, so a once-resolved, cached target could never become
//! connectable.
//!
//! `ensure_broker` (`spawnBrokerIfNeeded`) is idempotent: if the broker is already health-
//! connectable it returns; otherwise it takes an exclusive spawn lock (`O_EXCL`), re-checks, and
//! **re-execs the broker as a detached OS process** — the configured `broker_command`/`broker_args`
//! (`IntercomConfig`, `config.ts:24,26`) if they differ from pi's own `"npx" ["--no-install","tsx"]`
//! default, else `current_exe()` (or the `CYRUP_INTERCOM_BROKER_BINARY` override) with argv
//! `["__intercom-broker"]`, run with its cwd at the intercom runtime dir (`broker/spawn.ts:119-120`,
//! see [`resolve_broker_program`] for how a relative configured command resolves) — mirroring `getBrokerLaunchSpec`'s `usesDefaultBrokerCommand` gate
//! (`spawn.ts:67-72,121-154`) and `ensureConnected`'s `spawnBrokerIfNeeded(config.brokerCommand,
//! config.brokerArgs)` call (`index.ts:828`). Stdin/stdout null and stderr PIPED into a bounded 4 KB
//! tail (`v0.10.1 broker/spawn.ts:25,156-176,216-232`, commit `c9675a5`) so a startup failure can
//! say why instead of only `exited before startup with code 1`; `process_group(0)` (the unsafe-free analog
//! of pi's `detached:true`, mirroring `cyrup-ext-subagents`' `spawn_detached_runner`). The spawned
//! child is then raced against `wait_for_broker` (5 s, `spawn.ts:205-237`): an early exit/error
//! surfaces immediately as a descriptive [`IntercomError::Broker`] instead of waiting out the full
//! timeout. The lock is released in a `finally`-equivalent on every path.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{IntercomError, Result};
use crate::paths;
use crate::transport::framing::{FrameReader, encode_json};
use crate::transport::protocol::{HealthMessage, PROTOCOL_NAME, PROTOCOL_VERSION, now_ms};
use crate::transport::stream::BrokerStream;
use crate::transport::target::{self, BrokerConnectTarget};

/// The hidden subcommand the broker re-exec appends (mirrors `__subagent-runner`).
pub const INTERCOM_BROKER_SUBCOMMAND: &str = "__intercom-broker";
/// The broker-binary override (mirrors `CYRUP_SUBAGENT_BINARY`).
///
/// **`[CYRUP-DELTA]` — CFG-074: cyrup-only, forced by the port mechanism.** `pi-intercom` has no
/// broker-binary variable at any tag; `spawn.ts` resolves the thing it launches through NODE'S OWN
/// module resolution — `getTsxCliPath` (`broker/spawn.ts:46-63`) `require.resolve("tsx")`s from the
/// extension directory and falls back to two fixed layouts — so upstream's "which broker" question is
/// answered by the package layout and has no operator-facing spelling. Its `PI_INTERCOM_PI_BIN` /
/// `PI_BIN` (`project-agent.ts`) name the PI binary to launch in a Herdr pane: a different object,
/// which is why this is not a rename of them.
///
/// cyrup's broker is not a module but the `cyrup` binary re-exec'd with
/// [`INTERCOM_BROKER_SUBCOMMAND`], so the equivalent of upstream's resolution is `current_exe()` —
/// and that is exactly what runs when this variable is unset, which is every production process. The
/// override exists because `current_exe()` has no analogue of `require.resolve`'s fallbacks: a test
/// harness, or an install whose binary is not the one that should host the broker, has no other way
/// to name it.
pub const ENV_INTERCOM_BROKER_BINARY: &str = "CYRUP_INTERCOM_BROKER_BINARY";

const HEALTH_TIMEOUT: Duration = Duration::from_secs(1);
const WAIT_FOR_BROKER_TIMEOUT: Duration = Duration::from_secs(5);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const SPAWN_LOCK_STALE_MS: u64 = 10_000;
const SPAWN_LOCK_MAX_RETRIES: u32 = 5;

/// `spawnBrokerIfNeeded` (`spawn.ts:179-241`): ensure a broker is running for `agent_dir`, spawning
/// one (detached) if none is health-connectable. Idempotent and safe to call from every session.
///
/// # Errors
/// [`IntercomError::Broker`] if the broker could not be spawned or did not become healthy in time.
pub async fn ensure_broker(agent_dir: &Path) -> Result<()> {
    let intercom_dir = paths::intercom_dir_path(agent_dir);
    paths::ensure_intercom_runtime_dir(&intercom_dir)
        .map_err(|e| IntercomError::Broker(e.to_string()))?;
    let pid_path = paths::broker_pid_path(&intercom_dir);
    let lock_path = paths::broker_spawn_lock_path(&intercom_dir);
    // `ensureConnected` passes `config.brokerCommand`/`config.brokerArgs` straight through to
    // `spawnBrokerIfNeeded` (`index.ts:828`) — load the same config here so a user override
    // genuinely changes what gets launched below, instead of being silently ignored.
    let config = crate::config::load_config(&intercom_dir).map_err(IntercomError::Broker)?;

    if is_broker_running_for(agent_dir, &pid_path).await {
        return Ok(());
    }

    if !acquire_spawn_lock(&lock_path) {
        // Another process is spawning — just wait for it (spawn.ts:187-190).
        return wait_for_broker_for(agent_dir, WAIT_FOR_BROKER_TIMEOUT).await;
    }

    // Owner path — release the lock on every exit (spawn.ts:238-240).
    let result = spawn_owner(
        agent_dir,
        &intercom_dir,
        &pid_path,
        &config.broker_command,
        &config.broker_args,
    )
    .await;
    release_spawn_lock(&lock_path);
    result
}

async fn spawn_owner(
    agent_dir: &Path,
    intercom_dir: &Path,
    pid_path: &Path,
    broker_command: &str,
    broker_args: &[String],
) -> Result<()> {
    // Re-check now that we hold the lock (spawn.ts:193-195).
    if is_broker_running_for(agent_dir, pid_path).await {
        return Ok(());
    }
    let (mut child, stderr_tail) =
        spawn_detached_broker(agent_dir, intercom_dir, broker_command, broker_args)?;
    // Race the health-poll against the child's own exit (spawn.ts:205-236): a broker that fails to
    // spawn or dies before startup completes must fail fast with its exit code/signal, not silently
    // wait out the full 5s timeout only to report a generic "timed out".
    let result = tokio::select! {
        res = wait_for_broker_for(agent_dir, WAIT_FOR_BROKER_TIMEOUT) => res,
        wait = child.wait() => Err(broker_wait_error(wait)),
    };
    // Upstream switched its exit listener from `exit` to `close` in the same commit (`c9675a5`,
    // `v0.10.1 broker/spawn.ts:262,271`) precisely so the stderr pipe has DRAINED before the error
    // is built. `child.wait()` returns on process exit, which is `exit`, not `close`; give the drain
    // task a bounded moment to reach EOF so the tail is not empty by a scheduling accident.
    let result = match result {
        Ok(()) => Ok(()),
        Err(e) => {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            // `brokerStartupError` decorates EVERY rejection path upstream (`:243`, `:254`, `:258`,
            // `:267-268`) — the spawn error, both exit arms and the `waitForBroker` timeout — so a
            // health-poll timeout gets the broker's reason too, not just an early exit.
            Err(stderr_tail.decorate(e))
        }
    };
    // The child keeps running under its own detached process group regardless of which branch of
    // the race won; dropping the handle here does not kill it (mirrors pi's `child.unref()`).
    drop(child);
    result
}

/// `usesDefaultBrokerCommand` (`spawn.ts:67-72`): whether `broker_command`/`broker_args` are still
/// pi's own literal default (`"npx"`, `["--no-install","tsx"]`) — i.e. the user never configured a
/// custom broker launch.
fn uses_default_broker_command(broker_command: &str, broker_args: &[String]) -> bool {
    broker_command == "npx" && broker_args == ["--no-install", "tsx"]
}

/// Resolve which binary to re-exec + its argv (`getBrokerLaunchSpec`, `spawn.ts:121-154`, cyrup
/// re-exec form). Mirrors pi's `usesDefaultBrokerCommand` gate: the `CYRUP_INTERCOM_BROKER_BINARY`
/// override always wins; otherwise, while `broker_command`/`broker_args` are still pi's own default,
/// re-exec `current_exe()` (else the literal `"cyrup"`) with the `__intercom-broker` subcommand; a
/// genuinely user-configured `broker_command`/`broker_args` is honored verbatim, with the
/// `__intercom-broker` subcommand appended as the final arg (cyrup's re-exec analog of pi appending
/// `brokerPath`, `spawn.ts:149-153`).
#[must_use]
pub fn resolve_broker_command(
    broker_command: &str,
    broker_args: &[String],
) -> (PathBuf, Vec<String>) {
    if let Ok(bin) = std::env::var(ENV_INTERCOM_BROKER_BINARY)
        && !bin.trim().is_empty()
    {
        return (
            PathBuf::from(bin),
            vec![INTERCOM_BROKER_SUBCOMMAND.to_string()],
        );
    }
    if uses_default_broker_command(broker_command, broker_args) {
        let binary = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cyrup"));
        return (binary, vec![INTERCOM_BROKER_SUBCOMMAND.to_string()]);
    }
    let mut args = broker_args.to_vec();
    args.push(INTERCOM_BROKER_SUBCOMMAND.to_string());
    (PathBuf::from(broker_command), args)
}

/// A user-configured RELATIVE program path that names a file (it has more than one path component,
/// e.g. `./bin/broker` or `tools/broker`) resolved against the broker's working directory, the
/// intercom runtime dir. README.md:488@v0.16.1 (`ac9cc1a`, #140): "Custom broker commands can use
/// executables on `PATH` or absolute paths; relative file paths in commands and arguments resolve
/// from the runtime directory." Node gets that for free from `spawn(command, { cwd })`; Rust's
/// `Command::new(relative)` + `current_dir` is documented as platform-specific (whether the program
/// is looked up relative to the parent's cwd or the child's), so the join is made explicit here
/// rather than left to the platform. A bare name (one component, e.g. `my-broker`) keeps the PATH
/// lookup, and an absolute path — `current_exe()`, the `CYRUP_INTERCOM_BROKER_BINARY` override, or
/// an absolute configured command — is unchanged. Relative ARGUMENTS need no rewriting: they are
/// interpreted by the broker program itself, against the cwd the spawn sets.
#[must_use]
pub fn resolve_broker_program(binary: &Path, intercom_dir: &Path) -> PathBuf {
    if binary.is_relative() && binary.components().count() > 1 {
        intercom_dir.join(binary)
    } else {
        binary.to_path_buf()
    }
}

/// Spawn the broker as a genuinely detached process (`spawn.ts:202-203`, cyrup form): stdio null,
/// `process_group(0)`, cwd = the intercom runtime dir, env overlay
/// `CYRUP_CODING_AGENT_DIR=<abs agent dir>`. The child handle is
/// returned (rather than dropped) so the caller can race it against `wait_for_broker` (spawn.ts:205-
/// 236); it keeps running detached under its own process group however the caller's handle is
/// eventually dropped. Mirrors `cyrup-ext-subagents::background::spawn_detached_runner`.
fn spawn_detached_broker(
    agent_dir: &Path,
    intercom_dir: &Path,
    broker_command: &str,
    broker_args: &[String],
) -> Result<(tokio::process::Child, BrokerStderrTail)> {
    // Both directories are made absolute BEFORE the cwd moves: the broker re-derives every path
    // from `CYRUP_CODING_AGENT_DIR`, and `agent_dir_path` resolves a relative value against the
    // broker's own cwd (`paths.ts:27-31` / `agent_dir_path_from`), which below is no longer ours.
    let agent_dir = std::path::absolute(agent_dir).unwrap_or_else(|_| agent_dir.to_path_buf());
    let intercom_dir =
        std::path::absolute(intercom_dir).unwrap_or_else(|_| intercom_dir.to_path_buf());
    let (binary, args) = resolve_broker_command(broker_command, broker_args);
    let binary = resolve_broker_program(&binary, &intercom_dir);
    let mut command = tokio::process::Command::new(&binary);
    command
        .args(&args)
        // `cwd: getIntercomDirPath(agentDir)` (`broker/spawn.ts:119-120@v0.16.1`, `ac9cc1a` #140):
        // "Windows locks a process's cwd against renames, so keep it outside the package." cyrup's
        // own reason is the same lock seen from the other side: without this the long-lived,
        // detached broker inherits the cwd of whichever SESSION happened to spawn it, pinning that
        // project directory (undeletable / unrenamable on Windows, an unmountable busy dir on
        // unix) for as long as the broker outlives the session that started it.
        .current_dir(&intercom_dir)
        .env(paths::ENV_CODING_AGENT_DIR, &agent_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        // `getBrokerSpawnOptions(extensionDir, env, captureStderr)` switches stdio to
        // `["ignore","ignore","pipe"]` (`v0.10.1 broker/spawn.ts:156-176`, commit `c9675a5`).
        // stdout stays null; only stderr is piped, and only so a startup failure can say WHY.
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        // The Windows analog of `getBrokerSpawnOptions`' `detached: true` + `windowsHide: true`
        // (`spawn.ts:167,171`). pi reaches the same end by writing a `.vbs` launcher and running it
        // through `wscript.exe` with a hidden window (`getWindowsHiddenLauncherScript` /
        // `getBrokerLaunchSpec`, `spawn.ts:88-95,130-139`), because Node cannot pass raw creation
        // flags. cyrup re-execs its own binary directly (see `resolve_broker_command`), so the
        // launcher script has nothing to launch — the same detach + no-console-window outcome is
        // requested from the OS directly instead. DETACHED_PROCESS (0x8) is the counterpart of the
        // `process_group(0)` used on unix above; CREATE_NO_WINDOW (0x0800_0000) is `windowsHide`.
        // `creation_flags` is `tokio::process::Command`'s own windows-only inherent method (mirroring
        // `process_group`), so no `std::os::windows::process::CommandExt` import is involved.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|e| IntercomError::Broker(format!("failed to spawn intercom broker: {e}")))?;
    let tail = BrokerStderrTail::drain(child.stderr.take());
    Ok((child, tail))
}

/// `BROKER_STARTUP_STDERR_LIMIT = 4_000` (`v0.10.1 broker/spawn.ts:25`) — how many trailing bytes of
/// the broker's stderr are kept for the startup error message.
const BROKER_STARTUP_STDERR_LIMIT: usize = 4_000;

/// The last [`BROKER_STARTUP_STDERR_LIMIT`] bytes the detached broker wrote to stderr
/// (`rememberBrokerStderr`, `v0.10.1 broker/spawn.ts:216-218`).
///
/// The drain task runs to EOF, not just for the startup window. That is upstream's
/// `child.stderr?.resume()` in `cleanup` (`:228`): a piped stderr nobody reads fills its pipe buffer
/// and BLOCKS the long-lived broker on its next write. Reading to EOF with a bounded tail keeps
/// memory constant and the broker unblocked.
#[derive(Clone)]
pub(crate) struct BrokerStderrTail {
    buffer: std::sync::Arc<std::sync::Mutex<String>>,
}

impl BrokerStderrTail {
    fn drain(stderr: Option<tokio::process::ChildStderr>) -> Self {
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        if let Some(mut stderr) = stderr {
            let sink = buffer.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut chunk = [0u8; 1024];
                loop {
                    match stderr.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let text = String::from_utf8_lossy(chunk.get(..n).unwrap_or_default());
                            let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
                            guard.push_str(&text);
                            // `.slice(-LIMIT)` — keep the TAIL, on a char boundary so the buffer
                            // stays valid UTF-8.
                            if guard.len() > BROKER_STARTUP_STDERR_LIMIT {
                                let cut = guard.len() - BROKER_STARTUP_STDERR_LIMIT;
                                let cut = (cut..guard.len())
                                    .find(|i| guard.is_char_boundary(*i))
                                    .unwrap_or(guard.len());
                                *guard = guard.split_at(cut).1.to_string();
                            }
                        }
                    }
                }
            });
        }
        Self { buffer }
    }

    /// `brokerStartupError(message, cause)` (`v0.10.1 broker/spawn.ts:219-223`): append
    /// `\nBroker stderr:\n{stderr}` when the captured tail is non-empty.
    fn decorate(&self, error: IntercomError) -> IntercomError {
        let tail = self
            .buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string();
        if tail.is_empty() {
            return error;
        }
        IntercomError::Broker(format!("{error}\nBroker stderr:\n{tail}"))
    }
}

/// Turn a completed/failed `child.wait()` into the descriptive early-failure error pi raises from
/// its `exit`/`error` handlers (`spawn.ts:211-226`): `Failed to spawn intercom broker: <msg>` if the
/// wait itself errored, else `Intercom broker exited before startup with signal <sig>` / `... with
/// code <code>` (`unknown` if neither is available).
fn broker_wait_error(wait_result: std::io::Result<std::process::ExitStatus>) -> IntercomError {
    let status = match wait_result {
        Ok(status) => status,
        Err(e) => return IntercomError::Broker(format!("failed to spawn intercom broker: {e}")),
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            let name = nix::sys::signal::Signal::try_from(sig)
                .map_or_else(|_| sig.to_string(), |s| s.to_string());
            return IntercomError::Broker(format!(
                "intercom broker exited before startup with signal {name}"
            ));
        }
    }
    match status.code() {
        Some(code) => IntercomError::Broker(format!(
            "intercom broker exited before startup with code {code}"
        )),
        None => IntercomError::Broker(
            "intercom broker exited before startup with code unknown".to_string(),
        ),
    }
}

/// `isBrokerRunning` (`spawn.ts:243-259`) against an explicit socket/pipe path.
pub async fn is_broker_running(socket_path: &Path, pid_path: &Path) -> bool {
    is_broker_running_target(
        &BrokerConnectTarget::Socket(socket_path.to_path_buf()),
        pid_path,
    )
    .await
}

/// `isBrokerRunning` (`spawn.ts:243-259`): a health-connectable target, OR a live pid file
/// (`broker.pid` exists, `kill(pid,0)` succeeds) plus a connectable target.
pub async fn is_broker_running_target(target: &BrokerConnectTarget, pid_path: &Path) -> bool {
    if check_target_connectable(target).await {
        return true;
    }
    let Ok(pid_raw) = std::fs::read_to_string(pid_path) else {
        return false;
    };
    let Ok(pid) = pid_raw.trim().parse::<i32>() else {
        return false;
    };
    if !pid_alive(pid) {
        return false;
    }
    check_target_connectable(target).await
}

/// `isBrokerRunning` with the target **re-resolved** from `agent_dir` + the process env, exactly as
/// pi's argument-less `checkSocketConnectable()` re-calls `getBrokerConnectTarget()` on every
/// invocation (`spawn.ts:268-273`). Under the opt-in TCP transport the target does not exist until
/// the broker has published `broker.port.json`, so it must not be resolved once and cached.
pub async fn is_broker_running_for(agent_dir: &Path, pid_path: &Path) -> bool {
    match target::broker_connect_target(agent_dir) {
        Ok(t) => is_broker_running_target(&t, pid_path).await,
        // `getBrokerConnectTarget()` throwing (no/short/invalid `broker.port.json`) is caught and
        // resolves `false` — "not connectable" (`spawn.ts:269-273`).
        Err(_) => false,
    }
}

/// `checkSocketConnectable` (`spawn.ts:267-313`) against an explicit socket/pipe path.
pub async fn check_socket_connectable(socket_path: &Path) -> bool {
    check_target_connectable(&BrokerConnectTarget::Socket(socket_path.to_path_buf())).await
}

/// `checkSocketConnectable` (`spawn.ts:267-313`): connect to `target`, send a `health` probe, and
/// require a byte-identical `health_ok` (`{protocol:"pi-intercom",version:1}`) within 1 s.
///
/// Over a TCP target the probe carries the endpoint's `stateId`
/// (`spawn.ts:274,288-291`: `...(expectedStateId ? { stateId: expectedStateId } : {})`); without it
/// the broker rejects the probe with `Invalid intercom TCP endpoint credentials`
/// (`broker.ts:251-254`) and the connection is not considered healthy. Over a socket/pipe target the
/// field is **omitted**, not sent as null.
pub async fn check_target_connectable(target: &BrokerConnectTarget) -> bool {
    let request_id = uuid::Uuid::new_v4().to_string();
    let state_id = target.state_id().map(str::to_string);
    let probe = async {
        let mut stream = BrokerStream::connect(target).await.ok()?;
        let frame = encode_json(&HealthMessage::Health {
            request_id: request_id.clone(),
            state_id,
        })
        .ok()?;
        stream.write_all(&frame).await.ok()?;
        let mut reader = FrameReader::new();
        let mut buf = vec![0u8; 4096];
        loop {
            let n = stream.read(&mut buf).await.ok()?;
            if n == 0 {
                return None;
            }
            let chunk = buf.get(..n).unwrap_or(&[]);
            let frames = reader.push(chunk).ok()?;
            for payload in frames {
                if let Ok(HealthMessage::HealthOk {
                    request_id: rid,
                    protocol,
                    version,
                }) = serde_json::from_slice::<HealthMessage>(&payload)
                    && rid == request_id
                    && protocol == PROTOCOL_NAME
                    && version == PROTOCOL_VERSION
                {
                    return Some(());
                }
            }
        }
    };
    matches!(
        tokio::time::timeout(HEALTH_TIMEOUT, probe).await,
        Ok(Some(()))
    )
}

/// `waitForBroker` (`spawn.ts:378-387`) against an explicit socket/pipe path.
///
/// # Errors
/// [`IntercomError::Broker`] if the broker did not become connectable within `timeout`.
pub async fn wait_for_broker(socket_path: &Path, timeout: Duration) -> Result<()> {
    let target = BrokerConnectTarget::Socket(socket_path.to_path_buf());
    wait_until(timeout, || check_target_connectable(&target)).await
}

/// `waitForBroker` (`spawn.ts:378-387`) with the target **re-resolved** every poll from `agent_dir`
/// plus the process env. See [`is_broker_running_for`] for why caching it would break the TCP
/// transport: the endpoint file appears only once the broker is listening (`broker.ts:64-81`).
///
/// # Errors
/// [`IntercomError::Broker`] if the broker did not become connectable within `timeout`.
pub async fn wait_for_broker_for(agent_dir: &Path, timeout: Duration) -> Result<()> {
    wait_until(timeout, || async {
        match target::broker_connect_target(agent_dir) {
            Ok(t) => check_target_connectable(&t).await,
            Err(_) => false,
        }
    })
    .await
}

/// The shared 100 ms poll ladder (`spawn.ts:378-387`).
async fn wait_until<F, Fut>(timeout: Duration, mut probe: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let start = tokio::time::Instant::now();
    while start.elapsed() < timeout {
        if probe().await {
            return Ok(());
        }
        tokio::time::sleep(WAIT_POLL_INTERVAL).await;
    }
    Err(IntercomError::Broker(
        "broker failed to start within timeout".to_string(),
    ))
}

/// `acquireSpawnLock` (`spawn.ts:315-341`): exclusive-create `broker.spawn.lock` (`O_EXCL`) with body
/// `"<pid>\n<now>\n"`. On EEXIST: a stale lock (dead creator pid, or age > 10 s) is unlinked + retried
/// (≤5); a live lock returns `false` (this process is not the spawn owner).
fn acquire_spawn_lock(lock_path: &Path) -> bool {
    for _ in 0..SPAWN_LOCK_MAX_RETRIES {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut file) => {
                use std::io::Write;
                let body = format!("{}\n{}\n", std::process::id(), now_ms());
                // [CYRUP-DELTA] The body IS the staleness record `is_spawn_lock_stale` reads back, and
                // an empty body takes its `created_at: None => true` arm — i.e. a lock every peer
                // classifies as stale on sight and unlinks. A discarded write would therefore make this
                // process a phantom spawn owner alongside whoever reclaims the zero-byte lock, so a
                // failed write is a failed acquisition: drop the empty lock and let `ensure_broker`
                // fall through to `wait_for_broker_for`.
                if let Err(e) = file.write_all(body.as_bytes()) {
                    tracing::warn!(error = %e, "failed to write intercom spawn lock body");
                    let _ = std::fs::remove_file(lock_path);
                    return false;
                }
                if let Err(e) = paths::restrict_intercom_runtime_file(lock_path) {
                    tracing::warn!(error = %e, "failed to restrict spawn lock permissions");
                }
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_spawn_lock_stale(lock_path) {
                    let _ = std::fs::remove_file(lock_path);
                    continue;
                }
                return false;
            }
            Err(_) => return false,
        }
    }
    false
}

/// `isSpawnLockStale` (`spawn.ts:343-368`): the lock's creator pid is gone, or its age exceeds 10 s.
fn is_spawn_lock_stale(lock_path: &Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(lock_path) else {
        // Unreadable lock contents are treated as stale (spawn.ts:364-366).
        return true;
    };
    let mut lines = contents.trim().lines();
    let pid = lines.next().and_then(|l| l.trim().parse::<i32>().ok());
    let created_at = lines.next().and_then(|l| l.trim().parse::<u64>().ok());

    if let Some(pid) = pid
        && !pid_alive(pid)
    {
        return true;
    }
    match created_at {
        None => true,
        Some(created) => now_ms().saturating_sub(created) > SPAWN_LOCK_STALE_MS,
    }
}

fn release_spawn_lock(lock_path: &Path) {
    let _ = std::fs::remove_file(lock_path);
}

/// `process.kill(pid, 0)` liveness (`spawn.ts:253,356`) via `nix::sys::signal::kill(pid, None)`,
/// and off Unix via the list of running processes.
fn pid_alive(pid: i32) -> bool {
    #[cfg(unix)]
    {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
    }
    #[cfg(not(unix))]
    {
        // As the bare `catch` above: a pid that cannot be probed counts as gone.
        u32::try_from(pid)
            .ok()
            .and_then(cyrup_core::process_list::is_running)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]
    use super::*;
    use crate::transport::target::{BrokerTcpEndpoint, INTERCOM_TCP_HOST};

    /// CFG-074's `Verify` line for this crate: the env var this crate INVENTED carries a
    /// `[CYRUP-DELTA]` in the doc block that declares it, and the two that turned out to be RENAMES
    /// of real `pi-intercom` variables cite the upstream names instead — so the next enumeration of
    /// the env surface reads the answer at the declaration rather than re-filing either as an
    /// invention. (The ledger row that enumerated them did exactly that, from a `PI_*` census whose
    /// "full set" was incomplete: `broker/paths.ts:52,57` declares both.)
    ///
    /// Killing mutation: deleting any of the three doc blocks.
    #[test]
    fn the_cyrup_only_broker_binary_var_declares_its_delta_and_the_renames_name_their_originals() {
        let spawn_rs = include_str!("spawn.rs");
        let doc = doc_block_above(spawn_rs, "pub const ENV_INTERCOM_BROKER_BINARY");
        assert!(
            doc.contains("[CYRUP-DELTA]"),
            "a cyrup-original env var must declare it:\n{doc}"
        );
        let target_rs = include_str!("target.rs");
        for (decl, upstream) in [
            ("pub const ENV_INTERCOM_TRANSPORT", "PI_INTERCOM_TRANSPORT"),
            ("pub const ENV_INTERCOM_TCP", "PI_INTERCOM_TCP"),
        ] {
            let doc = doc_block_above(target_rs, decl);
            assert!(
                doc.contains(upstream),
                "{decl} renames {upstream} and must say so:\n{doc}"
            );
        }
    }

    /// The contiguous run of `///` lines immediately above the line starting with `decl`.
    fn doc_block_above(source: &str, decl: &str) -> String {
        let lines: Vec<&str> = source.lines().collect();
        let at = lines
            .iter()
            .position(|line| line.trim_start().starts_with(decl))
            .unwrap_or_else(|| panic!("{decl} not found"));
        let mut start = at;
        while start > 0 && lines[start - 1].trim_start().starts_with("///") {
            start -= 1;
        }
        assert!(start < at, "{decl} has no doc block at all");
        lines[start..at].join("\n")
    }

    /// Read length-prefixed frames off `stream` until the first one arrives, answer it with
    /// `reply`, and hand the probe frame back to the test as raw JSON — a broker stand-in narrow
    /// enough to assert the exact bytes `checkSocketConnectable` puts on the wire
    /// (`spawn.ts:286-292`).
    async fn answer_one_probe<S>(mut stream: S, reply: serde_json::Value) -> serde_json::Value
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let mut reader = FrameReader::new();
        let mut buf = vec![0u8; 4096];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            assert_ne!(n, 0, "the prober closed without sending a health frame");
            if let Some(payload) = reader.push(&buf[..n]).unwrap().into_iter().next() {
                let probe: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                let mut reply = reply.clone();
                if let Some(obj) = reply.as_object_mut() {
                    obj.insert("requestId".to_string(), probe["requestId"].clone());
                }
                stream
                    .write_all(&encode_json(&reply).unwrap())
                    .await
                    .unwrap();
                return probe;
            }
        }
    }

    fn health_ok_reply() -> serde_json::Value {
        serde_json::json!({ "type": "health_ok", "protocol": PROTOCOL_NAME, "version": PROTOCOL_VERSION })
    }

    /// `spawn.ts:274,288-291` — over a TCP target the health probe MUST carry the endpoint's
    /// `stateId`, or the broker rejects it as `Invalid intercom TCP endpoint credentials`
    /// (`broker.ts:251-254`) and discovery can never succeed. Runs over a real loopback
    /// `TcpListener` bound to `127.0.0.1:0` — no network.
    #[tokio::test]
    async fn health_probe_over_tcp_carries_the_endpoint_state_id() {
        let listener = tokio::net::TcpListener::bind((INTERCOM_TCP_HOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let broker = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            answer_one_probe(stream, health_ok_reply()).await
        });

        let target = BrokerConnectTarget::Tcp(BrokerTcpEndpoint {
            host: INTERCOM_TCP_HOST.to_string(),
            port,
            state_id: Some("state-1".to_string()),
        });
        assert!(
            check_target_connectable(&target).await,
            "a valid health_ok means connectable"
        );

        let probe = broker.await.unwrap();
        assert_eq!(probe["type"], "health");
        assert_eq!(
            probe["stateId"], "state-1",
            "spawn.ts:290 spreads the endpoint stateId"
        );
        assert!(probe["requestId"].is_string());
    }

    // Unix-domain-socket specific (`UnixStream::pair()` / `UnixListener`): the transport-neutral
    // behaviour it asserts is covered on Windows by the named-pipe arm of `broker::listener`.
    #[cfg(unix)]
    /// MIRROR (stays green): over a socket target pi spreads `{}` instead
    /// (`...(expectedStateId ? { stateId } : {})`, `spawn.ts:290`) — the key must be **absent**, not
    /// null, since the broker compares `clientMessage.stateId === BROKER_STATE_ID`.
    #[tokio::test]
    async fn health_probe_over_a_socket_omits_the_state_id() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("broker.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let broker = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            answer_one_probe(stream, health_ok_reply()).await
        });

        assert!(check_socket_connectable(&socket_path).await);
        let probe = broker.await.unwrap();
        assert_eq!(probe["type"], "health");
        assert!(
            probe.get("stateId").is_none(),
            "socket probes carry no credential: {probe}"
        );
    }

    /// `isBrokerHealthOkMessage` (`spawn.ts:97-106`) — a reply whose `protocol` is not
    /// `pi-intercom` is not a healthy broker, over TCP just as over a socket.
    #[tokio::test]
    async fn tcp_health_probe_rejects_a_foreign_protocol_reply() {
        let listener = tokio::net::TcpListener::bind((INTERCOM_TCP_HOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            answer_one_probe(
                stream,
                serde_json::json!({ "type": "health_ok", "protocol": "something-else", "version": 1 }),
            )
            .await
        });

        let target = BrokerConnectTarget::Tcp(BrokerTcpEndpoint {
            host: INTERCOM_TCP_HOST.to_string(),
            port,
            state_id: Some("state-1".to_string()),
        });
        assert!(!check_target_connectable(&target).await);
    }

    /// `spawn.ts:268-273` — `getBrokerConnectTarget()` throwing (here: the TCP transport is opted
    /// in but `broker.port.json` does not exist yet) is caught and resolves `false`, so
    /// `ensure_broker`'s discovery treats it as "no broker" and proceeds, rather than propagating.
    #[tokio::test]
    async fn discovery_treats_an_unresolvable_target_as_not_connectable() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("broker.pid");
        // No broker, no socket, no pid file: the socket target simply is not connectable.
        assert!(!is_broker_running_for(dir.path(), &pid_path).await);
        assert!(
            wait_for_broker_for(dir.path(), Duration::from_millis(250))
                .await
                .is_err(),
            "the poll ladder must time out, not hang or panic"
        );
    }

    #[test]
    fn resolve_broker_command_appends_subcommand() {
        let (_bin, args) =
            resolve_broker_command("npx", &["--no-install".to_string(), "tsx".to_string()]);
        assert_eq!(args, vec![INTERCOM_BROKER_SUBCOMMAND.to_string()]);
    }

    /// Regression for the dossier item: a configured `brokerCommand`/`brokerArgs` (`config.ts:24,26`)
    /// must genuinely change what gets launched (`usesDefaultBrokerCommand`, `spawn.ts:67-72,149-153`)
    /// instead of being silently ignored in favor of always re-execing `current_exe()`.
    #[test]
    fn resolve_broker_command_honors_configured_custom_command() {
        let (bin, args) = resolve_broker_command("my-custom-broker", &["--flag".to_string()]);
        assert_eq!(bin, PathBuf::from("my-custom-broker"));
        assert_eq!(
            args,
            vec!["--flag".to_string(), INTERCOM_BROKER_SUBCOMMAND.to_string()]
        );
    }

    /// README.md:488@v0.16.1: PATH names and absolute paths are launched as given; a relative FILE
    /// path resolves from the runtime directory.
    #[test]
    fn resolve_broker_program_joins_only_relative_file_paths_onto_the_runtime_dir() {
        let rt = Path::new("/srv/agent/intercom");
        // A bare name keeps the PATH lookup.
        assert_eq!(
            resolve_broker_program(Path::new("my-broker"), rt),
            PathBuf::from("my-broker")
        );
        // A relative path with a separator is a file path: it resolves from the runtime dir.
        assert_eq!(
            resolve_broker_program(Path::new("./bin/broker"), rt),
            rt.join("./bin/broker")
        );
        assert_eq!(
            resolve_broker_program(Path::new("tools/broker"), rt),
            rt.join("tools/broker")
        );
        // An absolute path is unchanged.
        let abs = std::env::temp_dir().join("broker");
        assert_eq!(resolve_broker_program(&abs, rt), abs);
    }

    /// `broker/spawn.test.ts:82@v0.16.1` (`assert.equal(options.cwd, getIntercomDirPath())`),
    /// production form: a real detached spawn through `spawn_owner` runs with its cwd at the
    /// intercom runtime dir — not the spawning test's (session's) cwd — and a RELATIVE configured
    /// command and a relative argument both resolve from there. The "broker" is a two-line script
    /// at `<intercom>/bin/fake-broker` that records `pwd`, its relative-arg read and the
    /// `CYRUP_CODING_AGENT_DIR` it was handed, then exits; its early exit is the expected error,
    /// and the recorded file is what is asserted.
    ///
    /// The agent dir is passed RELATIVE to this process's cwd (a `../..` walk to the root, then the
    /// tempdir), so it names the right directory only from here. Dropping the
    /// `std::path::absolute(agent_dir)` in `spawn_detached_broker` hands the broker that relative
    /// string, to be re-resolved against a cwd that has moved, and the `is_absolute` assertion
    /// fails. No
    /// `set_current_dir`: the walk is computed from the cwd the test already has, so sibling tests
    /// running as threads of this process are undisturbed.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_broker_runs_from_the_intercom_runtime_dir_and_relative_paths_resolve_there() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let intercom_dir = dir.path().join("intercom");
        std::fs::create_dir_all(intercom_dir.join("bin")).unwrap();
        std::fs::write(intercom_dir.join("note.txt"), "found-relative-arg\n").unwrap();
        let script = intercom_dir.join("bin").join("fake-broker");
        std::fs::write(
            &script,
            "#!/bin/sh\n[ -z \"$1\" ] && exit 0\npwd -P > cwd.out\ncat \"$1\" >> cwd.out\nprintf '%s\\n' \"$CYRUP_CODING_AGENT_DIR\" >> cwd.out\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Tests run as threads of one process: a sibling's `fork` during the write above inherits
        // the write fd, and `exec` answers ETXTBSY until it closes. One argument-less probe run
        // (which the script's first line turns into a no-op) proves the file is exec-able.
        for _ in 0..500 {
            match std::process::Command::new(&script).status() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        let pid_path = intercom_dir.join("broker.pid");
        // `getcwd` is already physical, so each `..` climbs a real parent.
        let cwd = std::env::current_dir().unwrap();
        let mut relative_agent_dir = PathBuf::new();
        for _ in cwd.components().skip(1) {
            relative_agent_dir.push("..");
        }
        relative_agent_dir.push(dir.path().strip_prefix("/").unwrap());
        assert!(relative_agent_dir.is_relative());
        assert_eq!(
            cyrup_core::real_path::canonicalize(cwd.join(&relative_agent_dir)).unwrap(),
            cyrup_core::real_path::canonicalize(dir.path()).unwrap(),
            "the relative agent dir names the tempdir from this process's cwd"
        );

        let result = spawn_owner(
            &relative_agent_dir,
            &intercom_dir,
            &pid_path,
            "./bin/fake-broker",
            &["note.txt".to_string()],
        )
        .await;
        let msg = result
            .expect_err("the fake broker exits before startup")
            .to_string();
        assert!(msg.contains("exited before startup"), "{msg}");

        let out = std::fs::read_to_string(intercom_dir.join("cwd.out"))
            .expect("the broker wrote cwd.out relative to its cwd, i.e. into the runtime dir");
        let mut lines = out.lines();
        assert_eq!(
            Path::new(lines.next().unwrap()),
            cyrup_core::real_path::canonicalize(intercom_dir).unwrap(),
            "cwd is getIntercomDirPath(agentDir)"
        );
        assert_eq!(lines.next(), Some("found-relative-arg"));
        // The agent dir handed over is absolute — made so against OUR cwd before the broker's
        // moved — so it still names the tempdir, not a path re-resolved from the runtime dir.
        let handed = Path::new(lines.next().unwrap());
        assert!(handed.is_absolute(), "{}", handed.display());
        assert_eq!(
            cyrup_core::real_path::canonicalize(handed).unwrap(),
            cyrup_core::real_path::canonicalize(dir.path()).unwrap()
        );
    }

    #[test]
    fn uses_default_broker_command_matches_pis_literal_default() {
        assert!(uses_default_broker_command(
            "npx",
            &["--no-install".to_string(), "tsx".to_string()]
        ));
        assert!(!uses_default_broker_command(
            "npx",
            &["--no-install".to_string()]
        ));
        assert!(!uses_default_broker_command(
            "yarn",
            &["--no-install".to_string(), "tsx".to_string()]
        ));
    }

    /// Regression for the dossier item: a broker that dies immediately on startup must be reported
    /// fast, with its exit code, rather than only after the full 5s `wait_for_broker` timeout.
    #[tokio::test]
    async fn spawn_owner_detects_early_exit_without_waiting_full_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let intercom_dir = dir.path().join("intercom");
        std::fs::create_dir_all(&intercom_dir).unwrap();
        let pid_path = intercom_dir.join("broker.pid");

        let start = std::time::Instant::now();
        // "false" is a non-default broker_command (per `uses_default_broker_command`), so this also
        // exercises the custom-command path landing on a real, immediately-exiting process.
        let result = spawn_owner(dir.path(), &intercom_dir, &pid_path, "false", &[]).await;
        let elapsed = start.elapsed();

        assert!(
            result.is_err(),
            "a broker that exits immediately must be reported as an error"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("exited before startup"),
            "error should describe the early exit: {msg}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "must fail fast on early exit, not wait the full 5s timeout: {elapsed:?}"
        );
    }

    #[test]
    fn spawn_lock_acquire_then_contended_then_release() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("broker.spawn.lock");

        // First acquire succeeds.
        assert!(acquire_spawn_lock(&lock));
        assert!(lock.exists());

        // A live, fresh lock (this process's own pid, just written) is not stale → contended.
        assert!(!is_spawn_lock_stale(&lock));
        assert!(
            !acquire_spawn_lock(&lock),
            "a live lock must not be re-acquired"
        );

        release_spawn_lock(&lock);
        assert!(!lock.exists());
        // After release, acquire succeeds again.
        assert!(acquire_spawn_lock(&lock));
        release_spawn_lock(&lock);
    }

    #[test]
    fn stale_lock_with_dead_pid_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("broker.spawn.lock");
        // pid 0 is never a real user process → `kill(0, None)` targets the whole group, so use a pid
        // that cannot be alive: a very large pid unlikely to exist.
        std::fs::write(&lock, format!("2147483646\n{}\n", now_ms())).unwrap();
        assert!(
            is_spawn_lock_stale(&lock),
            "a lock whose creator pid is gone is stale"
        );
    }

    #[test]
    fn stale_lock_by_age_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("broker.spawn.lock");
        // Our own live pid but a very old timestamp → stale by age (> 10s).
        std::fs::write(
            &lock,
            format!(
                "{}\n{}\n",
                std::process::id(),
                now_ms().saturating_sub(20_000)
            ),
        )
        .unwrap();
        assert!(
            is_spawn_lock_stale(&lock),
            "a lock older than 10s is stale even with a live pid"
        );
    }

    #[test]
    fn empty_lock_body_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("broker.spawn.lock");
        // A zero-byte lock — the shape left behind by a failed body write — carries no `created_at`,
        // so every peer classifies it as stale and unlinks it. This pins the semantics that make a
        // discarded `write_all` in `acquire_spawn_lock` a failed acquisition rather than ownership.
        std::fs::write(&lock, b"").unwrap();
        assert!(is_spawn_lock_stale(&lock), "a zero-byte lock body is stale");
    }
}
