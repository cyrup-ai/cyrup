//! Stale-run liveness reconciliation (func-SA §5.4 R-SA-088..092; arch-SA §6.5).
//!
//! This module is the SOLE place the grace-window/staleness-threshold *decision* logic that
//! consumes [`RunStatus::started_at`]/[`RunStatus::last_update`] lives (see `background/mod.rs`'s
//! own module docs, which explicitly defer this here). Every other subsystem that needs to know
//! "is this run actually still alive" — `status`/`interrupt`/`resume`/`append-step` control
//! handlers (R-SA-079, later phase's `background/control.rs`), the orchestrator's shared poller
//! (R-SA-093, later phase's `background/tracker.rs`) — calls [`reconcile`], never re-derives this
//! algorithm.
//!
//! # The algorithm (R-SA-088, verbatim sequencing)
//!
//! Given a run id (resolved to its [`crate::background::RunPaths`]):
//!
//! 1. **If a [`ResultFile`] exists on disk, it is ALWAYS authoritative.** Read it, and if
//!    `status.json` still claims a non-terminal state, repair `status.json` from the result file's
//!    own `state` and write the repair back atomically. Return the (possibly just-repaired)
//!    status. This is a one-way street: the result file is never re-derived from `status.json`,
//!    only the reverse (R-SA-077's "readers MUST treat presence of the `ResultFile` as
//!    authoritative over a stale/contradictory `status.json`").
//! 2. **Else if `status.json` is absent entirely**, and we are still within the short spawn grace
//!    window (R-SA-090, target ~1000ms) after the confirmed hop-1 spawn, synthesize and return a
//!    provisional `Queued` status ([`RunStatus::provisional`]-shaped) rather than declaring the run
//!    failed — the detached runner may simply not have gotten around to writing its own first
//!    `status.json` yet. Outside the grace window with still no file on disk, the run is treated as
//!    failed (the spawn itself must be considered lost).
//! 3. **Else if `status.json` exists but does not claim `Running` with a numeric pid** (i.e. it is
//!    `Queued`, `Paused`, or already terminal), there is nothing to reconcile — return it unchanged.
//!    A `Paused` run is a soft, resumable, deliberately non-terminal state (R-SA-084) that
//!    reconciliation must not disturb on its own; a `Queued` run with no pid yet has nothing to
//!    probe.
//! 4. **Else (`status.json` claims `Running` with a numeric pid)**, classify the pid's liveness via
//!    a real zero-signal probe ([`check_pid_liveness`], R-SA-089's three-outcome classification):
//!    - **Dead** (`ESRCH`): the runner process is gone but never got to write a terminal status —
//!      synthesize a failure (R-SA-092) and write both files.
//!    - **Alive or Unknown, but `last_update` has not advanced for longer than `stale_after`**
//!      (R-SA-091, target 24h): OS pid reuse makes indefinite "alive" trust unsound past this
//!      threshold — synthesize a failure (R-SA-092) and write both files, exactly as for `Dead`.
//!    - **Alive or Unknown, still within the staleness threshold**: the run is presumed genuinely
//!      still in progress — return `status.json` unmodified.
//!
//! # The reconciler stamps `status.processTerminal` on BOTH of its repair paths
//!
//! Steps 1 and 4 each write a record besides the repaired state, and they are the ONLY producers
//! of two of [`ProcessTerminalReason`]'s ten arms (pi `stale-run-reconciler.ts:186-188` and
//! `:248-250`). Step 1's is `observer-unavailable` — the result file proves the RUN ended and
//! says nothing about its processes, and the runner that would have proved that never reached its
//! own close. Step 4's is `stale-repair` — this reconciler declaring a run failed off a pid probe,
//! with no result file and no proof. Both go through
//! [`stamp_reconciled_process_terminal`], which reproduces upstream's gate: only an ABSENT overlay
//! or the launch's `pending` placeholder is replaced, so a repair pass can never overwrite a
//! verdict `finalize_process_terminal` already reached. Without this, `debug.run` would print
//! `Status process terminal: missing` for a crashed run where pi prints the reason.
//!
//! `Unknown` (a permission-denied-class probe failure, e.g. under sandboxing) is deliberately
//! treated identically to `Alive` for staleness purposes — R-SA-089 is explicit that "Unknown MUST
//! NOT be treated as dead": a probe that cannot confirm liveness is not evidence of death, only of
//! an inconclusive check, so it only tips over into a synthesized failure via the SAME staleness
//! path `Alive` does, never immediately.
//!
//! # The start-identity rung, and the callers that deliberately do NOT take it
//!
//! [`check_pid_liveness`] is `kill(pid, 0)` and nothing else, so a RECYCLED pid — the number
//! handed to an unrelated process after the original died — reads [`Liveness::Alive`] forever.
//! [`check_pid_identity_with`] closes that: on `Alive`, when the caller holds the start identity the
//! pid was recorded under, it re-reads
//! [`process_start_identity`](crate::background::session_lease::process_start_identity) and
//! answers [`Liveness::Dead`] when the two DIFFER. It is a SIBLING of [`check_pid_liveness`], not
//! a replacement, because the rung is only sound for a caller that recorded an identity at the
//! same moment it recorded the pid.
//!
//! Who takes it, and who does not:
//!
//! | caller | rung |
//! |---|---|
//! | [`crate::background::session_lease::acquire_session_lease`]'s staleness ladder | **yes** — it is pi `processDemonstrablyGone` (`session-lease.ts:162-172`) and the whole reason the lease can be reclaimed at all |
//! | [`crate::background::async_retention::lock`]'s rung 4 (`lock.rs`) | **yes** — the owner record already carries `processStartIdentity`, and a recycled pid there retains the retention sweep lock forever |
//! | [`crate::background::active_async_capacity`]'s release verdict | **yes** — that is the defect VL-S4 named; the owner records the identity beside the pid and the verdict compares both |
//! | [`crate::background::control`]'s pre-signal probe | **no.** It asks "is there anything to signal" immediately before a stop/interrupt, not "is this run stale". There is no recorded identity to compare against, and the answer is consumed in the same breath. |
//! | `extension/executor/foreground_actions/dismiss.rs` | **no.** It gates a dismissal on `is_possibly_alive()`; a false `Dead` would dismiss a live run. |
//! | **step 4 of this module's own algorithm** | **no, deliberately.** Its `Dead` arm SYNTHESISES A FAILURE, and its 24-hour [`DEFAULT_STALE_AFTER`] threshold exists *precisely because* "OS pid reuse makes indefinite alive trust unsound" — the slow, evidence-light answer to the same hazard. Adding a same-tick identity rung here would make a run whose runner is genuinely alive-under-a-different-identity fail INSTANTLY, and reconciliation has no recorded identity to compare against in the first place ([`RunStatus`] carries `pid`, not a start identity). That is a behaviour change no ledger row asks for. **Stated here so the next reader does not "complete" the rollout and break it.** |
//!
//! # Injectable clock (testability)
//!
//! Every "how long has it been" comparison in this module goes through a plain `now:
//! std::time::SystemTime` (or, for the liveness probe, a plain `check_liveness: impl Fn(u32) ->
//! Liveness`) parameter threaded in by the caller, rather than this module calling
//! `SystemTime::now()`/`nix::sys::signal::kill` internally and unconditionally. This is what lets
//! the long-staleness test below assert "genuinely alive but 25 hours stale" reconciles to `Failed`
//! without an actual 24-hour wait in CI (arch-SA §11's stated testing approach: "simulated via a
//! fake reconciliation clock rather than actually waiting 24h in CI") while every non-test call
//! site simply passes `SystemTime::now`/[`check_pid_liveness`] and gets the real behavior for free.

use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::background::process_terminal::ProcessTerminalReason;
use crate::background::{ResultFile, RunPaths, RunState, RunStatus, StepState};

// =================================================================================================
// Liveness (R-SA-089)
// =================================================================================================

/// The three-outcome classification a zero-signal liveness probe (`kill(pid, 0)` on Unix) MUST
/// distinguish (R-SA-089). **Never collapse [`Liveness::Unknown`] into [`Liveness::Dead`]** — an
/// `EPERM`-class probe failure commonly means the process exists but liveness cannot be confirmed
/// under sandboxing, which is a materially different situation from "no such process".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The probe succeeded: the process exists (and this process has permission to signal it).
    Alive,
    /// The probe failed with "no such process" (`ESRCH`): the pid is confirmed gone.
    Dead,
    /// The probe failed with anything other than `ESRCH` (most commonly `EPERM`/permission-denied
    /// under sandboxing) — the process may well still exist; this check simply cannot confirm
    /// either way.
    Unknown,
}

impl Liveness {
    /// `true` for [`Liveness::Alive`] or [`Liveness::Unknown`] — the two outcomes that do NOT, on
    /// their own, prove the process is gone (R-SA-089's "Unknown MUST NOT be treated as dead").
    /// Reconciliation's staleness check (step 4 of the algorithm) applies identically to both.
    #[must_use]
    pub fn is_possibly_alive(self) -> bool {
        matches!(self, Liveness::Alive | Liveness::Unknown)
    }
}

/// A real zero-signal liveness probe against `pid` (R-SA-089): `kill(pid, 0)` sends no actual
/// signal — the kernel performs only existence/permission checks — so this never disturbs a live
/// process, it only observes it.
///
/// - `Ok(())` → [`Liveness::Alive`]: the pid exists and this process may signal it.
/// - `Err(Errno::ESRCH)` → [`Liveness::Dead`]: the kernel has confirmed no such process exists.
/// - `Err(_)` (most commonly `Errno::EPERM` under sandboxing, or any other unexpected errno) →
///   [`Liveness::Unknown`]: the probe is inconclusive, never treated as death.
///
/// Elsewhere (Windows) there is no `kill(pid, 0)`, and the list of running processes answers: the
/// pid is in it, or it is not. When the list cannot be read, this process is missing from it too,
/// and that is [`Liveness::Unknown`].
#[must_use]
pub fn check_pid_liveness(pid: u32) -> Liveness {
    #[cfg(unix)]
    {
        // SIGNAL 0: existence/permission check only, no signal is actually delivered.
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None) {
            Ok(()) => Liveness::Alive,
            Err(nix::errno::Errno::ESRCH) => Liveness::Dead,
            Err(_) => Liveness::Unknown,
        }
    }
    #[cfg(not(unix))]
    {
        let (asked, own) = (
            sysinfo::Pid::from_u32(pid),
            sysinfo::Pid::from_u32(std::process::id()),
        );
        let mut system = sysinfo::System::new();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[asked, own]),
            false,
            sysinfo::ProcessRefreshKind::nothing(),
        );
        match (system.process(asked), system.process(own)) {
            (Some(_), _) => Liveness::Alive,
            (None, Some(_)) => Liveness::Dead,
            (None, None) => Liveness::Unknown,
        }
    }
}
/// SUBA-159 — pi `currentPidNamespaceScope` (`runs/background/pid-namespace.ts:6-18` @ad11b7ab):
/// this process's Linux PID namespace identity, the `readlink("/proc/self/ns/pid")` target (for
/// example `pid:[4026531836]`), cached because reconciliation is a polling path. `None` off Linux,
/// and when the link cannot be read or is blank.
#[must_use]
pub fn current_pid_namespace_scope() -> Option<String> {
    static SCOPE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SCOPE
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            {
                std::fs::read_link("/proc/self/ns/pid")
                    .ok()
                    .and_then(|target| {
                        let scope = target.to_string_lossy().trim().to_string();
                        (!scope.is_empty()).then_some(scope)
                    })
            }
            #[cfg(not(target_os = "linux"))]
            {
                None
            }
        })
        .clone()
}

/// pi's `recorded !== undefined && recorded !== observed` over two PID namespace scopes
/// (`active-async-capacity.ts:256`, `await-async-run.ts:21-22` @ad11b7ab): a RECORDED scope the
/// observer does not share. An unrecorded scope is never a mismatch (a record an older build wrote
/// probes as before), and an observer with no scope of its own mismatches every recorded one. The
/// one expression of the rule; every caller that compares scopes goes through it.
#[must_use]
pub fn pid_namespace_scope_differs(recorded: Option<&str>, observed: Option<&str>) -> bool {
    recorded.is_some_and(|recorded| observed != Some(recorded))
}

/// pi `checkPidLiveness(pid, kill, probeZombie)` (`stale-run-reconciler.ts:360-379` @ad11b7ab):
/// [`check_pid_liveness`], plus — when `probe_zombie` is set and the probe found the pid — a read
/// of `/proc/<pid>/stat` whose state field (the character after the LAST `") "`, since the comm
/// field may itself contain one) reports a zombie as [`Liveness::Dead`]. A zombie answers
/// `kill(pid, 0)` but will never write another status, which is what a runner reparented to an
/// init that does not reap looks like.
///
/// Callers set `probe_zombie` only when the pid's recorded namespace equals this process's
/// (upstream's `pidScopeVerified`): a local `/proc/<pid>` says nothing about a pid from another
/// namespace. An unreadable `stat` falls back to the `kill(pid, 0)` answer, as upstream does.
#[must_use]
pub fn check_pid_liveness_probing_zombie(pid: u32, probe_zombie: bool) -> Liveness {
    let liveness = check_pid_liveness(pid);
    if liveness != Liveness::Alive || !probe_zombie {
        return liveness;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && stat_reports_zombie(&stat)
        {
            return Liveness::Dead;
        }
    }
    liveness
}

/// The state-field test of [`check_pid_liveness_probing_zombie`], split out so the parse is
/// testable against fixed text: pi `stat.lastIndexOf(") ")` then `stat[closeParen + 2] === "Z"`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_reports_zombie(stat: &str) -> bool {
    stat.rfind(") ")
        .and_then(|close| stat.as_bytes().get(close + 2))
        .is_some_and(|state| *state == b'Z')
}

/// The `runnerProcessInstanceId` upstream stamps on BOTH reconciler-written process-terminal
/// records (`stale-run-reconciler.ts:187`, `:249` @v0.68.0). It is a fixed literal there, not a
/// restatement of the record's `reason`: the reconciler observed no runner instance at all, and
/// that is the same fact on either repair path.
pub(crate) const RECONCILER_UNOBSERVED_INSTANCE: &str = "observer-unavailable";

/// pi `processDemonstrablyGone` (`session-lease.ts:162-172` @v0.68.0) — "this pid is
/// demonstrably gone": DEAD, or ALIVE under a start identity that no longer matches the one
/// recorded, which is process-id reuse.
///
/// Both ambient probes are INJECTED, which is pi's own shape (`:165` takes `isProcessAlive` and
/// `getProcessStartIdentity` as required options); production callers pass
/// [`check_pid_liveness`] and
/// [`process_start_identity`](crate::background::session_lease::process_start_identity).
///
/// This is the single expression of the ladder, and
/// [`process_demonstrably_gone`](crate::background::session_lease::process_demonstrably_gone) is
/// this function compared against [`Liveness::Dead`]; neither re-states the rungs, so the lease's
/// staleness verdict and reconciliation's liveness verdict can never drift apart.
///
/// Generic over the two probes rather than taking `fn` pointers, because its three callers carry
/// them differently and none should have to re-state the ladder to fit: the session lease and the
/// retention lock hold plain `fn` pointers (which coerce), while
/// [`CapacityOptions`](crate::background::active_async_capacity::CapacityOptions) holds
/// `Arc<dyn Fn>` probes it hands over as closures.
#[must_use]
pub fn check_pid_identity_with(
    pid: u32,
    expected: Option<&crate::background::session_lease::ProcessStartIdentity>,
    liveness: impl FnOnce(u32) -> Liveness,
    start_identity_of: impl FnOnce(
        u32,
    )
        -> Option<crate::background::session_lease::ProcessStartIdentity>,
) -> Liveness {
    let observed = liveness(pid);
    // pi `:168` — `alive === false` is the only early `true`, and `:169`'s `alive !== true` folds
    // `Unknown` in with "no evidence".
    if observed != Liveness::Alive {
        return observed;
    }
    let Some(recorded) = expected else {
        return Liveness::Alive;
    };
    // pi `:171` — `currentIdentity !== undefined && currentIdentity !== startIdentity`.
    // \[CYRUP-DELTA] (PERM-045(b)) and only between tokens of one scheme: a `runtime:` token, or
    // one an older build's probe wrote, says nothing a `linux:` or `start:` reading can refute.
    match start_identity_of(pid) {
        Some(current) if current.scheme() == recorded.scheme() && current != *recorded => {
            Liveness::Dead
        }
        _ => Liveness::Alive,
    }
}

// =================================================================================================
// Grace window / staleness thresholds (R-SA-090/091)
// =================================================================================================

/// Default spawn grace window (R-SA-090: "target ~1000ms") — how long `status.json` may remain
/// absent on disk after a confirmed successful hop-1 spawn before reconciliation gives up waiting
/// for the detached runner's first write and treats the run as failed.
pub const DEFAULT_SPAWN_GRACE: Duration = Duration::from_millis(1000);

/// Default long-staleness threshold (R-SA-091: "target 24h") — how long an alive-or-unknown pid's
/// `last_update` may go without advancing before reconciliation stops trusting it and synthesizes
/// a failure, on the rationale that OS pid reuse makes indefinite "alive" trust unsound.
pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

// =================================================================================================
// Reconciliation outcome
// =================================================================================================

/// The result of one [`reconcile`] call: the (possibly repaired/synthesized) status, plus whether
/// this call itself caused a write to disk — useful for callers (R-SA-092's `run.repaired_stale`
/// event, later phase's `background/tracker.rs`/`control.rs`) that need to know whether to emit a
/// diagnostic event, without re-diffing the before/after status themselves.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileOutcome {
    /// The status as it stands after reconciliation — always what a caller should treat as
    /// current truth from this point on.
    pub status: RunStatus,
    /// Which, if any, repair action reconciliation took.
    pub action: ReconcileAction,
}

/// Which repair action, if any, [`reconcile`] took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileAction {
    /// Nothing needed reconciling — the on-disk `status.json` (or the provisional grace-window
    /// synthesis) was returned as-is.
    NoneNeeded,
    /// A pre-existing [`ResultFile`] was found and `status.json` was repaired to match it
    /// (algorithm step 1) because it still claimed a non-terminal state.
    RepairedFromResult,
    /// A dead-or-long-stale `Running` pid was detected and a synthesized failure was written to
    /// both `status.json` and a new [`ResultFile`] (R-SA-092, algorithm step 4).
    SynthesizedFailure,
    /// SUBA-057 — the run carries a [`RunStatus::display_dismissed_at`] marker and no [`ResultFile`]
    /// repaired it away, so reconciliation declines to report it at all: pi's
    /// `if (effectiveStatus.displayDismissedAt !== undefined) return { status: null, repaired:
    /// false, resultPath }` (`stale-run-reconciler.ts:359-361` @v0.47.1).
    ///
    /// **[CYRUP-DELTA] on the carrier, not the meaning.** Upstream signals this by returning a
    /// `null` status; [`ReconcileOutcome::status`] is not an `Option` (every one of its ~20 call
    /// sites treats it as "current truth", and widening it would push an `unwrap`-shaped decision
    /// into all of them), so the *action* carries the signal and the status field still carries the
    /// dismissed record for the one reader that wants it — the single-run status view, which needs
    /// `run_id` and `display_dismissed_at` to render pi's `State: display-dismissed` report
    /// (`run-status.ts:332-345`). Callers that upstream would hand a `null` MUST test the action:
    /// [`crate::background::run_status::list_active_runs`] does, and drops the run.
    ///
    /// No write is performed on this path — dismissal is display-only and reconciliation must not
    /// advance a dismissed run's state.
    DisplayDismissed,
}

// =================================================================================================
// reconcile (R-SA-088, the algorithm itself)
// =================================================================================================

/// Runs stale-run reconciliation for one background run, per R-SA-088's exact sequencing (see
/// module docs for the full walkthrough).
///
/// # Parameters
///
/// - `paths`: the run's resolved [`RunPaths`] (status/result file locations).
/// - `spawn_confirmed_at`: wall-clock time hop-1 confirmed a successful spawn — the reference point
///   the R-SA-090 grace window is measured from when `status.json` is absent entirely. `None` if
///   the caller has no such reference (e.g. reconciling an old run resolved purely by id, long
///   after any spawn-call-site context existed) — in that case a missing `status.json` is always
///   treated as outside the grace window (nothing to be provisional about).
/// - `now`: the current wall-clock time, injected so tests can simulate arbitrary elapsed time
///   without a real wait (see module docs).
/// - `observed_scope`: this process's PID namespace (production:
///   [`current_pid_namespace_scope`]), injected so a test can stand in for an observer in another
///   namespace (SUBA-159, pi's `options.pidNamespaceScope`).
/// - `check_liveness`: the liveness probe to use, injected for the identical reason — production
///   callers pass [`check_pid_liveness_probing_zombie`]; tests can pass a closure that returns a
///   fixed [`Liveness`] for a pid regardless of whether it is real. Its second argument is
///   upstream's `probeZombie`: `true` only when the status's recorded namespace equals
///   `observed_scope`.
/// - `grace`: the spawn grace window duration (production default [`DEFAULT_SPAWN_GRACE`]).
/// - `stale_after`: the long-staleness threshold (production default [`DEFAULT_STALE_AFTER`]).
///
/// # Errors
///
/// Returns `std::io::Error` only for a genuine I/O failure reading or writing one of the run's
/// files (a missing file is not itself an error — see algorithm step 2/3 above; a present-but-
/// unparseable file IS surfaced as an error rather than silently discarded, since a corrupted
/// status/result file is a real anomaly a caller should be able to detect rather than have masked).
/// Read a run's terminal [`ResultFile`] from wherever it was promoted to.
///
/// The owned location is session-partitioned, so the owning session must be known; `status.json`
/// records it. A run whose status is missing, unreadable or session-less falls back to the legacy
/// root path, which is where builds predating the partition published.
async fn read_terminal_result(paths: &RunPaths) -> std::io::Result<Option<ResultFile>> {
    if let Ok(Some(status)) = read_optional_json::<RunStatus>(&paths.status).await
        && let Some(session_id) = status.session_id.as_ref()
        && let Some(path) = paths.resolve_result(session_id, &status.run_id).await
    {
        return read_optional_json::<ResultFile>(&path).await;
    }
    read_optional_json::<ResultFile>(&paths.legacy_result_root).await
}

pub async fn reconcile(
    paths: &RunPaths,
    spawn_confirmed_at: Option<SystemTime>,
    now: SystemTime,
    observed_scope: Option<&str>,
    check_liveness: impl Fn(u32, bool) -> Liveness,
    grace: Duration,
    stale_after: Duration,
) -> std::io::Result<ReconcileOutcome> {
    // Step 1: a ResultFile is ALWAYS authoritative over status.json, unconditionally, before any
    // liveness probing is even considered (R-SA-088 item 1, R-SA-077).
    // A payload lives under `result-owned/<enc(session)>/` once promoted, so it is resolved
    // through the index when the status records a session, and read from the legacy root path
    // otherwise (a run written by a build predating the partition).
    if let Some(result) = read_terminal_result(paths).await? {
        return repair_from_result(paths, result).await;
    }

    // status.json may or may not exist yet.
    let existing_status = read_optional_json::<RunStatus>(&paths.status).await?;

    let Some(mut status) = existing_status else {
        // Step 2: status.json is absent entirely. Within the spawn grace window, this is expected
        // (the runner hasn't written its first status yet) — synthesize a provisional status
        // rather than declaring failure. Outside the grace window (or with no spawn-time reference
        // at all), there is nothing to reconcile against: the caller gets an I/O-style "not found"
        // signal via `Ok(None)`-shaped provisional-failure handling is NOT this function's job —
        // this function only reconciles state that *some* record exists for. A caller with no
        // spawn_confirmed_at reference and no status.json has no run to reconcile in the first
        // place, so we return a synthesized `Queued` provisional in the grace-window case, and a
        // synthesized `Failed` (spawn presumed lost) otherwise — both cases still produce a
        // returnable RunStatus rather than an error, mirroring "reconciliation always yields a
        // status", never an I/O-not-found error for a legitimately-in-flight run.
        return Ok(reconcile_missing_status(
            paths,
            spawn_confirmed_at,
            now,
            grace,
        ));
    };

    // SUBA-057 — pi `if (effectiveStatus.displayDismissedAt !== undefined) return { status: null,
    // repaired: false, resultPath }` (`stale-run-reconciler.ts:359-361` @v0.47.1). Sequenced here,
    // in pi's own position: AFTER the result-file branch (a real result outranks the marker and
    // erases it, `:169`) and BEFORE the liveness probe (a dismissed run is deliberately never
    // probed, never repaired and never advanced — dismissal is display-only and terminates
    // nothing).
    if status.display_dismissed_at.is_some() {
        return Ok(ReconcileOutcome {
            status,
            action: ReconcileAction::DisplayDismissed,
        });
    }

    // Step 3: status.json exists but isn't claiming Running with a numeric pid — nothing to
    // reconcile (Queued/Paused/terminal all pass through unmodified).
    let (RunState::Running, Some(pid)) = (status.state, status.pid) else {
        return Ok(ReconcileOutcome {
            status,
            action: ReconcileAction::NoneNeeded,
        });
    };

    // Step 4: claims Running with a numeric pid — probe liveness, scoped to the PID namespace
    // (SUBA-159, pi `stale-run-reconciler.ts:446-452` @ad11b7ab). An observer without a scope (a
    // non-Linux host sharing a container's run tree) cannot match a recorded one, so its `ESRCH`
    // is inconclusive rather than proof of death; a local zombie is evidence about this runner
    // only when the namespaces are known to match.
    let recorded_scope = status.pid_namespace_scope.as_deref();
    let pid_scope_mismatch = recorded_scope.is_some() && recorded_scope != observed_scope;
    let pid_scope_verified = recorded_scope.is_some() && recorded_scope == observed_scope;
    let observed_liveness = check_liveness(pid, pid_scope_verified);
    let liveness = if observed_liveness == Liveness::Dead && pid_scope_mismatch {
        Liveness::Unknown
    } else {
        observed_liveness
    };
    let stale = is_stale(status.last_update, now, stale_after);

    let should_fail = match liveness {
        Liveness::Dead => true,
        Liveness::Alive | Liveness::Unknown => stale,
    };

    if !should_fail {
        return Ok(ReconcileOutcome {
            status,
            action: ReconcileAction::NoneNeeded,
        });
    }

    // pi `reconcileAsyncRun`'s failure sentences (`stale-run-reconciler.ts:453-461` @ad11b7ab):
    // a dead pid is `buildFailedRepair`'s base message, naming the runner's recorded exit when
    // one was observed (SUBA-141, `:241`); a pid that has gone stale gets its own sentence, which
    // says whether the pid answered or could not be probed from this process at all (SUBA-159,
    // `:457`) — the latter covers both a permission-denied probe and a cross-namespace `ESRCH`.
    let stale_text = |probe: &str| {
        format!(
            "Async runner PID {pid} {probe}; status has not updated for {}ms, so stale-run \
             reconciliation marked the run failed because PID ownership is unverified.",
            (crate::time::epoch_millis(now) - status.last_update).max(0)
        )
    };
    let reason = match liveness {
        Liveness::Dead => format!(
            "Async runner process {pid} {} before writing a result. Marked run failed by \
             stale-run reconciliation.",
            runner_exit_text(paths, &status).await
        ),
        Liveness::Alive => stale_text("is still live"),
        Liveness::Unknown => stale_text("cannot be probed from this process"),
    };

    synthesize_failure(paths, &mut status, &reason).await
}

/// Convenience wrapper over [`reconcile`] using the real wall clock and the real
/// [`check_pid_liveness`] probe — the call shape every non-test production call site
/// (`background/control.rs`, `background/tracker.rs`, later phases) actually uses.
///
/// # Errors
///
/// See [`reconcile`].
pub async fn reconcile_now(
    paths: &RunPaths,
    spawn_confirmed_at: Option<SystemTime>,
) -> std::io::Result<ReconcileOutcome> {
    reconcile(
        paths,
        spawn_confirmed_at,
        SystemTime::now(),
        current_pid_namespace_scope().as_deref(),
        check_pid_liveness_probing_zombie,
        DEFAULT_SPAWN_GRACE,
        DEFAULT_STALE_AFTER,
    )
    .await
}

// =================================================================================================
// Internal helpers
// =================================================================================================

// =================================================================================================
// The reconciler's own process-terminal overlay (pi `stale-run-reconciler.ts:187`, `:249`)
// =================================================================================================

/// pi `stale-run-reconciler.ts:186-188` and `:248-250` — the two places upstream's stale-run
/// reconciler stamps `status.processTerminal` on a run it just repaired.
///
/// This is the ONLY producer of [`ProcessTerminalReason::ObserverUnavailable`] and
/// [`ProcessTerminalReason::StaleRepair`]. Both say the same thing from two directions: the run's
/// own runner never finalized its close, so the answer on the status is a REPAIR, not a proof.
/// `finalize_process_terminal` can never write either, because a runner that reached that line by
/// definition had an observer — itself.
///
/// # The gate, and what it means here
///
/// Upstream's condition is
/// `status.lifecycleArtifactVersion === 3 && (!status.processTerminal || status.processTerminal.state === "pending")`.
/// cyrup has no `lifecycleArtifactVersion` FIELD on [`RunStatus`] — every status this build writes
/// is the current lifecycle version by construction (the constant lives at
/// [`SUBAGENT_LIFECYCLE_ARTIFACT_VERSION`](crate::background::process_terminal::SUBAGENT_LIFECYCLE_ARTIFACT_VERSION)
/// and is stamped on the `events.jsonl` line and on the RPC `ping`), so that conjunct is
/// vacuously true and only the second one survives.
///
/// The second conjunct is the load-bearing one and is reproduced exactly: an `observed` or
/// `unknown` overlay is a real verdict somebody already reached, and a repair pass must not
/// overwrite it with a guess. Only an ABSENT overlay, or the `pending` placeholder
/// `initialize_process_terminal` wrote, is replaced.
///
/// # `[CYRUP-DELTA]` — the run's real runner instance, where upstream writes a literal
///
/// Upstream sets `runnerProcessInstanceId: "observer-unavailable"` in both records — a placeholder
/// in an identity field, because at that point its reconciler has no instance id to hand. cyrup
/// does: the launch minted one before the spawn and `initialize_process_terminal` stamped it onto
/// the `pending` overlay this function is replacing, so the repair keeps it. That is not cosmetic.
/// Every reader of this field re-applies pi `run-status.ts:53`'s expectation check — `debug.run`'s
/// `debug_process_terminal` does, and
/// [`runner_release_verdict`](crate::background::active_async_capacity::runner_release_verdict)
/// does — and a record carrying a literal where an instance belongs FAILS that check, degrading
/// the operator's line from `unknown (stale-repair) · runner <id>` to
/// `unknown (proof-write-failed)` and throwing away the very reason this record exists to carry.
/// Upstream's literal is kept only for the case cyrup genuinely matches it: a status with no
/// recorded instance at all.
fn stamp_reconciled_process_terminal(status: &mut RunStatus, reason: ProcessTerminalReason) {
    use crate::background::process_terminal::{
        ProcessTerminal, ProcessTerminalBase, ProcessTerminalState, RunnerProcessInstanceId,
    };

    // pi `(!status.processTerminal || status.processTerminal.state === "pending")`.
    let instance = match status.process_terminal.as_ref() {
        Some(existing) if existing.state() != ProcessTerminalState::Pending => return,
        Some(existing) => existing.runner_process_instance_id().clone(),
        // pi's own literal, for the one case cyrup has nothing better: a run whose status never
        // carried an overlay, so no instance was ever recorded on it. Upstream writes
        // `runnerProcessInstanceId: "observer-unavailable"` in BOTH reconciler records
        // (`stale-run-reconciler.ts:187` and `:249` @v0.68.0) and varies only `reason`, so this is
        // the fixed literal and NOT `reason.as_str()` — which would write `stale-repair` here on
        // the `synthesize_failure` path and diverge from the shape pi's own readers expect.
        None => RunnerProcessInstanceId::from_token(RECONCILER_UNOBSERVED_INSTANCE),
    };
    status.process_terminal = Some(ProcessTerminal::Unknown {
        base: ProcessTerminalBase::new(status.run_id.clone(), instance),
        reason,
        diagnostic: None,
        instances: Vec::new(),
    });
}

/// Step 1's repair action: a [`ResultFile`] exists on disk, so it is authoritative. If
/// `status.json` (read fresh here, independent of whatever the caller may already have loaded)
/// still claims a non-terminal state, repair it in place to match the result file's own `state`
/// and persist the repair atomically; otherwise leave it untouched. Either way, return the
/// resulting status.
async fn repair_from_result(
    paths: &RunPaths,
    result: ResultFile,
) -> std::io::Result<ReconcileOutcome> {
    let existing = read_optional_json::<RunStatus>(&paths.status).await?;

    let needs_repair = match &existing {
        Some(status) => !status.state.is_terminal(),
        None => true,
    };

    if !needs_repair {
        // Safe: `needs_repair` is false only in the `Some(status)` arm above.
        if let Some(status) = existing {
            // SUBA-057 — pi `if (effectiveStatus.displayDismissedAt === undefined) return { status:
            // effectiveStatus, repaired: false, resultPath }` (`stale-run-reconciler.ts:357`): with a
            // result file present but the status ALREADY terminal, upstream returns early only for a
            // NON-dismissed run; a dismissed one falls through to its own `status: null` return at
            // `:359-361`. The marker therefore still hides an already-terminal dismissed run, and only
            // an actual repair (below) erases it.
            let action = if status.display_dismissed_at.is_some() {
                ReconcileAction::DisplayDismissed
            } else {
                ReconcileAction::NoneNeeded
            };
            return Ok(ReconcileOutcome { status, action });
        }
    }

    let mut repaired =
        existing.unwrap_or_else(|| RunStatus::queued(result.run_id.clone(), result.mode, None));
    repaired.pid = repaired.pid.or(None);
    for (index, step) in repaired.steps.iter_mut().enumerate() {
        if !step.status.is_terminal() {
            // G77 — pi `childState(overallState, child)` (`stale-run-reconciler.ts:145-149`): a
            // child that reports its OWN `success` wins (`true` → complete, `false` → failed),
            // otherwise the step inherits the run's overall repaired state — which is where
            // `"stopped"` propagates from (`readResultRepairData`, `:126`: `data.success ?
            // "complete" : data.state === "stopped" ? "stopped" : …`). Before this, every
            // non-terminal step of a stopped run was repaired to `Failed`, erasing the stop.
            let child_stopped = result.results.get(index).is_some_and(|child| child.stopped);
            step.status = if child_stopped || result.state == RunState::Stopped {
                StepState::Stopped
            } else if result.success {
                StepState::Complete
            } else {
                StepState::Failed
            };
        }
    }
    // Force `state` to the result's own terminal state directly rather than routing through
    // `advance_state`'s transition guard: repair-from-result is a deliberate, authoritative
    // override of whatever `status.json` currently (possibly incorrectly) claims, not a normal
    // forward-progress transition, so it must succeed unconditionally even if the guard would
    // otherwise reject the jump (e.g. a corrupted `status.json` stuck in `Queued` while the result
    // file says `Complete`).
    repaired.state = result.state;
    // SUBA-057 — pi `delete terminalStatus.displayDismissedAt` (`stale-run-reconciler.ts:169`,
    // inside `terminalStatusFromResult`). A display-dismissal hides a run the operator judged
    // orphaned; the arrival of a real `ResultFile` proves it was not, so the marker is erased and
    // the run reappears with its genuine terminal outcome. Without this line a dismissed run whose
    // result landed a moment later would stay invisible forever.
    repaired.display_dismissed_at = None;
    repaired.ended_at = repaired
        .ended_at
        .or_else(|| Some(crate::time::epoch_millis(SystemTime::now())));
    repaired.last_update = crate::time::epoch_millis(SystemTime::now());
    // pi `terminalStatusFromResult`'s `:186-188` (`reason: "observer-unavailable"` at `:187`). The result file proves the run ENDED; it proves
    // nothing about the runner's processes, and the runner that would have proved that never
    // reached its own close. `observer-unavailable` is that distinction, and it is what makes
    // `debug.run` print `unknown (observer-unavailable)` instead of `missing` for a run whose
    // result landed but whose runner was killed.
    stamp_reconciled_process_terminal(&mut repaired, ProcessTerminalReason::ObserverUnavailable);

    crate::background::atomic::write_atomic_json(&paths.status, &repaired).await?;

    // The repaired record is terminal, so it must enter the index exactly as a healthy runner's
    // own write would (pi `updateActiveRunIndex`, `stale-run-reconciler.ts:286`) — or a run whose
    // runner died is invisible to the index while being perfectly visible to the full scan.
    // SCOPE_9/SUBTASK5 routes it through the active-run index, so the dead runner's stale ACTIVE
    // marker is released in the same call that files the terminal one. Best-effort: advisory.
    if let Err(err) =
        crate::background::active_run_index::update_active_run_index(&paths.run_dir, &repaired)
            .await
    {
        tracing::warn!(
            run_id = %repaired.run_id,
            error = %err,
            "failed to update the async run index; the run's own terminal record is unaffected"
        );
    }

    Ok(ReconcileOutcome {
        status: repaired,
        action: ReconcileAction::RepairedFromResult,
    })
}

/// Step 2's grace-window handling for a `status.json` that does not exist on disk at all.
fn reconcile_missing_status(
    paths: &RunPaths,
    spawn_confirmed_at: Option<SystemTime>,
    now: SystemTime,
    grace: Duration,
) -> ReconcileOutcome {
    let within_grace = spawn_confirmed_at
        .map(|spawned| now.duration_since(spawned).unwrap_or(Duration::ZERO) < grace)
        .unwrap_or(false);

    let run_id = run_id_from_paths(paths);

    if within_grace {
        // R-SA-090: still within the grace window — provisional, not failed. Mirrors
        // `RunStatus::provisional`'s shape exactly (Queued, pid unknown since we have no record of
        // it here — the real pid, if the caller has it, is what the spawn call site itself already
        // writes via `RunStatus::provisional` before this function would ever be invoked in
        // practice).
        return ReconcileOutcome {
            status: RunStatus::queued(run_id, crate::background::RunMode::Single, None),
            action: ReconcileAction::NoneNeeded,
        };
    }

    // Outside the grace window with still no status.json on disk at all: the spawn itself must be
    // considered lost. Synthesize a Failed status (no ResultFile is written here — with no
    // status.json ever having existed, there were never any steps to mark Failed, and writing a
    // ResultFile for a run that never even confirmed its own existence on disk would risk a
    // spurious completion notification for a run identity a caller may not even recognize; the
    // synthesized-failure-plus-both-files write in R-SA-092 applies specifically to the
    // claimed-Running-with-pid case, step 4 below, not this one).
    let mut status = RunStatus::queued(run_id, crate::background::RunMode::Single, None);
    status.state = RunState::Failed;
    let now_ms = crate::time::epoch_millis(now);
    status.last_update = now_ms;
    status.ended_at = Some(now_ms);
    ReconcileOutcome {
        status,
        action: ReconcileAction::NoneNeeded,
    }
}

/// `true` once `last_update` has not advanced for longer than `stale_after` relative to `now`
/// (R-SA-091).
fn is_stale(last_update_epoch_ms: i64, now: SystemTime, stale_after: Duration) -> bool {
    let now_ms = crate::time::epoch_millis(now);
    let elapsed_ms = now_ms.saturating_sub(last_update_epoch_ms);
    let elapsed = Duration::from_millis(u64::try_from(elapsed_ms.max(0)).unwrap_or(u64::MAX));
    elapsed >= stale_after
}

/// SUBA-141 — pi `buildFailedRepair`'s exit phrase (`stale-run-reconciler.ts:231-237` @v0.71.0):
/// the runner's own recorded exit — off `process-terminal.json`, else the status overlay — when
/// the proof is `observed` or `unknown` and carries a runner instance matching its own runner id;
/// `exited or disappeared` otherwise.
async fn runner_exit_text(paths: &RunPaths, status: &RunStatus) -> String {
    use crate::background::process_terminal::{
        ProcessInstanceExit, ProcessTerminal, ProofExpectation, read_process_terminal,
    };

    let run_dir = crate::background::RunDir::for_existing(&paths.run_dir);
    let terminal = read_process_terminal(
        &run_dir,
        ProofExpectation {
            run_id: Some(&status.run_id),
            runner_process_instance_id: None,
        },
    )
    .await
    .or_else(|| status.process_terminal.clone());
    let instances = match &terminal {
        Some(
            ProcessTerminal::Observed { instances, .. }
            | ProcessTerminal::Unknown { instances, .. },
        ) => instances.as_slice(),
        _ => &[],
    };
    let runner_exit = terminal.as_ref().and_then(|terminal| {
        instances.iter().find_map(|instance| match instance {
            ProcessInstanceExit::Runner {
                process_instance_id,
                exit_code,
                signal,
                ..
            } if process_instance_id == terminal.runner_process_instance_id() => {
                Some((exit_code, signal))
            }
            _ => None,
        })
    });
    match runner_exit {
        Some((exit_code, signal)) => format!(
            "exited with code {}{}",
            exit_code.map_or_else(|| "none".to_string(), |code| code.to_string()),
            signal
                .as_deref()
                .map(|signal| format!(" (signal {signal})"))
                .unwrap_or_default()
        ),
        None => "exited or disappeared".to_string(),
    }
}

/// Step 4's failure-synthesis action (R-SA-092): mark every non-terminal step `Failed`, advance the
/// overall run state to `Failed`, write the repaired `status.json`, then write a freshly synthesized
/// [`ResultFile`] — in that order, mirroring R-SA-077's own "status before result" write ordering
/// even for a synthesized (not naturally-completed) terminal transition.
///
/// A bounded tail of the runner's own captured stderr (R-SA-092's "bounded tail... for
/// diagnostics") is included in the synthesized result's `final_output` when the runner's stderr
/// log is present and readable; its absence (or an I/O error reading it) never blocks the
/// synthesis itself — diagnostics are a best-effort enrichment, not a precondition for declaring
/// the run failed.
async fn synthesize_failure(
    paths: &RunPaths,
    status: &mut RunStatus,
    reason: &str,
) -> std::io::Result<ReconcileOutcome> {
    let now = SystemTime::now();
    let now_ms = crate::time::epoch_millis(now);

    // pi `buildFailedRepair` (`stale-run-reconciler.ts:239-240` @v0.71.0): the message, then the
    // runner's stderr tail under its own header when there is one. Built BEFORE the steps are
    // repaired because upstream's step error is this whole message (`error: step.error ??
    // message`, `:250`), tail included.
    let stderr_tail = read_stderr_tail(&paths.runner_stderr_log).await;
    let mut diagnostic = reason.to_string();
    if let Some(tail) = stderr_tail {
        diagnostic.push_str("\n\nRunner stderr tail:\n");
        diagnostic.push_str(&tail);
    }
    let reason = diagnostic.as_str();

    for step in &mut status.steps {
        if !step.status.is_terminal() {
            step.status = StepState::Failed;
            step.error.get_or_insert_with(|| reason.to_string());
            step.ended_at.get_or_insert(now_ms);
        }
    }
    if let Some(groups) = &mut status.parallel_groups {
        for group in groups {
            for child in &mut group.children {
                if !child.status.is_terminal() {
                    child.status = StepState::Failed;
                    child.error.get_or_insert_with(|| reason.to_string());
                    child.ended_at.get_or_insert(now_ms);
                }
            }
        }
    }

    // Force the terminal transition directly, mirroring `repair_from_result`'s rationale: a
    // stale-dead run may currently be sitting in `Running`, which normally CAN transition to
    // `Failed` via the guard — but we bypass `advance_state` here too so this single code path
    // behaves identically regardless of which (already-legal-or-not) state a corrupted status
    // happened to be caught in, rather than silently swallowing a transition-guard error in a
    // function whose entire point is "make this stale record consistent no matter what it
    // currently says".
    status.state = RunState::Failed;
    status.last_update = now_ms;
    status.ended_at = Some(now_ms);
    // pi `buildFailedRepair`'s `:248-250` (`reason: "stale-repair"` at `:249`). This is the reconciler declaring a run failed on a pid
    // probe, with no result file and no proof — so the overlay says `stale-repair` and NOT
    // `observed`, and every reader that branches on the proof (the capacity release rung, the
    // active-run index's staleness disjunct) correctly declines to treat it as one.
    stamp_reconciled_process_terminal(status, ProcessTerminalReason::StaleRepair);

    crate::background::atomic::write_atomic_json(&paths.status, status).await?;

    // As in `repair_from_result` above: a synthesized terminal state indexes like a real one, so
    // the session that launched this stale-dead run can still find it through the index — and its
    // active marker, which the dead runner never got to release, goes with it (pi
    // `updateActiveRunIndex`, `stale-run-reconciler.ts:382`).
    if let Err(err) =
        crate::background::active_run_index::update_active_run_index(&paths.run_dir, status).await
    {
        tracing::warn!(
            run_id = %status.run_id,
            error = %err,
            "failed to update the async run index; the run's own terminal record is unaffected"
        );
    }

    let synthesized_results = synthesize_step_results(status, reason);

    let result = ResultFile {
        id: status.run_id.clone(),
        run_id: status.run_id.clone(),
        agent: status
            .steps
            .first()
            .map(|s| s.agent.clone())
            .unwrap_or_else(|| status.run_id.as_str().to_string()),
        mode: status.mode,
        state: RunState::Failed,
        success: false,
        cwd: paths.run_dir.clone(),
        session_file: status.steps.first().and_then(|s| s.session_file.clone()),
        // The DEAD runner's own recorded identities, carried off `status` — this process is
        // reconciling on someone else's behalf and must not substitute its own, or it would
        // hand itself delivery rights over another instance's run.
        session_id: status.session_id.clone(),
        completion_owner_id: status.completion_owner_id.clone(),
        results: synthesized_results,
        workflow_children: None,
        workflow_receipt: None,
        // A repair synthesized from `status.json`, which carries no origin. Reading one back would
        // need the schedule store, and this function reconciles on a DEAD runner's behalf in a
        // process that may share none of its configuration.
        schedule_origin: None,
    };

    // pi `stale-run-reconciler.ts:283` writes the repaired result only `if (repair.result.sessionId)`.
    // A reconciled run with no recorded session cannot be indexed, and an unindexed result is
    // invisible to every reader — so writing one would create an orphan rather than a repair. The
    // status write above still records the failure, which is what `/subagents` reads.
    if let Some(session_id) = result.session_id.clone() {
        {
            let results_dir = paths.results_dir.as_path();
            let write = crate::background::result_index::write_async_result_file(
                &crate::background::result_index::ResultWrite {
                    results_dir,
                    session_id: &session_id,
                    run_id: &result.run_id,
                    written_at: crate::time::now_epoch_millis(),
                    async_dir: Some(paths.run_dir.as_path()),
                    tool_call_id: None,
                },
                &result,
            )
            .await;
            if let Err(error) = write {
                tracing::warn!(
                    run_id = %result.run_id,
                    %error,
                    "failed to write reconciled ResultFile"
                );
            }
        }
    } else {
        tracing::debug!(
            run_id = %result.run_id,
            "reconciled run has no recorded session; skipping the result write (pi \
             `stale-run-reconciler.ts:283`)"
        );
    }

    Ok(ReconcileOutcome {
        status: status.clone(),
        action: ReconcileAction::SynthesizedFailure,
    })
}

/// Builds one synthesized [`crate::exec::SingleResult`] per step (or, if there are no steps at all
/// yet, exactly one placeholder result for the run as a whole) so the [`ResultFile::results`]
/// vector is never left empty for a run that had genuinely started executing — a downstream reader
/// walking `results` should always find at least one entry explaining what failed and why.
fn synthesize_step_results(status: &RunStatus, diagnostic: &str) -> Vec<crate::exec::SingleResult> {
    if status.steps.is_empty() {
        return vec![placeholder_result(
            status.run_id.as_str(),
            status.mode,
            diagnostic,
        )];
    }
    status
        .steps
        .iter()
        .map(|step| crate::exec::SingleResult {
            output_partial: false,
            execution: None,
            native_machine: None,
            runtime_acknowledged_extensions: None,
            skills_warning: None,
            watchdog: None,
            // SUBA-021: no usage budget on this path (see the field doc).
            usage_budget: None,
            turn_budget: None,
            turn_budget_exceeded: false,
            wrap_up_requested: false,
            tool_budget_blocked: false,
            // SUBA-134 — `...(step.sessionName ? { sessionName: step.sessionName } : {})` on each
            // synthesized child (`stale-run-reconciler.ts:278` @v0.71.0).
            session_name: step.session_name.clone(),
            agent: step.agent.clone(),
            task: String::new(),
            exit_code: -1,
            usage: step.usage.clone(),
            turns: step.turns,
            model: step.model.clone(),
            attempted_models: step.attempted_models.clone(),
            model_attempts: Vec::new(),
            // SCOPE_3d — the same `StepStatus::run_id` mirror the settle path performs
            // (`runner_main/settle.rs`): a stale-dead workflow child keeps its own run id on the
            // synthesized terminal record.
            child_run_id: step.run_id.clone(),
            final_output: None,
            structured_output: None,
            // The step's own recorded transcript, when the runner got far enough to record one —
            // the same value `resume`'s terminal-revival branch reads (R-SA-085).
            session_file: step.session_file.clone(),
            // A reconciled placeholder describes a run cyrup could not read back — whether the
            // child produced output is genuinely unknowable here.
            output_state: crate::exec::output_state::SubagentOutputState::Unknown,
            structured_output_path: None,
            artifact_paths: None,
            // The step's declaration-time transcript stamp survives a crashed runner exactly as
            // `session_file` does: the file (if any) is on disk whether or not the run settled.
            transcript_path: step.transcript_path.clone(),
            transcript_error: step.transcript_error.clone(),
            acceptance: None,
            detached: false,
            detached_reason: None,
            interrupted: false,
            timed_out: false,
            // Synthesized from a status step cyrup could not read a result for — any recovery
            // summary the real child built is unknowable here.
            timeout_recovery: None,
            context_overflow: false,
            stopped: false,
            process_signal: None,
            error: Some(step.error.clone().unwrap_or_else(|| diagnostic.to_string())),
            saved_output_path: None,
            tool_calls: Vec::new(),
            // A run reconstructed from a CRASHED runner's on-disk remains never observed a spawn
            // plan, so it has no tool surface to report and no task text was ever scanned. Default
            // is the honest value here, not a placeholder.
            tool_surface: crate::exec::tool_surface::ResolvedToolSurface::default(),
            output_truncated: false,
            control_events: Vec::new(),
            progress: None,
            // A reconciled placeholder describes a run cyrup could not read back, not a foreign
            // process it observed.
            runner: None,
            external_process: None,
        })
        .collect()
}

/// A [`crate::exec::SingleResult`] for a run that produced no readable child of its own.
///
/// `pub(crate)` since SUBA-016: a scheduled workflow fire has exactly the same problem — the
/// workflow's answer is its RETURN VALUE, not a child's transcript, so its published result would
/// otherwise carry no children at all and the completion notice would render `(no output)` for a
/// run that succeeded. That caller takes this placeholder and overwrites `exit_code`,
/// `final_output`, `output_state` and `error`, which is strictly better than a second
/// forty-field literal that would drift from this one the next time a field is added.
pub(crate) fn placeholder_result(
    agent: &str,
    mode: crate::background::RunMode,
    diagnostic: &str,
) -> crate::exec::SingleResult {
    let _ = mode;
    crate::exec::SingleResult {
        output_partial: false,
        execution: None,
        native_machine: None,
        runtime_acknowledged_extensions: None,
        skills_warning: None,
        watchdog: None,
        // SUBA-021: no usage budget on this path (see the field doc).
        usage_budget: None,
        turn_budget: None,
        turn_budget_exceeded: false,
        wrap_up_requested: false,
        tool_budget_blocked: false,
        session_name: None,
        agent: agent.to_string(),
        task: String::new(),
        exit_code: -1,
        usage: cyrup_core::Usage::default(),
        // A placeholder for a run with no readable steps names no child run.
        child_run_id: None,
        turns: 0,
        model: None,
        attempted_models: Vec::new(),
        model_attempts: Vec::new(),
        final_output: None,
        structured_output: None,
        session_file: None,
        // As on `synthesize_step_results`: a run cyrup could not read back — unknowable.
        output_state: crate::exec::output_state::SubagentOutputState::Unknown,
        structured_output_path: None,
        artifact_paths: None,
        transcript_path: None,
        transcript_error: None,
        acceptance: None,
        detached: false,
        detached_reason: None,
        interrupted: false,
        timed_out: false,
        timeout_recovery: None,
        context_overflow: false,
        stopped: false,
        process_signal: None,
        error: Some(diagnostic.to_string()),
        saved_output_path: None,
        tool_calls: Vec::new(),
        // As above: nothing about this result was observed from a live child.
        tool_surface: crate::exec::tool_surface::ResolvedToolSurface::default(),
        output_truncated: false,
        control_events: Vec::new(),
        progress: None,
        runner: None,
        external_process: None,
    }
}

/// Reads and parses a JSON file if it exists, returning `Ok(None)` (not an error) if the path is
/// absent. A present-but-unparseable file surfaces as a genuine `io::Error` (`InvalidData`) rather
/// than being silently treated as absent, since a corrupted status/result file is a real anomaly a
/// caller should be able to detect.
async fn read_optional_json<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> std::io::Result<Option<T>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let value = serde_json::from_slice(&bytes)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            Ok(Some(value))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Best-effort read of a bounded tail of the runner's captured stderr log, for the diagnostic
/// context R-SA-092 asks a synthesized failure to include — pi `readRunnerStartupDiagnostics`
/// (`stale-run-reconciler.ts:53-74` @v0.71.0): the last 64 KiB, trimmed, its last 30 lines, and
/// at most the last 4 000 UTF-16 code units of those (a JS string's `length`). Returns `None` (never an error) if the log is
/// missing, empty or unreadable — diagnostics enrichment must never block failure synthesis.
async fn read_stderr_tail(path: &Path) -> Option<String> {
    const MAX_BYTES: usize = 64 * 1024;
    const MAX_LINES: usize = 30;
    const MAX_UTF16_UNITS: usize = 4000;

    let bytes = tokio::fs::read(path).await.ok()?;
    let start = bytes.len().saturating_sub(MAX_BYTES);
    let content = String::from_utf8_lossy(bytes.get(start..)?)
        .trim()
        .to_string();
    if content.is_empty() {
        return None;
    }
    let lines: Vec<&str> = content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let tail = lines
        .get(lines.len().saturating_sub(MAX_LINES)..)
        .unwrap_or_default()
        .join("\n");
    // `lines.length > 4000 ? lines.slice(-4000) : lines` — a JS string's length and `slice` count
    // UTF-16 code units, so the bound is in those units (an astral character is two).
    let units: Vec<u16> = tail.encode_utf16().collect();
    if units.len() > MAX_UTF16_UNITS {
        // [CYRUP-DELTA] a cut through a surrogate pair leaves upstream holding a lone surrogate,
        // which is not Unicode and which a strict JSON reader rejects; the lossy decode here
        // renders that half-character as U+FFFD instead, and every other unit is kept as is.
        let kept = String::from_utf16_lossy(
            units
                .get(units.len() - MAX_UTF16_UNITS..)
                .unwrap_or_default(),
        );
        return Some(format!("{kept}\n[stderr tail truncated]"));
    }
    Some(tail)
}

/// Best-effort recovery of a [`crate::background::RunId`] from a [`RunPaths`]' own status-file
/// path (its parent directory name is always the run id, per [`crate::background::RunPaths::for_run`]'s
/// construction). Falls back to an empty-token id in the practically-unreachable case the path has
/// no parent/file-name component at all, since this helper is only ever used to label a synthesized
/// placeholder status and must never panic on a malformed path.
fn run_id_from_paths(paths: &RunPaths) -> crate::background::RunId {
    paths
        .run_dir
        .file_name()
        .map(|name| crate::background::RunId::from_token(name.to_string_lossy().into_owned()))
        .unwrap_or_else(|| crate::background::RunId::from_token(""))
}

// =================================================================================================
// Tests
// =================================================================================================

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use super::*;
    use crate::background::{RunId, RunMode, StepStatus};
    use std::process::Stdio;

    // =============================================================================================
    // check_pid_identity_with — the start-identity rung (VL-S4's named defect)
    // =============================================================================================

    use crate::background::session_lease::{ProcessStartIdentity, process_start_identity};

    fn identity(token: &str) -> ProcessStartIdentity {
        ProcessStartIdentity::from_token(token)
    }

    /// DoD 8 — `check_pid_liveness` is `kill(pid, 0)` and nothing else, so a RECYCLED pid reads
    /// [`Liveness::Alive`] forever. `check_pid_identity_with` is what closes that.
    ///
    /// Gutted to plain [`check_pid_liveness`]: the recycled pid reads `Alive`, the capacity slot
    /// whose runner died is retained for the life of the machine, and the retention lock whose
    /// owner died is never broken. That is exactly the defect `PARITY-GAPS.md` records for VL-S4.
    ///
    /// The three cases after the first are the COUNTER-gutting. An over-eager rung that read a
    /// missing identity, an absent expectation or an inconclusive probe as death would kill live
    /// runs — strictly worse than the hole it closes.
    #[test]
    fn check_pid_identity_with_reports_dead_for_a_recycled_pid() {
        const PID: u32 = 4242;
        let recorded = identity("linux:100");

        // Alive, under a DIFFERENT identity: the number was recycled onto another process.
        assert_eq!(
            check_pid_identity_with(
                PID,
                Some(&recorded),
                |_| Liveness::Alive,
                |_| Some(identity("linux:999")),
            ),
            Liveness::Dead,
        );

        // Alive, under the SAME identity: still the same process.
        assert_eq!(
            check_pid_identity_with(
                PID,
                Some(&recorded),
                |_| Liveness::Alive,
                |_| Some(identity("linux:100")),
            ),
            Liveness::Alive,
        );

        // Alive, and this platform cannot read an identity at all: absence is not evidence.
        assert_eq!(
            check_pid_identity_with(PID, Some(&recorded), |_| Liveness::Alive, |_| None),
            Liveness::Alive,
        );

        // Alive, and the caller recorded NO identity: there is nothing to compare.
        assert_eq!(
            check_pid_identity_with(
                PID,
                None,
                |_| Liveness::Alive,
                |_| Some(identity("linux:9"))
            ),
            Liveness::Alive,
        );

        // `Unknown` (an `EPERM`-class probe under sandboxing) is NEVER upgraded — R-SA-089.
        assert_eq!(
            check_pid_identity_with(
                PID,
                Some(&recorded),
                |_| Liveness::Unknown,
                |_| Some(identity("linux:999")),
            ),
            Liveness::Unknown,
        );

        // And `Dead` stays `Dead` without the probe ever being consulted.
        assert_eq!(
            check_pid_identity_with(
                PID,
                Some(&recorded),
                |_| Liveness::Dead,
                |_| panic!("a confirmed-dead pid must not be asked for a start identity")
            ),
            Liveness::Dead,
        );
    }

    /// The production probes, over THIS process: alive, and its real recorded identity matches
    /// itself, so the rung must not fire. A `Dead` here would mean this build declares every live
    /// process gone.
    #[test]
    fn check_pid_identity_with_over_this_live_process_is_alive() {
        let pid = std::process::id();
        let current = process_start_identity(pid);
        let ambient = |expected: Option<&ProcessStartIdentity>| {
            check_pid_identity_with(pid, expected, check_pid_liveness, process_start_identity)
        };
        assert_eq!(ambient(current.as_ref()), Liveness::Alive);
        assert_eq!(ambient(None), Liveness::Alive);
        // A fabricated identity for a pid that really is this process IS the recycled shape, and
        // is the one arm that must answer `Dead` — on a platform that can read one at all.
        // In the scheme this platform's probe writes (`linux:` here, `start:` off Linux): only
        // tokens of one scheme are compared.
        let fabricated = identity(&format!(
            "{}:0",
            current
                .as_ref()
                .map_or("linux", ProcessStartIdentity::scheme)
        ));
        let expected = if current.is_some() {
            Liveness::Dead
        } else {
            Liveness::Alive
        };
        assert_eq!(ambient(Some(&fabricated)), expected);
    }

    fn temp_paths() -> (tempfile::TempDir, RunPaths) {
        let dir = tempfile::tempdir().expect("real tempdir");
        let async_root = dir.path().join("async");
        let results_dir = dir.path().join("results");
        std::fs::create_dir_all(&async_root).expect("mkdir async_root");
        std::fs::create_dir_all(&results_dir).expect("mkdir results_dir");
        let run_id = RunId::new();
        let paths = RunPaths::for_run(&async_root, &results_dir, &run_id);
        std::fs::create_dir_all(&paths.run_dir).expect("mkdir run_dir");
        (dir, paths)
    }

    fn running_status(run_id: RunId, pid: u32, last_update: i64) -> RunStatus {
        let mut status = RunStatus::queued(run_id, RunMode::Single, Some(pid));
        status.state = RunState::Running;
        status.last_update = last_update;
        status.steps = vec![StepStatus {
            status: crate::background::StepState::Running,
            ..StepStatus::pending("researcher")
        }];
        status
    }

    /// Spawns a real child process and immediately kills+reaps it, returning a pid that is
    /// GENUINELY dead — a real OS-level fact, not a mocked one — for the "dead pid reconciles to
    /// Failed" test.
    fn spawn_and_reap_dead_pid() -> u32 {
        let mut child = std::process::Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("`true` spawns");
        let pid = child.id();
        let status = child.wait().expect("wait reaps the child");
        assert!(status.success(), "`true` must exit 0");
        pid
    }

    /// Spawns a real, genuinely long-lived child process for the "alive" tests. Returns the child
    /// handle (kept alive for the test's duration — dropping/killing it is the caller's job) and
    /// its pid.
    fn spawn_long_lived() -> (std::process::Child, u32) {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("`sleep 30` spawns");
        let pid = child.id();
        (child, pid)
    }

    // ---------------------------------------------------------------------------------------
    // Liveness classification
    // ---------------------------------------------------------------------------------------

    #[test]
    fn check_pid_liveness_reports_dead_for_a_genuinely_reaped_pid() {
        let pid = spawn_and_reap_dead_pid();
        assert_eq!(check_pid_liveness(pid), Liveness::Dead);
    }

    #[test]
    fn check_pid_liveness_reports_alive_for_a_genuinely_running_process() {
        let (mut child, pid) = spawn_long_lived();
        assert_eq!(check_pid_liveness(pid), Liveness::Alive);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn liveness_is_possibly_alive_excludes_only_dead() {
        assert!(Liveness::Alive.is_possibly_alive());
        assert!(Liveness::Unknown.is_possibly_alive());
        assert!(!Liveness::Dead.is_possibly_alive());
    }

    // ---------------------------------------------------------------------------------------
    // R-SA-088 step 1: ResultFile is always authoritative
    // ---------------------------------------------------------------------------------------

    #[tokio::test]
    async fn result_file_present_repairs_a_still_running_status_json() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);

        let status = running_status(
            run_id.clone(),
            999_999,
            crate::time::epoch_millis(SystemTime::now()),
        );
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let result = ResultFile {
            schedule_origin: None,
            id: run_id.clone(),
            run_id: run_id.clone(),
            agent: "researcher".to_string(),
            mode: RunMode::Single,
            state: RunState::Complete,
            success: true,
            cwd: paths.run_dir.clone(),
            session_file: None,
            session_id: None,
            completion_owner_id: None,
            results: Vec::new(),
            workflow_children: None,
            workflow_receipt: None,
        };
        crate::background::atomic::write_atomic_json(&paths.legacy_result_root, &result)
            .await
            .expect("write result");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            |_, _| Liveness::Alive,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.action, ReconcileAction::RepairedFromResult);
        assert_eq!(outcome.status.state, RunState::Complete);

        // The repair must actually have been persisted to disk, not just returned in-memory.
        let reread: RunStatus = serde_json::from_slice(
            &tokio::fs::read(&paths.status)
                .await
                .expect("status.json exists"),
        )
        .expect("valid JSON");
        assert_eq!(reread.state, RunState::Complete);
    }

    /// G77 — repair-from-result must carry a STOPPED terminal state onto the still-non-terminal
    /// steps as [`StepState::Stopped`], not as `Failed`.
    ///
    /// Upstream: `readResultRepairData` derives `state = data.success ? "complete" : data.state ===
    /// "stopped" ? "stopped" : …` (`stale-run-reconciler.ts:126`) and `childState` hands that
    /// overall state to each repaired step (`:145-149`), which then writes `status: state`
    /// (`:163`). Before this, every non-terminal step of a stopped run was repaired to `Failed`,
    /// erasing the stop from the status report an orchestrator reads back.
    #[tokio::test]
    async fn a_stopped_result_file_repairs_its_steps_to_stopped_not_failed() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);

        let status = running_status(
            run_id.clone(),
            999_999,
            crate::time::epoch_millis(SystemTime::now()),
        );
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let result = ResultFile {
            schedule_origin: None,
            id: run_id.clone(),
            run_id: run_id.clone(),
            agent: "researcher".to_string(),
            mode: RunMode::Single,
            state: RunState::Stopped,
            success: false,
            cwd: paths.run_dir.clone(),
            session_file: None,
            session_id: None,
            completion_owner_id: None,
            results: Vec::new(),
            workflow_children: None,
            workflow_receipt: None,
        };
        crate::background::atomic::write_atomic_json(&paths.legacy_result_root, &result)
            .await
            .expect("write result");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            |_, _| Liveness::Alive,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.action, ReconcileAction::RepairedFromResult);
        assert_eq!(outcome.status.state, RunState::Stopped);
        assert_eq!(
            outcome.status.steps[0].status,
            StepState::Stopped,
            "the in-flight step must be repaired to Stopped, not Failed: {:?}",
            outcome.status.steps[0]
        );

        // Persisted, not merely returned.
        let reread: RunStatus = serde_json::from_slice(
            &tokio::fs::read(&paths.status)
                .await
                .expect("status.json exists"),
        )
        .expect("valid JSON");
        assert_eq!(reread.state, RunState::Stopped);
        assert_eq!(reread.steps[0].status, StepState::Stopped);
    }

    #[tokio::test]
    async fn result_file_present_and_status_already_terminal_is_a_no_op() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);

        let mut status = running_status(
            run_id.clone(),
            1,
            crate::time::epoch_millis(SystemTime::now()),
        );
        status.state = RunState::Failed;
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let result = ResultFile {
            schedule_origin: None,
            id: run_id.clone(),
            run_id,
            agent: "researcher".to_string(),
            mode: RunMode::Single,
            state: RunState::Failed,
            success: false,
            cwd: paths.run_dir.clone(),
            session_file: None,
            session_id: None,
            completion_owner_id: None,
            results: Vec::new(),
            workflow_children: None,
            workflow_receipt: None,
        };
        crate::background::atomic::write_atomic_json(&paths.legacy_result_root, &result)
            .await
            .expect("write result");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            |_, _| Liveness::Dead,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.action, ReconcileAction::NoneNeeded);
        assert_eq!(outcome.status.state, RunState::Failed);
    }

    // ---------------------------------------------------------------------------------------
    // R-SA-088 step 3: not claiming Running -> nothing to reconcile
    // ---------------------------------------------------------------------------------------

    #[tokio::test]
    async fn paused_status_is_returned_unmodified() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let mut status = running_status(run_id, 42, crate::time::epoch_millis(SystemTime::now()));
        status.state = RunState::Paused;
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            |_, _| panic!("liveness must not be probed for a Paused run"),
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.action, ReconcileAction::NoneNeeded);
        assert_eq!(outcome.status.state, RunState::Paused);
    }

    #[tokio::test]
    async fn queued_status_with_no_pid_is_returned_unmodified() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let status = RunStatus::queued(run_id, RunMode::Single, None);
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            |_, _| panic!("liveness must not be probed without a numeric pid"),
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.action, ReconcileAction::NoneNeeded);
        assert_eq!(outcome.status.state, RunState::Queued);
    }

    // ---------------------------------------------------------------------------------------
    // R-SA-090: spawn grace window for a missing status.json
    // ---------------------------------------------------------------------------------------

    #[tokio::test]
    async fn missing_status_within_grace_window_is_provisional_not_failed() {
        let (_dir, paths) = temp_paths();
        let spawned_at = SystemTime::now();

        let outcome = reconcile(
            &paths,
            Some(spawned_at),
            spawned_at + Duration::from_millis(100),
            None,
            |_, _| panic!("liveness must not be probed when status.json is absent"),
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.action, ReconcileAction::NoneNeeded);
        assert_eq!(
            outcome.status.state,
            RunState::Queued,
            "within the grace window a missing status.json must be provisional (Queued), not Failed"
        );
    }

    #[tokio::test]
    async fn missing_status_past_grace_window_is_treated_as_failed() {
        let (_dir, paths) = temp_paths();
        let spawned_at = SystemTime::now();

        let outcome = reconcile(
            &paths,
            Some(spawned_at),
            spawned_at + Duration::from_secs(10),
            None,
            |_, _| panic!("liveness must not be probed when status.json is absent"),
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.status.state, RunState::Failed);
    }

    // ---------------------------------------------------------------------------------------
    // Real-pid outcome tests (the three cases this task's spec explicitly asks for)
    // ---------------------------------------------------------------------------------------

    /// A genuinely-dead pid (spawned and reaped for real, not mocked) reconciles to `Failed`, and
    /// BOTH `status.json` and a synthesized `ResultFile` are written to disk (R-SA-092).
    #[tokio::test]
    async fn genuinely_dead_pid_reconciles_to_failed_and_writes_both_files() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let dead_pid = spawn_and_reap_dead_pid();

        let mut status = running_status(
            run_id,
            dead_pid,
            crate::time::epoch_millis(SystemTime::now()),
        );
        // A real run carries its launching session; the reconciler writes the repaired result only
        // when it does (pi `stale-run-reconciler.ts:283`).
        status.session_id = crate::identity::SessionId::parse("test-session");
        // SUBA-134 — the step's declared child session name rides onto its synthesized result.
        status.steps[0].session_name = Some("researcher: map the auth flow".to_string());
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            check_pid_liveness_probing_zombie, // the REAL probe, against the REAL dead pid
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.action, ReconcileAction::SynthesizedFailure);
        assert_eq!(outcome.status.state, RunState::Failed);
        assert!(
            outcome
                .status
                .steps
                .iter()
                .all(|s| s.status == crate::background::StepState::Failed),
            "every non-terminal step must be marked Failed"
        );

        // Both files must actually exist on disk with Failed/success:false content.
        let status_bytes = tokio::fs::read(&paths.status)
            .await
            .expect("status.json exists");
        let reread_status: RunStatus = serde_json::from_slice(&status_bytes).expect("valid JSON");
        assert_eq!(reread_status.state, RunState::Failed);

        // The repaired result is published into the owning session's partition, which is where
        // its own reader resolves it — never the shared results root.
        let result_bytes = tokio::fs::read(crate::background::result_index::owned_payload_path(
            &paths.results_dir,
            &crate::identity::SessionId::parse("test-session").expect("non-empty"),
            &run_id_from_paths(&paths),
        ))
        .await
        .expect("ResultFile exists");
        let reread_result: ResultFile = serde_json::from_slice(&result_bytes).expect("valid JSON");
        assert_eq!(reread_result.state, RunState::Failed);
        assert!(!reread_result.success);
        assert!(
            !reread_result.results.is_empty(),
            "a synthesized diagnostic result must be present"
        );
        // pi `...(step.sessionName ? { sessionName: step.sessionName } : {})`
        // (`stale-run-reconciler.ts:278` @v0.71.0).
        assert_eq!(
            reread_result.results[0].session_name.as_deref(),
            Some("researcher: map the auth flow")
        );
    }

    /// SUBA-141 end to end (pi `2e280687`/#2427): a runner that dies of a signal before writing a
    /// result is reported with the exit the LAUNCHING process observed.
    ///
    /// The runner here is a real detached process launched through the production
    /// `spawn_detached_runner_observed` — a shell that `SIGKILL`s itself, which is what an OOM
    /// kill leaves: no tail, no proof of its own. The launcher's close observer finalizes the
    /// `pending` sidecar into an `unknown` proof carrying the runner instance, and the dead-pid
    /// repair names it.
    ///
    /// GUT the observer (drop the child) and the sidecar stays `pending`, so the first wait times
    /// out; GUT `with_runner_exit` and the message says `exited or disappeared`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_runner_killed_by_a_signal_reconciles_with_its_exit_code_and_signal() {
        use crate::background::process_terminal::{
            ProcessTerminal, ProofExpectation, RunnerProcessInstanceId,
            initialize_process_terminal, read_process_terminal,
        };
        use crate::background::spawn_detached::{
            RunnerCloseObserver, spawn_detached_runner_observed,
        };

        let (dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let run_dir = crate::background::RunDir::for_existing(&paths.run_dir);
        let instance = RunnerProcessInstanceId::new();
        initialize_process_terminal(&run_dir, &run_id, &instance)
            .await
            .expect("the launch's pending proof");

        let pid = spawn_detached_runner_observed(
            &crate::spawn::SpawnCommand {
                binary: std::path::PathBuf::from("/bin/sh"),
                base_args: vec!["-c".to_string(), "kill -KILL $$".to_string()],
            },
            &paths.run_dir.join("runner-config.json"),
            &paths.runner_stdout_log,
            &paths.runner_stderr_log,
            &std::collections::BTreeMap::new(),
            RunnerCloseObserver {
                run_dir: paths.run_dir.clone(),
                run_id: run_id.clone(),
                process_instance_id: instance.clone(),
                lease_root: dir.path().join("leases"),
            },
        )
        .expect("the runner starts");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let proof = loop {
            match read_process_terminal(&run_dir, ProofExpectation::new(&run_id, &instance)).await {
                Some(proof @ ProcessTerminal::Unknown { .. }) => break proof,
                _ if std::time::Instant::now() > deadline => {
                    panic!("the launcher never recorded the runner's close")
                }
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let ProcessTerminal::Unknown { instances, .. } = &proof else {
            unreachable!("matched above")
        };
        assert_eq!(instances.len(), 1, "{proof:?}");

        let mut status = running_status(
            run_id.clone(),
            pid,
            crate::time::epoch_millis(SystemTime::now()),
        );
        status.session_id = crate::identity::SessionId::parse("test-session");
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            check_pid_liveness_probing_zombie,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");
        assert_eq!(outcome.action, ReconcileAction::SynthesizedFailure);
        let error = outcome.status.steps[0].error.clone().unwrap_or_default();
        assert_eq!(
            error,
            format!(
                "Async runner process {pid} exited with code none (signal SIGKILL) before \
                 writing a result. Marked run failed by stale-run reconciliation."
            )
        );
    }

    /// pi `buildFailedRepair`'s fallback phrase: with no recorded runner exit — the sidecar still
    /// `pending`, as a runner nobody observed leaves it — the repair says the runner `exited or
    /// disappeared`, and the stderr tail follows under upstream's header.
    #[tokio::test]
    async fn an_unobserved_dead_runner_exited_or_disappeared_with_its_stderr_tail() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let dead_pid = spawn_and_reap_dead_pid();
        let mut status = running_status(
            run_id,
            dead_pid,
            crate::time::epoch_millis(SystemTime::now()),
        );
        status.session_id = crate::identity::SessionId::parse("test-session");
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");
        std::fs::write(&paths.runner_stderr_log, "boot\npanicked at runner\n\n").unwrap();

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            check_pid_liveness_probing_zombie,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");
        let reason = format!(
            "Async runner process {dead_pid} exited or disappeared before writing a result. \
             Marked run failed by stale-run reconciliation."
        );
        // pi `error: step.error ?? message` (`:250`): the whole message, tail included.
        let message = format!("{reason}\n\nRunner stderr tail:\nboot\npanicked at runner");
        assert_eq!(
            outcome.status.steps[0].error.as_deref(),
            Some(message.as_str())
        );
        let result: ResultFile = serde_json::from_slice(
            &tokio::fs::read(crate::background::result_index::owned_payload_path(
                &paths.results_dir,
                &crate::identity::SessionId::parse("test-session").expect("non-empty"),
                &run_id_from_paths(&paths),
            ))
            .await
            .expect("ResultFile exists"),
        )
        .expect("valid JSON");
        let diagnostic = serde_json::to_string(&result.results).unwrap();
        assert!(
            diagnostic.contains(&format!(
                "{reason}\\n\\nRunner stderr tail:\\nboot\\npanicked at runner"
            )),
            "{diagnostic}"
        );
    }

    /// pi `stale-run-reconciler.ts:186-188` and `:248-250` — the reconciler's own
    /// `status.processTerminal`, which is the ONLY producer of two of the ten
    /// [`ProcessTerminalReason`] arms.
    ///
    /// Without it `debug.run` prints `Status process terminal: missing` for a run whose runner was
    /// killed, where pi prints the reason — the diagnostic is simply absent, and the two arms are
    /// unreachable code sitting in an enum. Both repair paths are driven here, plus the GATE that
    /// keeps a repair pass from overwriting a verdict the ladder already reached.
    #[tokio::test]
    async fn both_repair_paths_stamp_the_reconcilers_own_process_terminal() {
        use crate::background::process_terminal::{
            ProcessTerminal, ProcessTerminalBase, ProcessTerminalState, RunnerProcessInstanceId,
        };

        // ---- step 4: the pid-probe failure synthesis -> `stale-repair` -------------------------
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let dead_pid = spawn_and_reap_dead_pid();
        let instance = RunnerProcessInstanceId::from_token("minted-at-launch");
        let mut status = running_status(
            run_id.clone(),
            dead_pid,
            crate::time::epoch_millis(SystemTime::now()),
        );
        status.session_id = crate::identity::SessionId::parse("test-session");
        // The launch's own placeholder, exactly as `initialize_process_terminal` leaves it.
        status.process_terminal = Some(ProcessTerminal::Pending {
            base: ProcessTerminalBase::new(run_id.clone(), instance.clone()),
        });
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            check_pid_liveness_probing_zombie,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");
        assert_eq!(outcome.action, ReconcileAction::SynthesizedFailure);
        let stamped = outcome
            .status
            .process_terminal
            .as_ref()
            .expect("the repair stamps its own record");
        assert_eq!(
            stamped.state(),
            ProcessTerminalState::Unknown,
            "{stamped:?}"
        );
        assert_eq!(
            stamped.reason(),
            Some(ProcessTerminalReason::StaleRepair),
            "{stamped:?}"
        );
        // `[CYRUP-DELTA]` — the run's REAL minted instance, not upstream's literal placeholder,
        // so `debug.run`'s `:53` expectation check passes and the line reads
        // `unknown (stale-repair) · runner <id>` instead of degrading to `proof-write-failed`.
        assert_eq!(
            *stamped.runner_process_instance_id(),
            instance,
            "{stamped:?}"
        );
        // It is on DISK, not merely on the returned value.
        let reread: RunStatus =
            serde_json::from_slice(&tokio::fs::read(&paths.status).await.expect("status.json"))
                .expect("valid JSON");
        assert_eq!(
            reread
                .process_terminal
                .as_ref()
                .and_then(ProcessTerminal::reason),
            Some(ProcessTerminalReason::StaleRepair)
        );

        // ---- step 1: the result-file repair -> `observer-unavailable` --------------------------
        let (_dir2, paths2) = temp_paths();
        let run_id2 = run_id_from_paths(&paths2);
        let mut status2 = running_status(
            run_id2.clone(),
            999_999,
            crate::time::epoch_millis(SystemTime::now()),
        );
        status2.process_terminal = Some(ProcessTerminal::Pending {
            base: ProcessTerminalBase::new(run_id2.clone(), instance.clone()),
        });
        crate::background::atomic::write_atomic_json(&paths2.status, &status2)
            .await
            .expect("write status");
        let result = ResultFile {
            schedule_origin: None,
            id: run_id2.clone(),
            run_id: run_id2.clone(),
            agent: "researcher".to_string(),
            mode: RunMode::Single,
            state: RunState::Complete,
            success: true,
            cwd: paths2.run_dir.clone(),
            session_file: None,
            session_id: None,
            completion_owner_id: None,
            results: Vec::new(),
            workflow_children: None,
            workflow_receipt: None,
        };
        crate::background::atomic::write_atomic_json(&paths2.legacy_result_root, &result)
            .await
            .expect("write result");
        let repaired = reconcile(
            &paths2,
            None,
            SystemTime::now(),
            None,
            check_pid_liveness_probing_zombie,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");
        assert_eq!(repaired.status.state, RunState::Complete);
        assert_eq!(
            repaired
                .status
                .process_terminal
                .as_ref()
                .and_then(ProcessTerminal::reason),
            Some(ProcessTerminalReason::ObserverUnavailable),
            "the result proves the RUN ended, never that its processes did: {:?}",
            repaired.status.process_terminal
        );

        // ---- the GATE: an existing verdict is never overwritten --------------------------------
        let (_dir3, paths3) = temp_paths();
        let run_id3 = run_id_from_paths(&paths3);
        let mut status3 = running_status(
            run_id3.clone(),
            spawn_and_reap_dead_pid(),
            crate::time::epoch_millis(SystemTime::now()),
        );
        status3.session_id = crate::identity::SessionId::parse("test-session");
        // A VALID observed proof: `validate_proof` refuses an observed record with no matching
        // runner instance (`:174`), and the status decoder applies it on the way back in — a
        // proof without this would degrade to `proof-write-failed` at READ time and the gate
        // would be tested against the wrong shape.
        status3.process_terminal = Some(ProcessTerminal::Observed {
            base: ProcessTerminalBase::new(run_id3.clone(), instance.clone()),
            observed_at: 1_700_000_000_000,
            instances: vec![
                crate::background::process_terminal::ProcessInstanceExit::Runner {
                    process_instance_id: instance.clone(),
                    close_observed_at: 1_700_000_000_000,
                    exit_code: Some(0),
                    signal: None,
                },
            ],
            canonical_session: None,
        });
        crate::background::atomic::write_atomic_json(&paths3.status, &status3)
            .await
            .expect("write status");
        let guarded = reconcile(
            &paths3,
            None,
            SystemTime::now(),
            None,
            check_pid_liveness_probing_zombie,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");
        assert_eq!(
            guarded.status.state,
            RunState::Failed,
            "the repair still ran"
        );
        assert_eq!(
            guarded
                .status
                .process_terminal
                .as_ref()
                .map(ProcessTerminal::state),
            Some(ProcessTerminalState::Observed),
            "pi's `!status.processTerminal || state === \"pending\"` gate: a proof somebody \
             already reached outranks a repair's guess: {:?}",
            guarded.status.process_terminal
        );
    }

    /// A genuinely-alive-but-stale-past-threshold pid (a REAL long-lived child, but with a fake
    /// injected clock claiming 25 hours have passed since its last update) also reconciles to
    /// `Failed` — proving OS pid reuse cannot be trusted indefinitely (R-SA-091, A-SA-13), WITHOUT
    /// an actual 24h wait in this test.
    #[tokio::test]
    async fn genuinely_alive_but_long_stale_pid_reconciles_to_failed() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let (mut child, alive_pid) = spawn_long_lived();

        let last_update = SystemTime::now() - Duration::from_secs(25 * 60 * 60);
        let status = running_status(run_id, alive_pid, crate::time::epoch_millis(last_update));
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(), // real "now" — the STALENESS comes from last_update being old
            None,
            check_pid_liveness_probing_zombie, // the REAL probe, against the REAL alive pid
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(
            outcome.action,
            ReconcileAction::SynthesizedFailure,
            "an alive-but-25h-stale pid must be reconciled to Failed, never trusted indefinitely"
        );
        assert_eq!(outcome.status.state, RunState::Failed);

        let _ = child.kill();
        let _ = child.wait();
    }

    /// A genuinely-alive-and-active pid (real long-lived child, `last_update` fresh — well inside
    /// the staleness threshold) is left `Running`, entirely unmodified — no files rewritten, no
    /// spurious failure synthesized.
    #[tokio::test]
    async fn genuinely_alive_and_active_pid_is_left_running_unmodified() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let (mut child, alive_pid) = spawn_long_lived();

        let status = running_status(
            run_id,
            alive_pid,
            crate::time::epoch_millis(SystemTime::now()),
        );
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");
        let before_bytes = tokio::fs::read(&paths.status)
            .await
            .expect("status.json exists");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            check_pid_liveness_probing_zombie, // the REAL probe, against the REAL alive pid
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(outcome.action, ReconcileAction::NoneNeeded);
        assert_eq!(outcome.status.state, RunState::Running);
        assert!(
            !paths.legacy_result_root.exists(),
            "no ResultFile should ever be synthesized for a genuinely still-active run"
        );

        // status.json on disk must be byte-identical to before reconcile ran — reconcile must not
        // have rewritten it just because it happened to inspect it.
        let after_bytes = tokio::fs::read(&paths.status)
            .await
            .expect("status.json still exists");
        assert_eq!(
            before_bytes, after_bytes,
            "reconcile must not touch status.json at all when the run is genuinely still active"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    // ---------------------------------------------------------------------------------------
    // Unknown liveness is never treated as Dead (R-SA-089)
    // ---------------------------------------------------------------------------------------

    #[tokio::test]
    async fn unknown_liveness_within_staleness_threshold_is_not_failed() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let status = running_status(
            run_id,
            123_456,
            crate::time::epoch_millis(SystemTime::now()),
        );
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            |_, _| Liveness::Unknown,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(
            outcome.action,
            ReconcileAction::NoneNeeded,
            "Unknown liveness must never be treated as Dead on its own"
        );
        assert_eq!(outcome.status.state, RunState::Running);
    }

    #[tokio::test]
    async fn unknown_liveness_past_staleness_threshold_reconciles_to_failed() {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let last_update = SystemTime::now() - Duration::from_secs(25 * 60 * 60);
        let status = running_status(run_id, 123_456, crate::time::epoch_millis(last_update));
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");

        let outcome = reconcile(
            &paths,
            None,
            SystemTime::now(),
            None,
            |_, _| Liveness::Unknown,
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");

        assert_eq!(
            outcome.action,
            ReconcileAction::SynthesizedFailure,
            "Unknown liveness past the staleness threshold reconciles via the SAME path as Alive"
        );
    }

    // ---------------------------------------------------------------------------------------
    // is_stale
    // ---------------------------------------------------------------------------------------

    #[test]
    fn is_stale_false_just_under_threshold() {
        let now = SystemTime::now();
        let last_update = crate::time::epoch_millis(now - Duration::from_secs(23 * 60 * 60));
        assert!(!is_stale(last_update, now, DEFAULT_STALE_AFTER));
    }

    #[test]
    fn is_stale_true_just_over_threshold() {
        let now = SystemTime::now();
        let last_update = crate::time::epoch_millis(now - Duration::from_secs(25 * 60 * 60));
        assert!(is_stale(last_update, now, DEFAULT_STALE_AFTER));
    }

    #[test]
    fn is_stale_handles_a_last_update_in_the_future_without_underflow() {
        let now = SystemTime::now();
        let last_update = crate::time::epoch_millis(now + Duration::from_secs(60));
        assert!(!is_stale(last_update, now, DEFAULT_STALE_AFTER));
    }

    /// SUBA-141 — pi bounds the runner stderr tail with `lines.length > 4000 ?
    /// lines.slice(-4000) : lines` (`stale-run-reconciler.ts:75` @v0.71.0): a JS string's length,
    /// i.e. UTF-16 code units. 2 500 astral characters are 5 000 units, so upstream truncates to
    /// the last 2 000 of them; a char-counted bound (2 500 <= 4 000) kept all of them.
    #[tokio::test]
    async fn the_stderr_tail_bound_counts_utf16_units_like_upstream() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runner.stderr.log");
        tokio::fs::write(&path, "\u{1F600}".repeat(2500))
            .await
            .expect("write log");
        let tail = read_stderr_tail(&path).await.expect("a tail");
        assert_eq!(
            tail,
            format!("{}\n[stderr tail truncated]", "\u{1F600}".repeat(2000))
        );

        // A cut through a surrogate pair: `y` plus 1 999 emoji are 3 999 units, so the 4 000th
        // is the low half of the emoji before them, which renders as U+FFFD.
        tokio::fs::write(&path, format!("{}y", "\u{1F600}".repeat(2001)))
            .await
            .expect("write log");
        let tail = read_stderr_tail(&path).await.expect("a tail");
        assert_eq!(
            tail,
            format!(
                "\u{FFFD}{}y\n[stderr tail truncated]",
                "\u{1F600}".repeat(1999)
            )
        );
    }

    // ---------------------------------------------------------------------------------------
    // SUBA-159 — liveness is scoped to the PID namespace (pi `stale-run-reconciler.ts:446-461`
    // @ad11b7ab)
    // ---------------------------------------------------------------------------------------

    const RUNNER_SCOPE: &str = "pid:[4026531836]";
    const OTHER_SCOPE: &str = "pid:[4026532999]";

    /// Writes a running status for a pid absent from the observer, stamped with `recorded`, whose
    /// last update is `age` ago, then reconciles it as an observer in `observed`. Returns the
    /// outcome and every `probe_zombie` flag the probe was called with.
    async fn reconcile_scoped(
        recorded: Option<&str>,
        observed: Option<&str>,
        age: Duration,
        probe: Liveness,
    ) -> (ReconcileOutcome, Vec<bool>) {
        let (_dir, paths) = temp_paths();
        let run_id = run_id_from_paths(&paths);
        let now = SystemTime::now();
        let mut status = running_status(run_id, 777_777, crate::time::epoch_millis(now - age));
        status.pid_namespace_scope = recorded.map(str::to_string);
        crate::background::atomic::write_atomic_json(&paths.status, &status)
            .await
            .expect("write status");
        let flags = std::sync::Mutex::new(Vec::new());
        let outcome = reconcile(
            &paths,
            None,
            now,
            observed,
            |_, probe_zombie| {
                flags.lock().expect("flags").push(probe_zombie);
                probe
            },
            DEFAULT_SPAWN_GRACE,
            DEFAULT_STALE_AFTER,
        )
        .await
        .expect("reconcile succeeds");
        (outcome, flags.into_inner().expect("flags"))
    }

    fn step_error(outcome: &ReconcileOutcome) -> String {
        outcome.status.steps[0].error.clone().unwrap_or_default()
    }

    #[tokio::test]
    async fn a_cross_namespace_esrch_is_not_death_inside_the_stale_window() {
        let fresh = Duration::from_secs(60);
        let (outcome, flags) =
            reconcile_scoped(Some(RUNNER_SCOPE), Some(OTHER_SCOPE), fresh, Liveness::Dead).await;
        assert_eq!(outcome.action, ReconcileAction::NoneNeeded);
        assert_eq!(outcome.status.state, RunState::Running);
        // A zombie in this namespace says nothing about a pid from another one.
        assert_eq!(flags, vec![false]);

        // An observer with no scope at all (a non-Linux host sharing the run tree) cannot match
        // a recorded one either (pi `:447`).
        let (outcome, _) = reconcile_scoped(Some(RUNNER_SCOPE), None, fresh, Liveness::Dead).await;
        assert_eq!(outcome.action, ReconcileAction::NoneNeeded);
    }

    #[tokio::test]
    async fn a_cross_namespace_run_fails_only_once_stale_and_says_it_could_not_be_probed() {
        let stale = DEFAULT_STALE_AFTER + Duration::from_secs(60);
        let (outcome, _) =
            reconcile_scoped(Some(RUNNER_SCOPE), Some(OTHER_SCOPE), stale, Liveness::Dead).await;
        assert_eq!(outcome.action, ReconcileAction::SynthesizedFailure);
        let error = step_error(&outcome);
        assert!(
            error.starts_with(
                "Async runner PID 777777 cannot be probed from this process; status has not \
                 updated for "
            ),
            "{error}"
        );
        assert!(
            error.contains(
                "so stale-run reconciliation marked the run failed because PID ownership is \
                 unverified."
            ),
            "{error}"
        );

        // pi `:457` — a pid that answered is "still live", in the same sentence.
        let (outcome, _) = reconcile_scoped(
            Some(RUNNER_SCOPE),
            Some(RUNNER_SCOPE),
            stale,
            Liveness::Alive,
        )
        .await;
        assert!(
            step_error(&outcome).starts_with("Async runner PID 777777 is still live; "),
            "{}",
            step_error(&outcome)
        );
    }

    #[tokio::test]
    async fn a_matching_or_absent_scope_still_fails_a_dead_pid_at_once() {
        let fresh = Duration::from_secs(60);
        let (outcome, flags) = reconcile_scoped(
            Some(RUNNER_SCOPE),
            Some(RUNNER_SCOPE),
            fresh,
            Liveness::Dead,
        )
        .await;
        assert_eq!(outcome.action, ReconcileAction::SynthesizedFailure);
        // Same namespace: a local zombie IS evidence about this runner (pi `:450-451`).
        assert_eq!(flags, vec![true]);

        // A status from a build without the field probes exactly as before.
        let (outcome, flags) =
            reconcile_scoped(None, Some(RUNNER_SCOPE), fresh, Liveness::Dead).await;
        assert_eq!(outcome.action, ReconcileAction::SynthesizedFailure);
        assert!(
            step_error(&outcome).starts_with("Async runner process 777777 "),
            "{}",
            step_error(&outcome)
        );
        assert_eq!(flags, vec![false]);
    }

    #[test]
    fn the_stat_state_field_is_read_after_the_last_close_paren() {
        assert!(stat_reports_zombie("4242 (runner) Z 1 4242 4242 0 -1"));
        // The comm field may itself contain ") " — pi reads after the LAST one.
        assert!(stat_reports_zombie("4242 (a) S (b) Z 1 4242"));
        assert!(!stat_reports_zombie("4242 (a) Z (b) S 1 4242"));
        assert!(!stat_reports_zombie("4242 (runner) S 1 4242 4242 0 -1"));
        assert!(!stat_reports_zombie("4242 (runner)"));
        assert!(!stat_reports_zombie(""));
    }

    #[test]
    fn the_runner_scope_is_persisted_as_pid_namespace_scope() {
        let mut status = RunStatus::queued(RunId::new(), RunMode::Single, Some(1));
        let absent = serde_json::to_value(&status).expect("serialize");
        assert!(absent.get("pidNamespaceScope").is_none());
        status.pid_namespace_scope = Some(RUNNER_SCOPE.to_string());
        let value = serde_json::to_value(&status).expect("serialize");
        assert_eq!(value["pidNamespaceScope"], RUNNER_SCOPE);
        let back: RunStatus = serde_json::from_value(value).expect("deserialize");
        assert_eq!(back.pid_namespace_scope.as_deref(), Some(RUNNER_SCOPE));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_reads_its_own_pid_namespace() {
        let scope = current_pid_namespace_scope();
        if std::path::Path::new("/proc/self/ns/pid").exists() {
            let scope = scope.expect("a readable namespace link");
            assert!(scope.starts_with("pid:["), "{scope}");
        }
    }

    /// SUBA-159 fold-in (pi #2606, `stale-run-reconciler.ts:363-369` @ad11b7ab): an unreaped
    /// child answers `kill(pid, 0)`, so only the `/proc/<pid>/stat` probe sees it is gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unreaped_zombie_is_dead_only_when_the_zombie_probe_is_asked_for() {
        let mut child = std::process::Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("`true` spawns");
        let pid = child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let stat_path = format!("/proc/{pid}/stat");
        while !std::fs::read_to_string(&stat_path).is_ok_and(|stat| stat_reports_zombie(&stat)) {
            assert!(
                std::time::Instant::now() < deadline,
                "child never became a zombie"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(check_pid_liveness(pid), Liveness::Alive);
        assert_eq!(
            check_pid_liveness_probing_zombie(pid, false),
            Liveness::Alive
        );
        assert_eq!(check_pid_liveness_probing_zombie(pid, true), Liveness::Dead);
        child.wait().expect("reap");
    }
}
