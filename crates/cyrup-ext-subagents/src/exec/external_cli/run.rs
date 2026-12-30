//! SUBA-074 stage 2 — `runExternalCli` (`pi-subagents/src/runs/shared/external-cli-runner.ts:153-429`
//! @v0.64.0): spawn the foreign process, feed the prompt down its single delivery channel, drain
//! both streams under bounded logs and bounded tails, run the adapter's JSONL parser over stdout,
//! and tear the whole process TREE down on a deadline or a stop.
//!
//! Two pieces of cyrup machinery replace upstream's own, and both are stronger:
//!
//! * **Process-tree teardown.** Upstream scrapes `ps` for process-group members
//!   (`runs/background/owned-process-tree.ts:24-56`). This crate already sets
//!   `Command::process_group(0)` on children it owns and signals the negated pgid
//!   (`crate::spawn::signal`), so `terminate_on_timeout`'s SIGTERM→SIGKILL ladder reaches the
//!   descendants directly with no scraping and no race.
//! * **The deadline/cancel race.** `biased` select with the exit arm first, exactly as
//!   [`crate::exec::acceptance::model::verify::run`] does and for the same reason: an unbiased
//!   select whose exit arm and cancel arm are both ready picks at random, so a process that had
//!   already finished when the token fired would report "stopped" about half the time. The order
//!   alone is not enough, because the loop outlives the reap by however long the pipes stay open:
//!   the two verbs are ALSO gated on the child not having been reaped, which is upstream's
//!   `settled` (`external-cli-runner.ts:262`, `:378`). The chunk arm is polled LAST. See the
//!   arm-order note on the loop itself, which is the whole of upstream's
//!   `registerTimeout`/`registerStop` independence (`external-cli-runner.ts:361-362`) expressed as
//!   a poll order.

use std::path::{Path, PathBuf};

use tokio::io::AsyncWriteExt;

use super::activity::{ExternalActivityTracker, FingerprintRead, TickAction, read_git_fingerprint};
use super::adapters::AdapterParser;
use super::framing::{
    BoundedLog, ByteTail, LineEvent, LineSplitter, MAX_ERROR_TAIL_BYTES, MAX_OUTPUT_TAIL_BYTES,
    MAX_PARSER_ERROR_BYTES, ParserTerminal, StreamLimits,
};
use super::prompt::PreparedPrompt;
use crate::runner::status::ExternalProcessStatus;

/// The terminal outcome of one foreign-process run — upstream's `ExternalCliRunResult` (`:62-72`)
/// minus the fields whose only consumer is the deferred adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCliRunOutcome {
    /// The delivered output: the parser's terminal output when it completed, else the stdout tail.
    pub output: String,
    /// `1` for a timeout, a stop, a spawn failure or a parser failure; else the process's own code.
    pub exit_code: i32,
    /// The failure text, `None` on success.
    pub error: Option<String>,
    /// The run hit its wall-clock deadline.
    pub timed_out: bool,
    /// The run was stopped by the caller.
    pub stopped: bool,
    /// The killing signal's name, when the process died by signal.
    pub process_signal: Option<String>,
    /// The process receipt.
    pub external_process: ExternalProcessStatus,
}

/// Everything the process runner needs that is not part of the launch plan.
#[derive(Debug)]
pub struct ExternalCliRunInput<'a> {
    /// The child's working directory.
    pub cwd: PathBuf,
    /// Where the two bounded stream logs go (upstream's `asyncDir`).
    pub log_dir: PathBuf,
    /// The flat step index, which names the logs (`external-<index>.stdout.log`).
    pub step_index: usize,
    /// The wall-clock deadline, if the run has one.
    pub deadline: Option<tokio::time::Instant>,
    /// Fires a stop (upstream's `registerStop`).
    pub stop: &'a cyrup_core::CancelToken,
    /// `input.timeoutMessage ?? "Subagent timed out."` (`:404`).
    pub timeout_message: String,
    /// `input.stopMessage ?? "Subagent stopped by user."` (`:402`).
    pub stop_message: String,
    /// SUBA-141 — upstream's `input.onProcess` (`external-cli-runner.ts:348,399` @v0.71.0): told
    /// the process receipt once at spawn (pid, start, the two log paths) and again at close (exit,
    /// duration, byte counts), so a live reader can tail the logs while the process runs.
    pub on_process: Option<ProcessHook<'a>>,
}

/// SUBA-141 — the live process hook [`ExternalCliRunInput::on_process`] carries.
#[derive(Clone, Copy)]
pub struct ProcessHook<'a>(pub &'a (dyn Fn(&ExternalProcessStatus) + Send + Sync));

impl std::fmt::Debug for ProcessHook<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProcessHook(..)")
    }
}

impl ProcessHook<'_> {
    fn report(self, process: &ExternalProcessStatus) {
        (self.0)(process);
    }
}

/// The launch half the runner consumes: what to spawn and how to read it.
#[derive(Debug)]
pub struct ExternalCliProcessPlan {
    /// The binary to execute — the preflight-resolved path when there was one, else the command.
    pub program: PathBuf,
    /// The complete argv.
    pub args: Vec<String>,
    /// The child's environment, or `None` to inherit this process's.
    pub env: Option<std::collections::BTreeMap<String, String>>,
    /// The adapter's stream parser, when it has one.
    pub parser: Option<AdapterParser>,
    /// The bounded-stream ceilings.
    pub limits: StreamLimits,
    /// An adapter-owned final-output artifact, recorded on the receipt.
    pub final_output_path: Option<PathBuf>,
}

/// The two bounded stream logs one run writes, named by its FLAT step index (`:170-171`).
///
/// Public because every pre-spawn failure — including the ones raised by
/// [`super::run_external_cli`] before this module is entered at all — must publish a receipt that
/// names the same two paths a spawned run would have used.
#[must_use]
pub fn external_log_paths(log_dir: &Path, step_index: usize) -> (PathBuf, PathBuf) {
    (
        log_dir.join(format!("external-{step_index}.stdout.log")),
        log_dir.join(format!("external-{step_index}.stderr.log")),
    )
}

/// The receipt every pre-spawn failure publishes (`:212-213`): `exitCode: 1`, no signal, a
/// duration, and the two log paths, so a reader can see the run got far enough to have logs and
/// that there is nothing in them.
#[must_use]
pub fn pre_spawn_receipt(
    started_at: i64,
    stdout_path: &Path,
    stderr_path: &Path,
    final_output_path: Option<&Path>,
) -> ExternalProcessStatus {
    let ended_at = crate::time::now_epoch_millis();
    ExternalProcessStatus {
        started_at,
        ended_at: Some(ended_at),
        duration_ms: Some(ended_at - started_at),
        exit_code: Some(1),
        stdout_path: stdout_path.display().to_string(),
        stderr_path: stderr_path.display().to_string(),
        final_output_path: final_output_path.map(|path| path.display().to_string()),
        ..ExternalProcessStatus::default()
    }
}

/// The pre-spawn failure shape (`:211-224`): exit 1, the failure text, and a receipt that still
/// names the log paths so a caller can see there was nothing to read.
fn pre_spawn_outcome(
    error: String,
    started_at: i64,
    stdout_path: &Path,
    stderr_path: &Path,
    final_output_path: Option<&Path>,
) -> ExternalCliRunOutcome {
    ExternalCliRunOutcome {
        output: String::new(),
        exit_code: 1,
        error: Some(error),
        timed_out: false,
        stopped: false,
        process_signal: None,
        external_process: pre_spawn_receipt(
            started_at,
            stdout_path,
            stderr_path,
            final_output_path,
        ),
    }
}

/// Run one external CLI to completion.
///
/// `prompt` is the already-prepared delivery: its [`PreparedPrompt::stdin_payload`] decides whether
/// anything is written to stdin, and its `Drop` removes any temporary paths it created — including
/// on the pre-spawn error path below, which is the one upstream's `cleanupTemporaryPaths` is
/// easiest to forget on.
pub async fn run_external_cli_process(
    plan: ExternalCliProcessPlan,
    prompt: &PreparedPrompt,
    input: &ExternalCliRunInput<'_>,
) -> ExternalCliRunOutcome {
    run_external_cli_process_tracked(plan, prompt, input, None).await
}

/// [`run_external_cli_process`] with SUBA-131's activity evidence: every non-empty chunk on either
/// stream is fed to `activity` (pi `onExternalOutput`, `subagent-runner.ts:925-928` @ad11b7ab), and
/// while control is on a 1s tick re-derives the idle state through the tracker's git-probe gate
/// (pi's `activityTimer`, `:3240-3246`, driving `updateRunnerActivityState`, `:3156-3238`).
pub(crate) async fn run_external_cli_process_tracked(
    mut plan: ExternalCliProcessPlan,
    prompt: &PreparedPrompt,
    input: &ExternalCliRunInput<'_>,
    mut activity: Option<&mut ExternalActivityTracker>,
) -> ExternalCliRunOutcome {
    let started_at = crate::time::now_epoch_millis();
    let (stdout_path, stderr_path) = external_log_paths(&input.log_dir, input.step_index);
    if let Err(error) = std::fs::create_dir_all(&input.log_dir) {
        return pre_spawn_outcome(
            error.to_string(),
            started_at,
            &stdout_path,
            &stderr_path,
            plan.final_output_path.as_deref(),
        );
    }

    let mut command = tokio::process::Command::new(&plan.program);
    command.args(&plan.args);
    command.current_dir(&input.cwd);
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    if plan.env.is_none() {
        // SUBA-110: the inherited default drops git routing variables (pi
        // `external-cli-runner.ts:91` @v0.71.0); an adapter allowlist below is left as written.
        crate::spawn::git_env::omit_inherited_git_routing_env(command.as_std_mut());
    }
    if let Some(env) = &plan.env {
        // The ONE place this crate calls `env_clear`. `crate::spawn::ChildSpawnSpec` documents the
        // opposite rule for the native subagent child, and that rule is right there and wrong here:
        // a foreign CLI must see the adapter's allowlist projection and nothing else. See
        // [`super::env`] for the argument.
        command.env_clear();
        command.envs(env);
    }
    #[cfg(unix)]
    {
        // The child leads its own process group, so `crate::spawn::signal`'s ladder can signal
        // `kill(-pgid, …)` and reach the descendants the foreign agent spawned.
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return pre_spawn_outcome(
                error.to_string(),
                started_at,
                &stdout_path,
                &stderr_path,
                plan.final_output_path.as_deref(),
            );
        }
    };
    let pid = child.id();
    // `const initialProcess = { pid, startedAt, stdoutPath, stderrPath, finalOutputPath };
    // input.onProcess?.(initialProcess);` (`external-cli-runner.ts:340-348` @v0.71.0) — before any
    // output is read, so a reader sees the log paths from the first moment they can hold anything.
    let initial_process = ExternalProcessStatus {
        pid,
        started_at,
        stdout_path: stdout_path.display().to_string(),
        stderr_path: stderr_path.display().to_string(),
        final_output_path: plan
            .final_output_path
            .as_ref()
            .map(|path| path.display().to_string()),
        ..ExternalProcessStatus::default()
    };
    if let Some(hook) = input.on_process {
        hook.report(&initial_process);
    }

    let mut stdout_log = BoundedLog::create(&stdout_path, plan.limits.stdout_log_bytes);
    let mut stderr_log = BoundedLog::create(&stderr_path, plan.limits.stderr_log_bytes);
    let mut stdout_tail = ByteTail::new(MAX_OUTPUT_TAIL_BYTES);
    let mut stderr_tail = ByteTail::new(MAX_ERROR_TAIL_BYTES);
    let mut splitter = LineSplitter::new(plan.limits);
    let mut parser_error: Option<String> = None;

    // ORDER IS LOAD-BEARING: both drains start BEFORE anything is written to stdin, which is
    // upstream's own order — `child.stdout.on("data", …)`/`child.stderr.on("data", …)` are
    // registered at `external-cli-runner.ts:350-360` and `child.stdin.end(input.prompt)` only at
    // `:364`, so Node is draining both pipes while the prompt goes down the third.
    //
    // Writing the prompt first deadlocks the pair whenever the prompt exceeds the stdin pipe
    // buffer (64 KiB on Linux — `build_external_cli_prompt` concatenates the whole system-prompt
    // body and the task, so that is an ordinary size) AND the child writes enough to fill its own
    // stdout buffer before consuming all of stdin: the child blocks in `write`, this runner blocks
    // in `write_all`, and NEITHER the deadline arm nor the stop arm below can fire because the
    // select loop has not been entered yet. That is an unbounded hang no run-wide verb can
    // recover, which is why the delivery is its own task rather than a step before the loop.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(bool, Vec<u8>)>(64);
    if let Some(pipe) = child.stdout.take() {
        let tx = tx.clone();
        tokio::spawn(pump(pipe, tx, true));
    }
    if let Some(pipe) = child.stderr.take() {
        let tx = tx.clone();
        tokio::spawn(pump(pipe, tx, false));
    }
    drop(tx);
    tokio::spawn(deliver_prompt(
        child.stdin.take(),
        prompt.stdin_payload().map(str::to_owned),
    ));

    let mut exit: Option<std::process::ExitStatus> = None;
    let mut timed_out = false;
    let mut stopped = false;
    // Both pumps still alive-or-buffered. Goes false on the channel's close, which says the two
    // PIPES are done — it says nothing about the process, which may still be running.
    let mut streaming = true;
    // Upstream's `settled` (`external-cli-runner.ts:262`, set at `:378`): the child is REAPED, so
    // no run-ending verb may fire any more. Tracked separately from `exit` because `exit` is
    // `child.wait()`'s status and is left `None` when that call fails at the OS level — a reaped
    // child with no status is still reaped, and re-enabling the arms on it is the bug, not the fix.
    let mut reaped = false;
    let mut drain_deadline: Option<tokio::time::Instant> = None;
    // SUBA-131 — the activity tick, only while control is on (`if (controlConfig.enabled)
    // activityTimer = setInterval(..., 1000)`, `subagent-runner.ts:3240-3246` @ad11b7ab).
    // `interval_at`, not `interval`, for the same reason as `exec::drive_attempt`: tokio's first
    // `interval` tick completes immediately.
    let mut activity_tick = activity
        .as_deref()
        .is_some_and(ExternalActivityTracker::enabled)
        .then(|| {
            let period = std::time::Duration::from_millis(crate::exec::control::ACTIVITY_TICK_MS);
            tokio::time::interval_at(tokio::time::Instant::now() + period, period)
        });
    // The single in-flight git fingerprint probe, and the token that ends it. A child of the run's
    // stop token (pi probes under `runStopSignal`), cancelled on its own after the loop: dropping
    // a live `run_bounded_argv` would kill only the git leader (`kill_on_drop`), not its group.
    let probe_token = input.stop.child_token();
    let mut probe: Option<ProbeFuture> = None;

    // ARM ORDER AND LOOP CONDITION ARE BOTH LOAD-BEARING (SUBA-095). Upstream's two run-ending
    // verbs are event-loop callbacks — `input.registerTimeout?.(() => terminate("timeout"))` and
    // `input.registerStop?.(() => terminate("stop"))` (`external-cli-runner.ts:361-362`) — so they
    // fire regardless of stream state, and only `child.once("close")` (`:377`) settles the run.
    // Two things are needed to hold that here:
    //
    // * The loop runs until the child is REAPED, not until the pipes end. `rx` closes when both
    //   pumps see `Ok(0)`, which is independent of process exit: a child that closes stdout and
    //   stderr and keeps running made `recv()` permanently ready with `None`, and breaking on that
    //   left the run settling on an unguarded `child.wait()` — an await with no deadline arm and
    //   no stop arm, for as long as the child chose to live. EOF now only lowers `streaming`.
    // * `biased` short-circuits on the first ready branch, so whichever arm is polled first can
    //   starve every arm below it. The chunk arm therefore goes LAST: a child that never stops
    //   writing keeps `recv()` ready at every poll, and with it first neither the deadline arm nor
    //   the stop arm was polled AT ALL for as long as the stream ran. Chunk delivery is not more
    //   urgent than the two verbs that end the run, and it is the pumps' own channel back-pressure
    //   that bounds memory, not this loop's priority. The exit arm keeps the first slot for the
    //   race the module note above describes; the arms above `recv()` are each ready at most once
    //   (the exit arm and the two verbs are all disabled by `reaped`, and the drain arm breaks), so
    //   none of them can starve the stream in turn.
    // * NEITHER VERB MAY FIRE ON A REAPED CHILD. That is upstream's `terminate`'s own first line —
    //   `if (settled || timedOut || stopped || parserError) return;` (`:262`) — and without it the
    //   post-exit drain window is a live hazard: the loop keeps running while the pumps' backlog is
    //   consumed, and with the verbs polled ABOVE the chunk arm a stop (or an elapsed deadline)
    //   landing in that window would set `stopped`/`timed_out`, re-run the terminate ladder on a
    //   corpse, and report `exit_code: 1` + "Subagent stopped by user." for a run that COMPLETED.
    //   `reaped` is the gate; the exit arm arms `drain_deadline` on its way through so that window
    //   is bounded rather than merely quiet — a grandchild that inherited the pipes keeps them open
    //   for as long as it likes, and upstream's `close` (`:377`), which waits for exactly that, is
    //   the one place upstream itself can hang. cyrup does not follow it there.
    // * SUBA-131's two activity arms sit BELOW the verbs and ABOVE the chunk arm, both gated on
    //   `!reaped`: the tick is ready at most once a second and a probe completes at most once per
    //   probe, so neither can starve the stream, and a chatty child cannot starve the tick. A probe
    //   that completes after the reap is dropped (upstream's `status !== "running"` return,
    //   `subagent-runner.ts:3187` @ad11b7ab).
    while streaming || !reaped {
        let deadline = input.deadline;
        tokio::select! {
            biased;
            status = cyrup_core::child_exit::child_exit(child.wait()), if !reaped => {
                reaped = true;
                exit = status.ok();
                drain_deadline.get_or_insert_with(|| {
                    tokio::time::Instant::now() + crate::spawn::signal::TIMEOUT_SIGTERM_GRACE
                });
            }
            () = wait_until(deadline), if !reaped => {
                timed_out = true;
                // The ladder returns only once the process is CONFIRMED gone, so this is a reap.
                reaped = true;
                exit = crate::spawn::signal::terminate_on_timeout(&mut child).await.ok();
                drain_deadline = Some(tokio::time::Instant::now() + crate::spawn::signal::TIMEOUT_SIGTERM_GRACE);
            }
            () = input.stop.cancelled(), if !reaped => {
                stopped = true;
                reaped = true;
                exit = crate::spawn::signal::terminate_on_timeout(&mut child).await.ok();
                drain_deadline = Some(tokio::time::Instant::now() + crate::spawn::signal::TIMEOUT_SIGTERM_GRACE);
            }
            () = wait_until(drain_deadline), if drain_deadline.is_some() => {
                // A descendant that escaped the group can still hold the pipes open; this arm is
                // what makes sure it can never be the thing that hangs the orchestrator.
                break;
            }
            () = tick_once(&mut activity_tick), if !reaped && activity_tick.is_some() => {
                if let Some(tracker) = activity.as_deref_mut()
                    && let TickAction::StartProbe { cwd } =
                        tracker.on_tick(crate::time::now_epoch_millis())
                {
                    probe = Some(Box::pin(read_git_fingerprint(cwd, probe_token.clone(), None)));
                }
            }
            read = poll_probe(&mut probe), if !reaped && probe.is_some() => {
                if let Some(tracker) = activity.as_deref_mut() {
                    tracker.on_probe_result(crate::time::now_epoch_millis(), read);
                }
            }
            chunk = rx.recv(), if streaming => {
                let Some((is_stdout, bytes)) = chunk else {
                    streaming = false;
                    continue;
                };
                // SUBA-131 — `if (chunk.length > 0) ctx.onExternalStreamActivity?.()`, for BOTH
                // streams (`subagent-runner.ts:925-928,947-948` @ad11b7ab).
                if let Some(tracker) = activity.as_deref_mut() {
                    tracker.on_chunk(bytes.len(), crate::time::now_epoch_millis());
                }
                if is_stdout {
                    if plan.parser.is_some() && parser_error.is_none() {
                        feed_parser(&mut splitter, plan.parser.as_mut(), &bytes, &mut parser_error);
                        // `failParser` tears the process TREE down the moment a JSONL protocol
                        // violation is seen (`external-cli-runner.ts:266-272` @v0.64.0) rather than
                        // letting a misbehaving CLI run on to its own exit or to the deadline.
                        // Unlike the deadline and stop arms this sets neither `timed_out` nor
                        // `stopped`: the failure precedence at the bottom of this function reports
                        // the PARSER error.
                        //
                        // [CYRUP-DELTA] the `!reaped` conjunct is cyrup's, not upstream's.
                        // Upstream's `failParser` (`:266-272`) is guarded ONLY by
                        // `if (parserError) return;` at `:268` and calls
                        // `terminateExternalProcessTree` at `:271` even after the child is settled;
                        // it is `terminate` (`:261-266`), the deadline/stop verb, that carries
                        // `settled` in its guard. Killing a corpse is harmless in Node, where the
                        // termination result is discarded. Here the ladder RETURNS the exit status
                        // and `exit` is what the receipt reports, so re-running it on a reaped
                        // child would overwrite the real status with the corpse's.
                        if parser_error.is_some() && !reaped {
                            reaped = true;
                            exit = crate::spawn::signal::terminate_on_timeout(&mut child).await.ok();
                            drain_deadline = Some(tokio::time::Instant::now() + crate::spawn::signal::TIMEOUT_SIGTERM_GRACE);
                        }
                    }
                    stdout_log.push(&bytes);
                    stdout_tail.push(&bytes);
                } else {
                    stderr_log.push(&bytes);
                    stderr_tail.push(&bytes);
                }
            }
        }
    }

    if let Some(in_flight) = probe.take() {
        // Settled: the result no longer matters, but the git group must be confirm-reaped.
        probe_token.cancel();
        let _ = in_flight.await;
    }

    if exit.is_none() {
        // Reached only when the child was never observed to exit cleanly: either the drain-deadline
        // `break` fired (with the terminate ladder already returned — and that ladder returns only
        // once the process is CONFIRMED reaped), or `wait` itself failed at the OS level. Bounded
        // either way: nothing after the loop is allowed to outlive the verbs that ended the run.
        exit = tokio::time::timeout(
            crate::spawn::signal::TIMEOUT_SIGTERM_GRACE,
            cyrup_core::child_exit::child_exit(child.wait()),
        )
        .await
        .ok()
        .and_then(Result::ok);
    }

    // `stdout.once("end")` (`:367-376`): flush the trailing line, then settle the parser.
    let mut parser_terminal: Option<ParserTerminal> = None;
    if let Some(parser) = plan.parser.as_mut()
        && parser_error.is_none()
    {
        for event in splitter.finish() {
            apply_line_event(parser, event, &mut parser_error);
        }
        if parser_error.is_none() {
            parser_terminal = parser.finish();
            parser_error = match &parser_terminal {
                None => Some("External CLI parser did not produce a terminal state.".to_string()),
                Some(terminal)
                    if terminal
                        .output
                        .as_ref()
                        .is_some_and(|output| output.len() > plan.limits.parser_output_bytes) =>
                {
                    Some("External CLI parser terminal output exceeded its byte limit.".to_string())
                }
                Some(terminal)
                    if terminal
                        .error
                        .as_ref()
                        .is_some_and(|error| error.len() > MAX_PARSER_ERROR_BYTES) =>
                {
                    Some("External CLI parser terminal error exceeded its byte limit.".to_string())
                }
                Some(_) => None,
            };
        }
    }

    let ended_at = crate::time::now_epoch_millis();
    let exit_code = exit.as_ref().and_then(std::process::ExitStatus::code);
    let process_signal = exit.as_ref().and_then(signal_name);
    let stderr_text = stderr_tail.text().trim().to_string();

    // `:400-405` — the failure precedence, exactly: stop, then timeout, then a parser failure, then
    // a non-zero exit explained by stderr.
    let parser_failure = parser_error.clone().or_else(|| {
        parser_terminal.as_ref().and_then(|terminal| {
            (!terminal.completed).then(|| {
                terminal
                    .error
                    .clone()
                    .unwrap_or_else(|| "External CLI parser reported terminal failure.".to_string())
            })
        })
    });
    let error = if stopped {
        Some(input.stop_message.clone())
    } else if timed_out {
        Some(input.timeout_message.clone())
    } else if let Some(failure) = parser_failure.clone() {
        Some(failure)
    } else if exit_code == Some(0) {
        None
    } else if stderr_text.is_empty() {
        Some(format!(
            "External CLI exited with code {}.",
            exit_code.map_or_else(|| "null".to_string(), |code| code.to_string())
        ))
    } else {
        Some(stderr_text)
    };

    // `:408` — the parser's terminal output is delivered ONLY when it completed AND no parser error
    // was raised; otherwise the raw stdout tail is what the caller sees.
    let output = match (&parser_error, &parser_terminal) {
        (None, Some(terminal)) if terminal.completed => terminal.output.clone().unwrap_or_default(),
        _ => stdout_tail.text(),
    };

    // `input.onProcess?.(externalProcess)` at close (`external-cli-runner.ts:386-399`).
    let external_process = ExternalProcessStatus {
        ended_at: Some(ended_at),
        duration_ms: Some(ended_at - started_at),
        exit_code,
        process_signal: process_signal.clone(),
        stdout_bytes: Some(stdout_log.total()),
        stderr_bytes: Some(stderr_log.total()),
        stdout_truncated: stdout_log.truncated(),
        stderr_truncated: stderr_log.truncated(),
        ..initial_process
    };
    if let Some(hook) = input.on_process {
        hook.report(&external_process);
    }

    ExternalCliRunOutcome {
        output: output.trim().to_string(),
        // `:409` — a timeout, a stop or a parser failure is exit 1 regardless of what the process
        // itself reported.
        exit_code: if timed_out || stopped || parser_failure.is_some() {
            1
        } else {
            exit_code.unwrap_or(1)
        },
        error,
        timed_out,
        stopped,
        process_signal,
        external_process,
    }
}

/// `parseChunk` (`:314-329`) plus the per-line dispatch at `:273-288`.
fn feed_parser(
    splitter: &mut LineSplitter,
    parser: Option<&mut AdapterParser>,
    bytes: &[u8],
    parser_error: &mut Option<String>,
) {
    let Some(parser) = parser else { return };
    for event in splitter.push(bytes) {
        apply_line_event(parser, event, parser_error);
        if parser_error.is_some() {
            return;
        }
    }
}

fn apply_line_event(
    parser: &mut AdapterParser,
    event: LineEvent,
    parser_error: &mut Option<String>,
) {
    if parser_error.is_some() {
        return;
    }
    match event {
        LineEvent::Line(line) => {
            // A blank line between events is not an event; upstream's `JSON.parse("")` would throw,
            // but its splitter never hands one over because a `\n\n` yields an empty pending line
            // that `parseLine` receives as `""` — which IS a malformed-JSONL failure upstream.
            if let Err(error) = parser.parse_line(&line) {
                *parser_error = Some(error);
            }
        }
        LineEvent::Oversized {
            prefix,
            byte_length,
        } => {
            if parser.skip_oversized_line(&prefix, byte_length).is_none() {
                *parser_error =
                    Some("External CLI parser line exceeded its byte limit.".to_string());
            }
        }
        LineEvent::Failed(error) => *parser_error = Some(error),
    }
}

/// Deliver the prompt down stdin and close it (`external-cli-runner.ts:363-364`).
///
/// Owns the pipe outright and runs on its own task, so it closes stdin as soon as the write
/// settles no matter what the run loop does — including when the loop breaks first, which is what
/// keeps a half-written prompt from holding the child's stdin open past the loop.
///
/// A write failure is swallowed for the same reason upstream installs a no-op `stdin.on("error")`
/// (`:363`): a one-shot CLI that exits before reading its input is a normal outcome, not a runner
/// failure.
async fn deliver_prompt(stdin: Option<tokio::process::ChildStdin>, payload: Option<String>) {
    let Some(mut stdin) = stdin else { return };
    if let Some(payload) = payload {
        let _ = stdin.write_all(payload.as_bytes()).await;
    }
    let _ = stdin.shutdown().await;
}

/// The run loop's in-flight git probe (SUBA-131).
type ProbeFuture = std::pin::Pin<Box<dyn std::future::Future<Output = FingerprintRead> + Send>>;

/// One activity tick, or never when there is no tick.
async fn tick_once(tick: &mut Option<tokio::time::Interval>) {
    match tick.as_mut() {
        Some(tick) => {
            tick.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Await the in-flight probe and empty its slot; pends forever when there is none (the `select!`
/// guard never polls it then).
async fn poll_probe(slot: &mut Option<ProbeFuture>) -> FingerprintRead {
    let read = match slot.as_mut() {
        Some(probe) => probe.await,
        None => std::future::pending().await,
    };
    *slot = None;
    read
}

/// A future that resolves at `deadline`, or never when there is none.
async fn wait_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Read a pipe into the shared chunk channel, tagging stdout as `true`.
async fn pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut pipe: R,
    tx: tokio::sync::mpsc::Sender<(bool, Vec<u8>)>,
    is_stdout: bool,
) {
    use tokio::io::AsyncReadExt;
    let mut buffer = [0_u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let chunk = buffer.get(..read).unwrap_or_default().to_vec();
                if tx.send((is_stdout, chunk)).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(unix)]
fn signal_name(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    crate::spawn::signal::signal_name_of(status)
        .map(ToString::to_string)
        .or_else(|| status.signal().map(|signal| format!("SIG{signal}")))
}

#[cfg(not(unix))]
fn signal_name(_status: &std::process::ExitStatus) -> Option<String> {
    None
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use crate::exec::external_cli::adapters::{AdapterParser, claude_code::ClaudeCodeParser};
    use crate::exec::external_cli::prompt::PromptDelivery;

    fn script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-cli.sh");
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn plan(program: PathBuf, parser: Option<AdapterParser>) -> ExternalCliProcessPlan {
        ExternalCliProcessPlan {
            program,
            args: Vec::new(),
            env: None,
            parser,
            limits: StreamLimits::default(),
            final_output_path: None,
        }
    }

    fn input<'a>(dir: &Path, stop: &'a cyrup_core::CancelToken) -> ExternalCliRunInput<'a> {
        ExternalCliRunInput {
            cwd: dir.to_path_buf(),
            log_dir: dir.join("logs"),
            step_index: 0,
            deadline: None,
            stop,
            timeout_message: "Subagent timed out.".to_string(),
            stop_message: "Subagent stopped by user.".to_string(),
            on_process: None,
        }
    }

    /// The prompt goes down stdin, the streams are logged and tailed, and the receipt carries the
    /// TRUE byte totals (`external-cli-runner.ts:363-364`, `:393-396`).
    #[cfg(unix)]
    #[tokio::test]
    async fn the_prompt_reaches_stdin_and_both_streams_are_logged() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(dir.path(), "#!/bin/sh\ncat\necho 'diagnostic' >&2\n");
        let prepared = PromptDelivery::Stdin.prepare("hello foreign cli").unwrap();
        let stop = cyrup_core::CancelToken::new();
        let outcome =
            run_external_cli_process(plan(program, None), &prepared, &input(dir.path(), &stop))
                .await;

        assert_eq!(outcome.exit_code, 0, "{outcome:?}");
        assert_eq!(outcome.output, "hello foreign cli");
        assert_eq!(outcome.error, None);
        assert!(!outcome.timed_out && !outcome.stopped);
        let process = &outcome.external_process;
        assert_eq!(process.stdout_bytes, Some(17));
        assert_eq!(process.stderr_bytes, Some(11));
        assert!(!process.stdout_truncated);
        assert_eq!(
            std::fs::read_to_string(&process.stdout_path).unwrap(),
            "hello foreign cli"
        );
        assert_eq!(
            std::fs::read_to_string(&process.stderr_path).unwrap(),
            "diagnostic\n"
        );
    }

    /// A non-zero exit is diagnosed by the process's own stderr (`:405`), and a clean exit with no
    /// stderr gets the code sentence instead.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_non_zero_exit_is_diagnosed_by_stderr_then_by_its_code() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(dir.path(), "#!/bin/sh\necho 'it broke' >&2\nexit 4\n");
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let outcome =
            run_external_cli_process(plan(program, None), &prepared, &input(dir.path(), &stop))
                .await;
        assert_eq!(outcome.exit_code, 4);
        assert_eq!(outcome.error.as_deref(), Some("it broke"));

        let dir2 = tempfile::tempdir().unwrap();
        let program = script(dir2.path(), "#!/bin/sh\nexit 7\n");
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let outcome =
            run_external_cli_process(plan(program, None), &prepared, &input(dir2.path(), &stop))
                .await;
        assert_eq!(
            outcome.error.as_deref(),
            Some("External CLI exited with code 7.")
        );
    }

    /// The parser's terminal output is what the caller receives, not the raw stdout tail (`:408`).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_jsonl_parser_terminal_output_replaces_the_raw_stdout_tail() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(
            dir.path(),
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"system\"}' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"the answer\"}'\n",
        );
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let outcome = run_external_cli_process(
            plan(
                program,
                Some(AdapterParser::ClaudeCode(ClaudeCodeParser::new())),
            ),
            &prepared,
            &input(dir.path(), &stop),
        )
        .await;
        assert_eq!(outcome.exit_code, 0, "{outcome:?}");
        assert_eq!(outcome.output, "the answer");
        assert_eq!(outcome.error, None);
    }

    /// A parser protocol failure is exit 1 with the parser's own message, whatever the process
    /// exited with (`:400`, `:409`).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_parser_protocol_failure_fails_the_run_at_exit_one() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(
            dir.path(),
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' 'not json'\n",
        );
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let outcome = run_external_cli_process(
            plan(
                program,
                Some(AdapterParser::ClaudeCode(ClaudeCodeParser::new())),
            ),
            &prepared,
            &input(dir.path(), &stop),
        )
        .await;
        assert_eq!(outcome.exit_code, 1, "{outcome:?}");
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .starts_with("Claude Code emitted malformed JSONL:"),
            "{outcome:?}"
        );
    }

    /// SUBA-074 review fix — a parser protocol violation TEARS THE PROCESS DOWN at the violation
    /// (`failParser` -> `terminateExternalProcessTree`, `external-cli-runner.ts:267-272`) instead
    /// of draining a misbehaving CLI to its own exit or to the deadline.
    ///
    /// The script emits one bad line and then sleeps for a minute with no deadline set, so the
    /// only thing that can end this run inside the assertion's wall clock is the teardown.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_parser_protocol_violation_tears_the_process_down_at_the_violation() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(
            dir.path(),
            "#!/bin/sh\nprintf '%s\\n' 'not json'\nsleep 60 &\nwait\n",
        );
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            run_external_cli_process(
                plan(
                    program,
                    Some(AdapterParser::ClaudeCode(ClaudeCodeParser::new())),
                ),
                &prepared,
                &input(dir.path(), &stop),
            ),
        )
        .await
        .expect("the parser failure must end the run, not wait for a 60s sleep");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(outcome.exit_code, 1, "{outcome:?}");
        // Neither run-wide verb fired: this is a PARSER failure and reports as one (`:400-405`).
        assert!(!outcome.timed_out && !outcome.stopped, "{outcome:?}");
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .starts_with("Claude Code emitted malformed JSONL:"),
            "{outcome:?}"
        );
    }

    /// SUBA-074 review fix, THE blocking one — a prompt larger than the stdin pipe must not
    /// deadlock against a child that writes before it reads.
    ///
    /// Upstream registers `child.stdout.on("data", …)`/`child.stderr.on("data", …)` at
    /// `external-cli-runner.ts:350-360` and only then does `child.stdin.end(input.prompt)` at
    /// `:364`, so Node drains both pipes while the prompt goes down the third. cyrup wrote the
    /// prompt to completion BEFORE creating the pumps and before entering the select loop: with a
    /// prompt over the 64 KiB pipe buffer and a child that fills its own stdout buffer first, the
    /// two sides blocked on each other and NEITHER the deadline arm nor the stop arm could fire,
    /// because the loop that owns them had not been entered. This test hangs forever against that
    /// order, which is why it is wrapped in a wall-clock bound.
    ///
    /// The child echoes 128 KiB before reading a byte, then reports the stdin byte count, so the
    /// assertion also proves the WHOLE prompt was delivered rather than just enough of it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_prompt_larger_than_the_stdin_pipe_does_not_deadlock_a_child_that_writes_first() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(
            dir.path(),
            "#!/bin/sh\nhead -c 131072 /dev/zero | tr '\\000' 'x'\necho\nwc -c\n",
        );
        let prompt = "p".repeat(256 * 1024);
        let prepared = PromptDelivery::Stdin.prepare(&prompt).unwrap();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_external_cli_process(plan(program, None), &prepared, &input(dir.path(), &stop)),
        )
        .await
        .expect("writing the prompt must not deadlock against the child's own stdout");

        assert_eq!(outcome.exit_code, 0, "{outcome:?}");
        assert_eq!(outcome.error, None, "{outcome:?}");
        let last = outcome
            .output
            .lines()
            .next_back()
            .unwrap_or_default()
            .trim();
        assert_eq!(
            last,
            prompt.len().to_string(),
            "the child must have read the WHOLE prompt: {last}"
        );
    }

    /// SUBA-095 path 1 — a child that EOFs BOTH pipes and then keeps running must still settle at
    /// its own deadline.
    ///
    /// `rx` closes when both pumps see `Ok(0)`, which is independent of process exit: a child that
    /// closes stdout and stderr and goes on running (a CLI that closes stdio after its final
    /// `result` event and then flushes telemetry) made `rx.recv()` permanently ready with `None`,
    /// so the loop broke out with no exit status and settled on an UNGUARDED `child.wait()` —
    /// an await with no deadline arm and no stop arm, for as long as the child chose to live.
    /// Upstream cannot reach that state: `registerTimeout`/`registerStop`
    /// (`external-cli-runner.ts:361-362` @v0.64.0) are event-loop callbacks that fire regardless of
    /// stream state, and only `child.once("close")` (`:377`) settles the run.
    ///
    /// The script closes both pipes and sleeps far past the wall-clock bound, so the only thing
    /// that can end this run inside it is the deadline.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_eofs_both_pipes_without_exiting_still_hits_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(dir.path(), "#!/bin/sh\nexec 1>&- 2>&-\nsleep 30\n");
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let mut timed = input(dir.path(), &stop);
        timed.deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_millis(200));
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_external_cli_process(plan(program, None), &prepared, &timed),
        )
        .await
        .expect("the deadline must reach a child that closed its pipes and kept running");

        assert!(outcome.timed_out, "{outcome:?}");
        assert!(!outcome.stopped, "{outcome:?}");
        assert_eq!(outcome.exit_code, 1, "{outcome:?}");
        assert_eq!(outcome.error.as_deref(), Some("Subagent timed out."));
    }

    /// SUBA-095 path 1, the stop half — the same child, ended by an explicit stop instead.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_eofs_both_pipes_without_exiting_still_honours_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(dir.path(), "#!/bin/sh\nexec 1>&- 2>&-\nsleep 30\n");
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let stop = cyrup_core::CancelToken::new();
        let stopper = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            stopper.cancel();
        });
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_external_cli_process(plan(program, None), &prepared, &input(dir.path(), &stop)),
        )
        .await
        .expect("a stop must reach a child that closed its pipes and kept running");

        assert!(outcome.stopped, "{outcome:?}");
        assert_eq!(outcome.exit_code, 1, "{outcome:?}");
        assert_eq!(outcome.error.as_deref(), Some("Subagent stopped by user."));
    }

    /// SUBA-095 path 2 — a stop must be honoured while the child streams output without pause.
    ///
    /// `biased` short-circuits on the first ready branch, so with `rx.recv()` polled first a chunk
    /// that is always ready meant the deadline arm and the stop arm were never polled AT ALL. The
    /// child here streams JSONL faster than the parser can consume it, which keeps the 64-slot
    /// channel full for the whole run; upstream's two callbacks are not on the stream's path at all
    /// (`external-cli-runner.ts:361-362` @v0.64.0).
    ///
    /// A multi-threaded runtime is what makes the starvation observable — and it is also what
    /// cyrup runs on: with the pump on another worker the channel is refilled while this loop
    /// spins, so `recv()` never once returns `Pending` for the other arms to be reached through.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_is_honoured_while_the_child_streams_output_without_pause() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(
            dir.path(),
            // No `timeout` around it, which macOS does not have: `yes` ends with its reader.
            "#!/bin/sh\nexec yes '{\"type\":\"system\"}'\n",
        );
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let stop = cyrup_core::CancelToken::new();
        let stopper = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            stopper.cancel();
        });
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_external_cli_process(
                plan(
                    program,
                    Some(AdapterParser::ClaudeCode(ClaudeCodeParser::new())),
                ),
                &prepared,
                &input(dir.path(), &stop),
            ),
        )
        .await
        .expect("a stop must not be starved by a child that never stops writing");

        assert!(outcome.stopped, "{outcome:?}");
        assert_eq!(outcome.exit_code, 1, "{outcome:?}");
        assert_eq!(outcome.error.as_deref(), Some("Subagent stopped by user."));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the stop must be honoured promptly, not after the stream ends: {:?}",
            started.elapsed()
        );
    }

    /// SUBA-095 review fix — a stop that lands AFTER the child has been reaped reports the child's
    /// own exit, not "stopped".
    ///
    /// This is upstream's `terminate`'s own first line, `if (settled || timedOut || stopped ||
    /// parserError) return;` (`external-cli-runner.ts:262` @v0.64.0), where `settled` is set by
    /// `child.once("close")` (`:378`). Without it in cyrup the post-exit drain window is live: the
    /// loop runs until the PIPES end as well as the process, and the stop arm is polled above the
    /// chunk arm, so a stop arriving while a grandchild still holds stdout open turned a completed
    /// run into `exit_code: 1` + "Subagent stopped by user.".
    ///
    /// The script makes that window wide and deterministic instead of racing a 64-slot backlog: the
    /// shell exits 7 at once while a background `sleep` it spawned keeps the inherited stdout and
    /// stderr pipes open, so the loop is still draining a second later, which is when the stop
    /// fires. The run then ends on the drain deadline the exit arm arms — the pipes are a
    /// grandchild's to close, and upstream's `close` waits for them forever.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_that_lands_after_the_child_exits_reports_the_childs_own_exit() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(dir.path(), "#!/bin/sh\nsleep 3 &\nexit 7\n");
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let stop = cyrup_core::CancelToken::new();
        let stopper = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            stopper.cancel();
        });
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_external_cli_process(plan(program, None), &prepared, &input(dir.path(), &stop)),
        )
        .await
        .expect("the post-exit drain must be bounded by the drain deadline");

        assert!(
            !outcome.stopped,
            "a run whose child had already exited is not a stopped run: {outcome:?}"
        );
        assert!(!outcome.timed_out, "{outcome:?}");
        assert_eq!(outcome.exit_code, 7, "{outcome:?}");
        assert_eq!(
            outcome.error.as_deref(),
            Some("External CLI exited with code 7.")
        );
    }

    /// SUBA-095 review fix, the deadline half — the same reaped child, with the run's own deadline
    /// elapsing inside the drain window instead of a stop. `terminate("timeout")` is guarded by the
    /// same `settled` (`external-cli-runner.ts:262` @v0.64.0).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_deadline_that_elapses_after_the_child_exits_reports_the_childs_own_exit() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(dir.path(), "#!/bin/sh\nsleep 3 &\nexit 7\n");
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let mut timed = input(dir.path(), &stop);
        timed.deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_millis(100));
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_external_cli_process(plan(program, None), &prepared, &timed),
        )
        .await
        .expect("the post-exit drain must be bounded by the drain deadline");

        assert!(
            !outcome.timed_out,
            "a run whose child had already exited did not time out: {outcome:?}"
        );
        assert!(!outcome.stopped, "{outcome:?}");
        assert_eq!(outcome.exit_code, 7, "{outcome:?}");
    }

    /// A run past its deadline is torn down and reported as a TIMEOUT, and one whose stop token
    /// fires is reported as STOPPED — both at exit 1, with upstream's own messages (`:401-404`).
    /// The teardown targets the child's process GROUP, so a descendant it spawned dies with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_deadline_and_a_stop_each_tear_down_the_process_tree() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(dir.path(), "#!/bin/sh\nsleep 60 &\nwait\n");
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let mut timed = input(dir.path(), &stop);
        timed.deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_millis(150));
        let outcome = run_external_cli_process(plan(program, None), &prepared, &timed).await;
        assert!(outcome.timed_out, "{outcome:?}");
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.error.as_deref(), Some("Subagent timed out."));

        let dir2 = tempfile::tempdir().unwrap();
        let program = script(dir2.path(), "#!/bin/sh\nsleep 60 &\nwait\n");
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let stop2 = cyrup_core::CancelToken::new();
        let stopper = stop2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            stopper.cancel();
        });
        let outcome =
            run_external_cli_process(plan(program, None), &prepared, &input(dir2.path(), &stop2))
                .await;
        assert!(outcome.stopped, "{outcome:?}");
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.error.as_deref(), Some("Subagent stopped by user."));
    }

    /// A binary that cannot be spawned settles the run at exit 1 WITHOUT a process, and the receipt
    /// still names the log paths (`:211-224`).
    #[tokio::test]
    async fn an_unspawnable_binary_settles_the_run_without_a_process() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let outcome = run_external_cli_process(
            plan(dir.path().join("does-not-exist"), None),
            &prepared,
            &input(dir.path(), &stop),
        )
        .await;
        assert_eq!(outcome.exit_code, 1);
        assert!(outcome.error.is_some());
        assert_eq!(outcome.external_process.pid, None);
        assert!(
            outcome
                .external_process
                .stdout_path
                .ends_with(".stdout.log")
        );
    }

    /// The stream log stops at its cap while the receipt still reports the TRUE total and flags the
    /// truncation (`:126-136`, `:393-396`).
    #[cfg(unix)]
    #[tokio::test]
    async fn an_oversized_stream_is_logged_up_to_its_cap_and_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let stop = cyrup_core::CancelToken::new();
        let program = script(
            dir.path(),
            "#!/bin/sh\ncat >/dev/null\nfor i in 1 2 3 4 5 6 7 8; do printf 'aaaaaaaaaa'; done\n",
        );
        let prepared = PromptDelivery::Stdin.prepare("x").unwrap();
        let mut process_plan = plan(program, None);
        process_plan.limits =
            StreamLimits::narrowed(Some(16), None, None, None, None).expect("narrowed");
        let outcome =
            run_external_cli_process(process_plan, &prepared, &input(dir.path(), &stop)).await;
        assert_eq!(outcome.external_process.stdout_bytes, Some(80));
        assert!(outcome.external_process.stdout_truncated);
        assert_eq!(
            std::fs::read(&outcome.external_process.stdout_path)
                .unwrap()
                .len(),
            16
        );
        assert_eq!(
            outcome.output.len(),
            80,
            "the delivered output comes from the TAIL, which is bounded separately"
        );
    }
}
