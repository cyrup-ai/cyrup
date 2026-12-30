//! The literal OS-subprocess spawn boundary: binary resolution, argv/env construction, bounded
//! parallel fan-out over real child processes, the linear chain/workflow graph, the depth-
//! recursion guard, git-worktree cwd isolation, and signal-escalation cancellation (func-SA
//! §5.3; arch-SA §6.4).
//!
//! # The mandated mechanism, concretely, in this file
//!
//! Every requirement this module implements traces back to func-SA §1.1's binding, non-negotiable
//! mechanism: a subagent run is ALWAYS a genuine OS subprocess re-exec of the `cyrup` binary
//! itself. [`resolve_spawn_command`] resolves *which* binary through a five-tier ladder — a
//! `CYRUP_SUBAGENT_BINARY` override, then `std::env::current_exe()` **if that path still exists**,
//! then this process's own INODE via [`PROC_SELF_EXE`] (which is what keeps a spawn working after
//! a rebuild replaces the running image, and hands the child a byte-identical build), then the
//! deleted-marker-stripped path, then a `PATH` lookup — [`ChildSpawnSpec`] describes exactly
//! how to invoke it, and [`SpawnedChild`] wraps the resulting real `tokio::process::Command`
//! child, reading its stdout as NDJSON one line at a time — never an in-process object graph,
//! never an in-process nested-agent turn loop, never an event-relay standing in for the child's
//! own execution.
//! Cancellation delegates entirely to [`crate::spawn::signal::terminate`]'s real SIGINT->SIGTERM
//! ->SIGKILL OS-signal escalation (R-SA-059) — this module never invents a second, competing
//! termination mechanism.
//!
//! This module owns the single-child spawn boundary itself (R-SA-045/046/047/048/057/058/067/068)
//! plus, via [`parallel`], the bounded-concurrency fan-out built directly on top of it
//! (R-SA-049/050/051/066/069); [`chain_graph`] and [`worktree`] are siblings built on top of
//! those same primitives.

pub mod bounded_argv;
pub mod chain_graph;
pub mod cleanup_plan;
pub mod depth;
pub mod dynamic_fanout;
pub mod git_env;
pub mod intercom_target;
pub mod nested_events;
pub mod nested_path;
pub mod nested_render;
pub mod parallel;
pub mod signal;
pub mod worktree;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cyrup_core::CancelToken;
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, ChildStdout};
use tokio::sync::Mutex as AsyncMutex;

use crate::error::SubagentError;
// The per-line output cap lives with the rest of the child-protocol port (pi keeps it in
// `runs/shared/child-protocol.ts`, which this crate maps onto `exec/`), but it belongs on the READ
// side of the spawn boundary — this is the only place a child's raw bytes enter the parent.
use crate::exec::child_protocol::{
    BoundedByteTail, BoundedLineReader, BoundedLineStream, BoundedRead, MAX_CHILD_STDERR_BYTES,
    ProtocolOutputLimit, format_protocol_output_limit,
};
use crate::jsonl::BoundedJsonlWriter;

/// Threshold (characters) above which the task prompt MUST be written to a temp file and passed
/// as an `@<tempfile>` argv reference instead of a literal argument, to stay well clear of OS
/// argv-length limits (R-SA-047; func-SA target: 8000 characters).
pub const TASK_ARGV_INLINE_THRESHOLD: usize = 8000;

/// pi `SUBAGENT_TASK_DELIVERY_ENV = "PI_SUBAGENT_TASK_DELIVERY"` (`runs/shared/pi-args.ts:83`
/// @v0.64.0, added at v0.48.0) in this crate's `CYRUP_` naming family — the operator's override
/// for HOW the task text reaches the child. Upstream's rationale (`pi-args.ts:76-82`): endpoint
/// protection (EDR) pre-execution command-line scanning may deny exec of a child whose argv embeds
/// a long natural-language task, which surfaces as an immediate zero-activity SIGKILL; file
/// delivery keeps the task out of argv entirely.
pub const TASK_DELIVERY_ENV: &str = "CYRUP_SUBAGENT_TASK_DELIVERY";

/// pi `SubagentTaskDelivery = "auto" | "file"` (`pi-args.ts:85`): the two delivery modes the env
/// override can select. Any value other than (case-insensitive, trimmed) `file` is `Auto`, as
/// upstream's `resolveSubagentTaskDelivery` (`:87-93`) — there is no third mode and no error path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskDelivery {
    /// Literal argv when short enough, a `0600` spill file otherwise (the pre-existing rule).
    #[default]
    Auto,
    /// Always the spill file, regardless of length.
    File,
}

/// pi `resolveSubagentTaskDelivery(env)` (`pi-args.ts:87-93`): `env[...]?.trim().toLowerCase()
/// === "file" ? "file" : "auto"`, over an injected lookup so the decision is testable without
/// touching process env. Only [`TASK_DELIVERY_ENV`] is consulted (the upstream
/// `PI_SUBAGENT_TASK_DELIVERY` spelling is no longer honoured).
#[must_use]
pub fn resolve_task_delivery(get: &dyn Fn(&str) -> Option<String>) -> TaskDelivery {
    let raw = get(TASK_DELIVERY_ENV);
    match raw {
        Some(value) if value.trim().eq_ignore_ascii_case("file") => TaskDelivery::File,
        _ => TaskDelivery::Auto,
    }
}

/// The host-platform input to [`should_deliver_task_via_file`] — pi's `platform: NodeJS.Platform`
/// argument narrowed to the one distinction the rule draws (`platform === "darwin"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDeliveryHost {
    /// macOS: every task is file-delivered (pi `c68611d9` @v0.63.0, "keep macOS subagent tasks
    /// out of argv").
    MacOs,
    /// Any other platform: only the length rule applies.
    Other,
}

impl TaskDeliveryHost {
    /// The platform this binary was compiled for.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Other
        }
    }
}

/// pi `shouldDeliverTaskViaFile(task, delivery, platform)` (`pi-args.ts:95-102` @v0.64.0):
/// `delivery === "file" || platform === "darwin" || task.length > TASK_ARG_LIMIT`. The length
/// leg is this crate's pre-existing [`TASK_ARGV_INLINE_THRESHOLD`] rule (counted in `char`s, as
/// it always was here, where pi counts UTF-16 units).
#[must_use]
pub fn should_deliver_task_via_file(
    task: &str,
    delivery: TaskDelivery,
    host: TaskDeliveryHost,
) -> bool {
    delivery == TaskDelivery::File
        || host == TaskDeliveryHost::MacOs
        || task.chars().count() > TASK_ARGV_INLINE_THRESHOLD
}

/// Bounded wait for a child that has emitted a final message but neither exits nor releases
/// stdio promptly afterward (R-SA-068) — long enough to absorb ordinary process-teardown latency
/// (flushing buffered writes, closing file descriptors) without masking a genuinely hung child
/// behind an indefinite wait.
pub const FINAL_DRAIN_TIMEOUT: Duration = Duration::from_millis(2000);

/// Bounded wait for the concurrent stderr pump ([`CapturedStderr`]) to observe EOF, applied when a
/// failed run reads back the child's trailing stderr. By the time it is read the child is dead and
/// its closed write end EOFs the pipe immediately, so this only exists so a pathological pipe (a
/// grandchild that inherited the fd and is still holding it open) degrades to "report the tail we
/// have so far" rather than blocking the run.
const STDERR_PUMP_JOIN_TIMEOUT: Duration = Duration::from_millis(2000);

/// Read size for the stderr pump. stderr is diagnostic text, not protocol data (R-SA-046) — this
/// only has to keep the OS pipe from filling, so a modest buffer is right.
const STDERR_PUMP_CHUNK_BYTES: usize = 8 * 1024;

/// The env var carrying an override for which binary [`resolve_spawn_command`] re-execs
/// (R-SA-045 tier 1). Mirrors pi-subagents' `PI_SUBAGENT_PI_BINARY`.
pub const SUBAGENT_BINARY_ENV_VAR: &str = "CYRUP_SUBAGENT_BINARY";

/// Companion to [`SUBAGENT_BINARY_ENV_VAR`], carrying that binary's [`SpawnCommand::base_args`]
/// as a **JSON array of strings**, so the environment tier can express a WHOLE [`SpawnCommand`]
/// rather than half of one. Without it a child that re-execs from its inherited environment
/// rebuilds the override binary with its required leading argv silently dropped — the case
/// [`SpawnCommand::base_args`] is documented as existing for (a platform wrapper such as a
/// Windows launcher shim) is invoked correctly at hop 1 and wrongly at every hop after it.
///
/// JSON rather than a separator: an argv entry may contain spaces, commas, quotes or newlines, so
/// no delimiter is safe, and a NUL delimiter is impossible — POSIX `environ` holds NUL-terminated
/// strings and [`std::process::Command`] fails the spawn on an interior NUL. This is the only
/// structured payload among this crate's env vars; the rest carry a scalar or a comma-joined list
/// of names (`MCP_DIRECT_TOOLS`).
///
/// Read ONLY when [`SUBAGENT_BINARY_ENV_VAR`] is set and non-blank: every later tier resolves
/// this crate's own binary, which by construction needs no leading argv, so honouring a stray
/// value there would let the environment inject argv into an ordinary production run.
pub const SUBAGENT_BINARY_ARGS_ENV_VAR: &str = "CYRUP_SUBAGENT_BINARY_ARGS";

/// The literal fallback executable name ([`resolve_spawn_command`] tier 5), resolved via `PATH` by
/// the OS/`tokio` when no image of this process is reachable on disk at all.
const FALLBACK_BINARY_NAME: &str = "cyrup";

/// Linux's per-process magic symlink to the image this process is executing
/// ([`resolve_spawn_command`] tier 3).
///
/// Not a path in the ordinary sense: the kernel resolves it directly to the executing inode, with
/// no directory lookup, so it stays valid for this process's entire lifetime **even after the
/// original file is renamed over or unlinked outright** (`cargo build` replacing
/// `target/debug/cyrup` under a live session does exactly that). `execve` through it therefore
/// cannot fail with `ENOENT` while we are alive.
///
/// It is also strictly MORE correct than re-execing a path: it gives the child the byte-identical
/// image the parent is running, whereas the parent's original path may by now hold a different
/// build entirely (a rebuild puts the NEW binary there) and `PATH` may hold an unrelated install.
/// A subagent child must match its parent's protocol, agent definitions and flag surface, so
/// "same inode" is the requirement, not "same path".
///
/// Absent on macOS/Windows, where the existence probe simply falls through to the next tier — no
/// `#[cfg]` needed, and tier 3 stays unit-testable on any platform via the injected predicate.
const PROC_SELF_EXE: &str = "/proc/self/exe";

/// The marker Linux appends to `/proc/<pid>/exe` once the running image's inode is unlinked.
///
/// `std::env::current_exe()` reads that symlink and hands the suffixed string back as `Ok(..)`,
/// **not** `Err(..)`, which is why tier 2 must probe for existence rather than trusting the `Ok`.
const DELETED_EXE_MARKER: &str = " (deleted)";

/// Recover the real on-disk path from a `current_exe()` result carrying [`DELETED_EXE_MARKER`]
/// ([`resolve_spawn_command`] tier 4 — the route for platforms without [`PROC_SELF_EXE`]).
///
/// Returns `None` when there is no marker (the ordinary case), when the path is not UTF-8, or when
/// stripping would leave an empty path.
///
/// Performs **no I/O**: the caller applies the injected existence predicate, keeping
/// [`resolve_spawn_command_from`] deterministically testable without touching the filesystem.
/// Because the caller probes the UNSTRIPPED path first, a file genuinely named `foo (deleted)`
/// that exists is used verbatim and never reaches this function — which is what makes stripping
/// exact rather than a heuristic.
fn strip_deleted_exe_marker(exe: &Path) -> Option<PathBuf> {
    let stripped = exe.to_str()?.strip_suffix(DELETED_EXE_MARKER)?;
    (!stripped.is_empty()).then(|| PathBuf::from(stripped))
}

/// The resolved target binary + any base argv this crate's own build of `cyrup` always needs
/// ahead of the per-run arguments [`ChildSpawnSpec`] appends (R-SA-045).
///
/// `base_args` is currently always empty for cyrup (a single statically linked binary with no
/// interpreter/wrapper-script indirection to thread through, unlike pi-subagents' Node/Windows
/// `.cmd` dance) — the field is retained so a future platform-specific wrapper requirement (e.g.
/// a Windows launcher shim) has a place to attach extra leading argv without changing every call
/// site that constructs a [`ChildSpawnSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnCommand {
    /// The resolved, executable path (or bare name, in the tier-5 `PATH`-lookup fallback case).
    pub binary: PathBuf,
    /// Argv entries that must precede every per-run argument this crate appends.
    pub base_args: Vec<String>,
}

impl SpawnCommand {
    /// The `argv[0]` to present to the child, when it must differ from [`Self::binary`].
    ///
    /// [`resolve_spawn_command`] tier 3 execs through [`PROC_SELF_EXE`], which would otherwise
    /// make the child see `argv[0] == "/proc/self/exe"` and show that in `ps` and in clap's
    /// program name — unhelpful when reading a fleet of subagent children. Presenting the real
    /// program name keeps that output honest without changing WHICH inode is executed.
    ///
    /// Derived rather than stored: a field on [`SpawnCommand`] would break all 93 struct literals
    /// that construct one across this workspace, for a value that is a pure function of
    /// [`Self::binary`]. The match is exact (not a `/proc` prefix heuristic) because tier 3 emits
    /// exactly one path; an operator who points [`SUBAGENT_BINARY_ENV_VAR`] at that same magic
    /// link wants identical treatment, so tier 1 landing here is correct too.
    ///
    /// `None` means "let the child's `argv[0]` default to [`Self::binary`]", which is right for
    /// every other tier since those already name a real program path.
    #[must_use]
    pub fn arg0(&self) -> Option<&'static str> {
        (self.binary == Path::new(PROC_SELF_EXE)).then_some(FALLBACK_BINARY_NAME)
    }
}

/// Resolve which `cyrup` binary a spawned child re-execs, extending R-SA-045's priority ladder so
/// it is TOTAL — no reachable state yields an unspawnable command:
///
/// 1. `CYRUP_SUBAGENT_BINARY`, if set and non-blank (verbatim, no further resolution) — the
///    override escape hatch this crate's own tests use to substitute a scripted test binary.
/// 2. `std::env::current_exe()`, **only if that path still exists** — the default for both a
///    released install and `cargo run`. First because it keeps `argv[0]` and `ps` output natural.
/// 3. [`PROC_SELF_EXE`], if present — reached when this process's own image was replaced or
///    deleted while running (a rebuild of `target/debug/cyrup` under a live session), which makes
///    `current_exe()` return an `Ok(..)` path that no longer exists. Re-execs this process's
///    INODE, so it cannot `ENOENT` and the child is byte-identical to its parent.
/// 4. The [`DELETED_EXE_MARKER`]-stripped form of tier 2's path, if it exists — the same recovery
///    for platforms without `/proc`.
/// 5. The literal string `"cyrup"`, resolved via `PATH` at spawn time — a genuine last resort (no
///    `/proc`, no image on disk, or `current_exe()` itself failed). Never treated as a hard error
///    since a `PATH`-relative fallback is still a reasonable last resort per R-SA-045's own text,
///    but logged, because the child may then be a different build than this parent.
///
/// This function never fails: every tier either produces a usable [`SpawnCommand`] or falls
/// through to the next, and the final tier is infallible by construction. On Linux tier 3 makes
/// that guarantee stronger than "never fails to RETURN" — it never fails to SPAWN.
#[must_use]
pub fn resolve_spawn_command() -> SpawnCommand {
    resolve_spawn_command_from(
        |key| std::env::var(key).ok(),
        std::env::current_exe,
        Path::exists,
    )
}

/// The pure core of [`resolve_spawn_command`], parameterized over the env lookup, the
/// `current_exe` resolver and the on-disk existence probe so the whole ladder can be exercised
/// deterministically in unit tests without mutating real process environment state or touching
/// the filesystem (`std::env::set_var`/`remove_var` are `unsafe` as of the 2024 edition; this
/// crate is `#![forbid(unsafe_code)]`, so tests inject closures instead of touching the real
/// environment at all — mirrors `spawn::depth`'s identical `resolve_effective_depth`/
/// `resolve_effective_depth_from` split).
///
/// `path_exists` is the Rust analog of the `existsSync` dependency pi-subagents injects into its
/// own resolver (`runs/shared/pi-spawn.ts:47`) and applies to every candidate it returns
/// (`isRunnableNodeScript`, `:60-65`) — the discipline this port previously lacked at tier 2.
/// Note it is a genuine liveness probe, not merely a directory-entry check: `Path::exists` stats
/// through [`PROC_SELF_EXE`]'s magic link to the live inode, so tier 3 reports `true` even when
/// the original file is gone.
fn resolve_spawn_command_from(
    env_lookup: impl Fn(&str) -> Option<String>,
    current_exe: impl FnOnce() -> std::io::Result<PathBuf>,
    path_exists: impl Fn(&Path) -> bool,
) -> SpawnCommand {
    // Tier 1 — operator intent, verbatim.
    if let Some(bin) = env_lookup(SUBAGENT_BINARY_ENV_VAR)
        && !bin.trim().is_empty()
    {
        return SpawnCommand {
            binary: PathBuf::from(bin),
            // Absent, empty and unparseable all mean "no leading argv" — the behaviour before
            // this var existed — so this branch still cannot fail and the never-fails contract
            // documented above holds.
            base_args: env_lookup(SUBAGENT_BINARY_ARGS_ENV_VAR)
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default(),
        };
    }

    let exe = current_exe();

    // Tier 2 — the running binary's real path, while it is still there. Probed BEFORE any
    // stripping, so a file genuinely named `… (deleted)` that exists is honoured verbatim.
    if let Ok(exe) = &exe
        && path_exists(exe)
    {
        return SpawnCommand {
            binary: exe.clone(),
            base_args: Vec::new(),
        };
    }

    // Tier 3 — re-exec our own inode. This is the tier that turns a rebuild-while-running from
    // ENOENT into a correct spawn, and it is the only candidate that survives the image being
    // deleted outright. Deliberately NOT `#[cfg]`-gated: `/proc/self/exe` simply does not exist
    // on macOS/Windows, so the probe falls through there on its own, leaving one code path on
    // every platform and keeping this branch testable anywhere through `path_exists`.
    let proc_self_exe = Path::new(PROC_SELF_EXE);
    if path_exists(proc_self_exe) {
        tracing::debug!(
            stale = ?exe.as_ref().ok(),
            "current_exe() no longer resolves to a file on disk (this process's image was \
             replaced or removed while running); re-execing this process's own inode via \
             {PROC_SELF_EXE}, which yields a child byte-identical to this parent"
        );
        return SpawnCommand {
            binary: proc_self_exe.to_path_buf(),
            base_args: Vec::new(),
        };
    }

    // Tier 4 — no `/proc` (non-Linux): recover the path the kernel marked deleted.
    if let Ok(exe) = &exe
        && let Some(recovered) = strip_deleted_exe_marker(exe)
        && path_exists(&recovered)
    {
        tracing::warn!(
            stale = %exe.display(),
            recovered = %recovered.display(),
            "this process's executable was replaced while running and {PROC_SELF_EXE} is \
             unavailable; re-execing the rebuilt binary at the same path, which may be a \
             different build than this parent"
        );
        return SpawnCommand {
            binary: recovered,
            base_args: Vec::new(),
        };
    }

    // Tier 5 — PATH.
    match &exe {
        Ok(stale) => tracing::warn!(
            stale = %stale.display(),
            "no on-disk image and no {PROC_SELF_EXE}; falling back to PATH-resolved \
             \"{FALLBACK_BINARY_NAME}\", which may be a different build than this parent"
        ),
        Err(error) => tracing::warn!(
            %error,
            "current_exe() failed; falling back to PATH-resolved \"{FALLBACK_BINARY_NAME}\", \
             which may be a different build than this parent"
        ),
    }
    SpawnCommand {
        binary: PathBuf::from(FALLBACK_BINARY_NAME),
        base_args: Vec::new(),
    }
}

/// Everything needed to spawn exactly one child subprocess (R-SA-045/046/047/048).
///
/// Built by the caller (the foreground executor, a parallel-fan-out worker, or the background
/// runner's step driver — none of which are implemented in this file) and consumed by
/// [`SpawnedChild::spawn`]. Every field here maps to one concrete piece of the spawn contract:
/// `command` is *what* binary to run (R-SA-045), `args` and `task`/`task_arg` together are the
/// argv base contract (R-SA-047), `env_overlay` is the overlay half of the inherit-then-overlay
/// ordering (R-SA-048; the "inherit" half is `tokio::process::Command`'s own default behavior —
/// see [`SpawnedChild::spawn`]'s doc comment), `cwd` is the working directory (worktree isolation,
/// when present, sets this to a dedicated worktree path rather than a shared cwd), and
/// `temp_files` tracks any `@<tempfile>` argv reference so it can be cleaned up on every exit path
/// (R-SA-067).
#[derive(Debug, Clone)]
pub struct ChildSpawnSpec {
    /// The resolved binary + any mandatory leading argv (R-SA-045).
    pub command: SpawnCommand,
    /// Argv entries appended after `command.base_args`, in order — everything except the task
    /// prompt itself (mode flags, `--model`, tools-allowlist flag, `--session`, etc.). The task
    /// prompt argument (literal or `@<tempfile>`) is appended last by [`ChildSpawnSpec::build_argv`]
    /// so every call site builds the final argv through that method rather than
    /// hand-assembling the ordering itself.
    pub args: Vec<String>,
    /// The task prompt, already resolved to its final argv form: either the literal prompt text
    /// (short enough to pass directly) or an `@<tempfile>` reference (R-SA-047, task length over
    /// [`TASK_ARGV_INLINE_THRESHOLD`] characters).
    pub task_arg: String,
    /// Environment overlay applied ON TOP of the child's fully inherited environment (R-SA-048).
    /// This crate MUST NEVER call `env_clear()` anywhere in the spawn path — see
    /// [`SpawnedChild::spawn`]'s doc comment for exactly how inherit-then-overlay ordering is
    /// achieved.
    pub env_overlay: HashMap<String, String>,
    /// The child's working directory.
    pub cwd: PathBuf,
    /// Temp files created while building this spec (long task text written to disk per
    /// R-SA-047, or a system-prompt-override temp file) that MUST be removed after the child
    /// exits, on both the success and failure paths (R-SA-067). [`SpawnedChild::spawn`] takes
    /// ownership of this list and [`SpawnedChild::terminate`]/the drain-then-exit path in
    /// [`SpawnedChild::spawn`]'s caller are responsible for invoking [`cleanup_temp_files`] — see
    /// that function's doc comment for the exact contract.
    pub temp_files: Vec<PathBuf>,
}

impl ChildSpawnSpec {
    /// Resolves `task` into its final argv form per R-SA-047: a literal argument when short
    /// enough, or an `@<tempfile>` reference (writing `task` to a freshly created temp file
    /// registered in `temp_files`) when [`should_deliver_task_via_file`] says so — the task
    /// exceeds [`TASK_ARGV_INLINE_THRESHOLD`], the host is macOS, or the operator set
    /// [`TASK_DELIVERY_ENV`] to `file`.
    ///
    /// This is the imperative shell: it reads the delivery override from the process environment
    /// and the host from the build target, then delegates to [`Self::resolve_task_arg_with`], which
    /// takes both as explicit inputs (pi `pi-args.ts:822`: `input.taskDelivery ??
    /// resolveSubagentTaskDelivery()`).
    ///
    /// `temp_dir` is the directory the temp file is created in (callers normally pass a
    /// per-run scratch directory so cleanup can be verified/scoped independently of the OS-wide
    /// temp directory).
    ///
    /// # Errors
    ///
    /// Returns [`SubagentError::Spawn`] if the temp file cannot be created or written.
    pub fn resolve_task_arg(
        task: &str,
        temp_dir: &Path,
    ) -> Result<(String, Option<PathBuf>), SubagentError> {
        let delivery = resolve_task_delivery(&|name| std::env::var(name).ok());
        Self::resolve_task_arg_with(task, temp_dir, delivery, TaskDeliveryHost::current())
    }

    /// [`Self::resolve_task_arg`] with the delivery mode and host platform passed in explicitly.
    ///
    /// # Errors
    ///
    /// Returns [`SubagentError::Spawn`] if the temp file cannot be created or written.
    pub fn resolve_task_arg_with(
        task: &str,
        temp_dir: &Path,
        delivery: TaskDelivery,
        host: TaskDeliveryHost,
    ) -> Result<(String, Option<PathBuf>), SubagentError> {
        if !should_deliver_task_via_file(task, delivery, host) {
            return Ok((task.to_string(), None));
        }
        let file_name = format!("subagent-task-{}.txt", uuid::Uuid::now_v7().as_simple());
        let path = temp_dir.join(file_name);
        write_private(&path, task)?;
        let arg = format!("@{}", path.display());
        Ok((arg, Some(path)))
    }

    /// SUBA-030 — spill the composed persona/system prompt to a `0600` file in `temp_dir` and
    /// return its path, a 1:1 port of pi `buildPiArgs`' prompt-file block
    /// (`runs/shared/pi-args.ts:570-585` @v0.43.0).
    ///
    /// Upstream writes the prompt UNCONDITIONALLY — there is no size threshold, unlike the task
    /// spill at `:588` — into the same `mkdtemp` scratch directory, then pushes
    /// `--system-prompt`/`--append-system-prompt` and the PATH as two separate argv elements. The
    /// file name is `<stem>.md` where `stem` is `promptFileStem ?? "prompt"` with every character
    /// outside JS's `[\w.-]` replaced by `_` (`:572`); upstream's only two callers pass the agent
    /// name (`foreground/execution.ts:329`, `background/subagent-runner.ts:1337`).
    ///
    /// The persona therefore never appears in the child's `/proc/<pid>/cmdline`, which is the
    /// disclosure half of SUBA-030, and can never hit `MAX_ARG_STRLEN`/`E2BIG`, which is its
    /// availability half.
    ///
    /// # Errors
    ///
    /// Returns [`SubagentError::Spawn`] if the prompt file cannot be created or written.
    pub fn resolve_system_prompt_arg(
        prompt: &str,
        stem: &str,
        temp_dir: &Path,
    ) -> Result<PathBuf, SubagentError> {
        let path = temp_dir.join(format!("{}.md", sanitize_prompt_file_stem(stem)));
        write_private(&path, prompt)?;
        Ok(path)
    }

    /// Full argv for `tokio::process::Command::args`, in the mandated order: `command.base_args`,
    /// then `args`, then the task prompt argument last.
    #[must_use]
    pub fn build_argv(&self) -> Vec<String> {
        let mut argv = Vec::with_capacity(self.command.base_args.len() + self.args.len() + 1);
        argv.extend(self.command.base_args.iter().cloned());
        argv.extend(self.args.iter().cloned());
        argv.push(self.task_arg.clone());
        argv
    }
}

/// pi `(input.promptFileStem ?? "prompt").replace(/[^\w.-]/g, "_")` (`runs/shared/pi-args.ts:572`
/// @v0.43.0). JS `\w` is exactly `[A-Za-z0-9_]`, so the retained set is ASCII alphanumerics plus
/// `_`, `.` and `-`; EVERY other character — including non-ASCII letters, which
/// `char::is_alphanumeric` would wrongly keep — becomes `_`.
///
/// An empty or all-blank stem degrades to pi's own `"prompt"` default rather than producing a
/// hidden `.md` file: upstream reaches the default through `?? "prompt"` on an absent field, and a
/// caller that passes an unnamed agent is expressing the same "no stem" condition.
#[must_use]
pub fn sanitize_prompt_file_stem(stem: &str) -> String {
    if stem.trim().is_empty() {
        return "prompt".to_string();
    }
    stem.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// SUBA-030 — write `contents` to `path` with mode `0600`, matching pi's
/// `fs.writeFileSync(taskFilePath, …, { mode: 0o600 })` (`runs/shared/pi-args.ts:593` @v0.43.0;
/// the system-prompt file at `:579` uses the same mode).
///
/// The spill was a bare `std::fs::write` under the process umask — world-readable on a default
/// `022` umask — while this module's own doc at [`cleanup_temp_files`] already called these
/// *"the 0600 task/system-prompt temp files"*. The code's documentation asserted a mode the code
/// never set; that internal contradiction is what SUBA-030 named.
///
/// `mode` is applied at CREATE time rather than by a follow-up `set_permissions`, so there is no
/// window in which the file exists with the task text and the umask's permissions.
fn write_private(path: &Path, contents: &str) -> Result<(), SubagentError> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(SubagentError::Spawn)?;
        file.write_all(contents.as_bytes())
            .map_err(SubagentError::Spawn)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // **[CYRUP-DELTA]** pi `runs/shared/pi-args.ts:593`: Node's `mode` option is a no-op on
        // Windows too, so this matches upstream's own behaviour rather than diverging from it.
        std::fs::write(path, contents).map_err(SubagentError::Spawn)
    }
}

// Where a child's stdout lines are typed.
//
// This module deliberately defines NO event schema of its own. It used to: a narrow
// `NdjsonEvent` with `#[serde(tag = "type", rename_all = "snake_case")]` and no
// `rename_all_fields`, whose `tool_execution_*` variants required snake_case payload keys
// (`call_id`, `name`, `is_error`) that the real producer — `cyrup --mode json`, whose
// `cyrup_agent::AgentEvent` carries `rename_all_fields = "camelCase"` — never emits. A known
// `type` tag with a missing required field fails the WHOLE line's deserialize, and
// `#[serde(other)]` only rescues an unknown *tag*, so that parser silently yielded `None` for
// exactly the two events it existed to observe. Every line was then parsed a second time, from
// the identical bytes, by [`crate::exec::ndjson::parse_line`].
//
// So the spawn boundary is now a pure line source: it reads, tees (R-SA-058), and hands back the
// raw line text. [`crate::exec::ndjson::SubagentEvent`] is the crate's single NDJSON schema and
// [`crate::exec::ndjson::parse_line`] its single parse — one shape to keep in step with the
// producer, so a newly added child event has exactly one place to be taught.

/// One live spawned child; owns the kill-escalation state machine (R-SA-059) and the raw NDJSON
/// stdout read loop (R-SA-057/058).
///
/// Per arch-SA §5.1's ownership invariant, a `SpawnedChild` is owned by exactly one task at a
/// time — never shared bare across threads (mirrors arch-08 §5.1's "single-thread-per-Store"
/// invariant for WASM instances, applied here to child-process ownership instead).
/// One step of a child's stdout read loop, as returned by [`SpawnedChild::next_event_or_exit`].
///
/// [`SpawnedChild::next_event`] can only ever report "a line" or "EOF", which silently assumes EOF
/// always arrives once the child is done. It does not: stdout's write end is inherited by every
/// descendant, so a child that exits while a surviving grandchild still holds that pipe produces
/// **no EOF at all**. A read loop with only those two outcomes waits forever on something that can
/// never happen. [`Self::Exited`] is the missing third outcome.
#[derive(Debug)]
pub enum ChildStep {
    /// A stdout line arrived — its raw text, exactly as read and already teed — or reading/teeing
    /// it failed, exactly as [`SpawnedChild::next_event`] reports it. Typing the line is
    /// [`crate::exec::ndjson::parse_line`]'s job, not this boundary's.
    Line(Result<String, SubagentError>),
    /// stdout reached EOF: the ordinary end of a well-behaved child.
    Eof,
    /// The process exited while its stdout is STILL OPEN (a surviving grandchild inherited the
    /// write end). Buffered lines written before the exit may still be readable, so the caller
    /// should keep draining under a bounded window rather than stopping here — but it must no
    /// longer wait on an EOF that will never come.
    Exited(std::io::Result<std::process::ExitStatus>),
    /// The child emitted a single stdout line larger than
    /// [`crate::exec::child_protocol::MAX_CHILD_PENDING_LINE_BYTES`] with no newline, and it was
    /// not a projectable aggregate record (pi `failProtocol`, `execution.ts:1026-1041`). The read
    /// loop is over — nothing further will ever be read from this stdout — and the caller must
    /// terminate the child and fail the attempt with this diagnostic.
    ProtocolLimit(ProtocolOutputLimit),
}

pub struct SpawnedChild {
    /// The live child process — `Option` ONLY so [`SpawnedChild::terminate_with_graces`] can hand
    /// the `Child` to [`signal::terminate_with_graces`] by value while this type still implements
    /// [`Drop`] (SUBA-039). Rust forbids moving a field out of a type with a `Drop` impl, and the
    /// guard is worth the `Option`: see the `impl Drop` below for what it prevents. `None` only
    /// after the child has been handed to the escalation ladder, i.e. only inside a method that
    /// consumes `self`.
    child: Option<tokio::process::Child>,
    /// The child's stdout, read through the BOUNDED line reader (pi `createBoundedLineReader`,
    /// `child-protocol.ts:244`) rather than `tokio::io::Lines`. The distinction is not cosmetic:
    /// `Lines` grows one `String` until it sees a `\n`, so a child emitting one enormous line grows
    /// the PARENT's heap without bound. This reader caps a single line at 16 MiB, recovers the two
    /// redundant aggregate records (`turn_end`/`agent_end`) that can legitimately exceed it, and
    /// surfaces anything else as [`ChildStep::ProtocolLimit`].
    stdout: BoundedLineStream<ChildOutput>,
    /// The child's stderr, being drained CONCURRENTLY with the run by a background pump task from
    /// the moment the child is spawned — see [`CapturedStderr`] for why that concurrency is
    /// load-bearing rather than an optimisation. R-SA-046: stderr is diagnostic, never protocol
    /// data, but on a non-zero exit its trailing content is surfaced into the run's error (pi
    /// `execution.ts:686`), so the executor moves the accumulated tail out via
    /// [`SpawnedChild::take_stderr`] before consuming the child. `None` once taken.
    stderr: Option<CapturedStderr>,
    /// Raw NDJSON stdout lines, teed unmodified as they are read (R-SA-058), written lazily via
    /// [`SpawnedChild::next_event`] rather than buffered and flushed at exit. Size-capped at
    /// [`crate::jsonl::DEFAULT_JSONL_CAP_BYTES`] per file (R-SA-136/146): once the cap is reached,
    /// further lines are silently dropped without erroring this run or corrupting the lines
    /// already written — see [`BoundedJsonlWriter`] for the exact contract.
    jsonl_writer: BoundedJsonlWriter,
    /// Temp files (long task text, system-prompt overrides) to remove once this child exits, on
    /// both the success and failure paths (R-SA-067) — see [`cleanup_temp_files`].
    temp_files: Vec<PathBuf>,
    /// Whether the underlying process has been confirmed to have exited (stdout hit EOF and
    /// `wait()` has been called) — tracked so [`SpawnedChild::terminate`] and any caller-side
    /// drain-then-exit path never double-`wait()` the same child.
    exited: bool,
    /// SUBA-100 — `Some` for a child that is NOT a local process: a pane-native child on a Herdr
    /// saved machine, whose stdout and stderr arrive through the in-process placed-run relay
    /// ([`SpawnedChild::relayed`]). `child` is then `None` from the start.
    relay: Option<RelayedExit>,
}

/// SUBA-100 — the exit half of a relayed child: the relay task's handle, which resolves to the
/// remote child's exit code, and that code once observed (a `JoinHandle` resolves only once).
#[derive(Debug)]
struct RelayedExit {
    handle: tokio::task::JoinHandle<i32>,
    status: Option<std::process::ExitStatus>,
}

impl RelayedExit {
    /// Wait for the relay to end and record the child's exit status.
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let code = (&mut self.handle).await.map_err(|error| {
            std::io::Error::other(format!("the placed-run relay failed: {error}"))
        })?;
        let status = exit_status_from_code(code);
        self.status = Some(status);
        Ok(status)
    }
}

/// A process exit status carrying `code` — how a relayed child's in-band exit code reaches the
/// exit classification every local child's status goes through.
#[cfg(unix)]
fn exit_status_from_code(code: i32) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt as _;
    std::process::ExitStatus::from_raw((code & 0xff) << 8)
}

/// A process exit status carrying `code`.
#[cfg(windows)]
fn exit_status_from_code(code: i32) -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt as _;
    std::process::ExitStatus::from_raw(u32::try_from(code).unwrap_or(1))
}

/// Where a [`SpawnedChild`]'s stdout bytes come from: the local process's pipe, or — SUBA-100 —
/// the placed-run relay's in-process stream.
#[derive(Debug)]
enum ChildOutput {
    Process(ChildStdout),
    Relay(tokio::io::DuplexStream),
}

impl tokio::io::AsyncRead for ChildOutput {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Process(pipe) => std::pin::Pin::new(pipe).poll_read(cx, buf),
            Self::Relay(stream) => std::pin::Pin::new(stream).poll_read(cx, buf),
        }
    }
}

/// SUBA-100 — the parts of a relayed child: its stdout and stderr streams and the task that
/// resolves to its exit code (see [`SpawnedChild::relayed`]).
#[derive(Debug)]
pub struct RelayedChild {
    /// The child's NDJSON stdout, as relayed.
    pub stdout: tokio::io::DuplexStream,
    /// The child's stderr tail and any relay diagnostic.
    pub stderr: tokio::io::DuplexStream,
    /// Resolves to the child's exit code once every stdout byte has been written.
    pub exit: tokio::task::JoinHandle<i32>,
}

impl SpawnedChild {
    /// SUBA-100 — a child that runs on a Herdr saved machine and is observed through the
    /// in-process placed-run relay rather than a local process: the SAME line reader, tee,
    /// stderr capture and exit classification a local child gets, with [`Self::id`] `None` (there
    /// is no local process to signal) and termination stopping the relay (the placed run's owner
    /// closes the remote pane).
    ///
    /// # Errors
    /// The `.jsonl` tee artifact cannot be created.
    pub async fn relayed(relayed: RelayedChild, jsonl_path: &Path) -> Result<Self, SubagentError> {
        let RelayedChild {
            stdout,
            stderr,
            exit,
        } = relayed;
        let jsonl_writer = match BoundedJsonlWriter::create(jsonl_path).await {
            Ok(writer) => writer,
            Err(error) => {
                exit.abort();
                return Err(SubagentError::Spawn(error));
            }
        };
        Ok(Self {
            child: None,
            stdout: BoundedLineStream::stdout(ChildOutput::Relay(stdout)),
            stderr: Some(CapturedStderr::pump(stderr)),
            jsonl_writer,
            temp_files: Vec::new(),
            exited: false,
            relay: Some(RelayedExit {
                handle: exit,
                status: None,
            }),
        })
    }

    /// Spawn `spec` as a real child OS process (R-SA-045/046/047/048).
    ///
    /// Stdio wiring is exactly `stdin: null, stdout: piped, stderr: piped` (R-SA-046) — this
    /// crate's mandated mechanism has no use for writing to a child's stdin (communication is
    /// one-directional, parent-reads-child's-stdout-only, per func-SA §1.1), so stdin is closed
    /// rather than left inherited (which would otherwise let a child block waiting on terminal
    /// input it will never receive). stderr is piped (not merged into stdout) so the NDJSON
    /// stream on stdout is never interleaved with diagnostic/log text a child may write to
    /// stderr; stderr lines are still drained (never left to fill the pipe buffer and stall the
    /// child) but are not treated as protocol data.
    ///
    /// # Environment inheritance and overlay order (R-SA-048)
    ///
    /// The child's environment MUST inherit the parent process's full environment, then have
    /// `spec.env_overlay` layered on top, with overlay values always winning over inherited
    /// values of the same name. This crate achieves that ordering with NO special-cased merge
    /// logic: `tokio::process::Command::new` starts every command with the parent's environment
    /// already fully inherited by default, and `env_clear()` is never called anywhere in this
    /// crate (a `grep`-verifiable invariant every call site here and in `spawn::depth`/
    /// `spawn::signal` upholds); calling `.envs(spec.env_overlay)` afterward merges the overlay
    /// on top of that unmodified inherited base, so `tokio::process::Command`'s own environment-
    /// merge semantics — last write wins for a given key — is exactly the inherit-then-overlay
    /// ordering R-SA-048 requires. See `tests::env_overlay_wins_over_inherited_value_of_the_same_name`
    /// for a real-process proof of this ordering (not merely an assertion about `Command`'s
    /// documented behavior).
    ///
    /// # Temp-file cleanup on the constructor's OWN failure paths (R-SA-067)
    ///
    /// This function takes `spec` BY VALUE, so on every early error return the
    /// [`ChildSpawnSpec::temp_files`] list — which is the only record of the 0600 task/system-prompt
    /// temp files written by [`ChildSpawnSpec::resolve_task_arg`] — would simply be dropped, with
    /// no `SpawnedChild` ever constructed for [`SpawnedChild::terminate`]/[`SpawnedChild::finish`]
    /// to clean up from. The production call site (`exec/mod.rs`'s attempt driver) turns an `Err`
    /// here into a failed attempt record and moves on, so nothing downstream ever learns those
    /// paths existed. A missing/non-executable `cyrup` binary is the ordinary way this happens, and
    /// it happens once per fallback attempt — so a leak here is a *repeating* leak of world-
    /// readable-to-the-owner prompt text into the scratch dir. Every error return therefore routes
    /// through [`cleanup_temp_files`] first. This mirrors pi, which cleans the temp dir on the
    /// spawn-error path exactly as it does on the normal close path (`execution.ts` v0.34.0:
    /// `proc.on("error", …)` → `cleanupTempDir(tempDir)` at :797, matching :756 on `close`).
    ///
    /// # Errors
    ///
    /// Returns [`SubagentError::Spawn`] if the child fails to spawn, or if the `.jsonl` tee
    /// artifact cannot be created.
    pub async fn spawn(mut spec: ChildSpawnSpec, jsonl_path: &Path) -> Result<Self, SubagentError> {
        // `temp_files` is lifted out of `spec` up front so the single `Err` arm below owns it on
        // every failure path, and the `Ok` arm hands the very same list to the constructed child.
        let temp_files = std::mem::take(&mut spec.temp_files);
        match Self::spawn_wired(&spec, jsonl_path).await {
            Ok((child, stdout, stderr, jsonl_writer)) => Ok(Self {
                child: Some(child),
                stdout: BoundedLineStream::stdout(ChildOutput::Process(stdout)),
                // Pumped from THIS instant, before anything can await the child — pi attaches its
                // own `proc.stderr.on("data", …)` handler at the same point (`execution.ts:1056`).
                stderr: Some(CapturedStderr::pump(stderr)),
                jsonl_writer,
                temp_files,
                exited: false,
                relay: None,
            }),
            Err(err) => {
                // R-SA-067: the child never came into existence (or never became observable), so
                // this is the only cleanup opportunity these paths will ever get.
                cleanup_temp_files(&temp_files);
                Err(err)
            }
        }
    }

    /// The fallible half of [`SpawnedChild::spawn`]: everything that can fail, borrowing `spec` so
    /// its `temp_files` stay owned by the caller and can be cleaned up on any error. Returns the
    /// four pieces `spawn` assembles into a `SpawnedChild`.
    ///
    /// Note the ordering guarantee this split preserves: the child is spawned LAST-but-one and the
    /// `.jsonl` writer is created after it, so a writer-creation failure leaves a live child. That
    /// child is `start_kill`ed here rather than orphaned — see the call site below.
    async fn spawn_wired(
        spec: &ChildSpawnSpec,
        jsonl_path: &Path,
    ) -> Result<
        (
            tokio::process::Child,
            ChildStdout,
            ChildStderr,
            BoundedJsonlWriter,
        ),
        SubagentError,
    > {
        let argv = spec.build_argv();

        let mut command = tokio::process::Command::new(&spec.command.binary);
        command
            .args(&argv)
            .current_dir(&spec.cwd)
            .envs(&spec.env_overlay) // R-SA-048: overlay layered on top of the inherited base;
            // `env_clear()` is deliberately never called anywhere in this crate.
            .stdin(std::process::Stdio::null()) // R-SA-046
            .stdout(std::process::Stdio::piped()) // R-SA-046
            .stderr(std::process::Stdio::piped()); // R-SA-046
        #[cfg(unix)]
        {
            // Tier 3 of `resolve_spawn_command` execs through `/proc/self/exe`, whose `argv[0]`
            // would otherwise show up as that magic-link path in `ps` and in the child's own clap
            // program name. Present the real program name instead; this changes only `argv[0]`,
            // never WHICH inode is executed. `None` for every other tier, which already names a
            // real program path. `arg0` is an inherent method on `tokio::process::Command` under
            // `cfg(unix)`, so no extension-trait import is needed here either.
            if let Some(arg0) = spec.command.arg0() {
                command.arg0(arg0);
            }

            // Give each child its own process group so this crate's own signal-escalation
            // ladder (`spawn::signal::terminate`, R-SA-059) can target exactly this child (and
            // any of its own descendants) without racing the parent orchestrator's own signal
            // disposition — mirrors `cyrup_tools::ops::local`'s existing convention for spawned
            // subprocesses. `process_group` is an inherent method on `tokio::process::Command`
            // itself (not a `std::os::unix::process::CommandExt` extension trait method), so no
            // extra trait import is needed here.
            //
            // This makes the child a process-group LEADER (pgid == pid), which is exactly the
            // condition `spawn::signal::send_signal` detects in order to signal `-pgid` rather
            // than the bare pid. The two halves are a pair: detaching the group without also
            // switching the kill target would leave every escalation stage unable to reach the
            // descendants the subagent is blocked on, AND leave that subtree orphaned (detached
            // from the terminal's foreground group, so not even the user's Ctrl-C reaches it)
            // after stage 3. See `send_signal`'s docs for the full rationale.
            command.process_group(0);
        }

        let mut child = command.spawn().map_err(SubagentError::Spawn)?;

        // Past this point a real OS process is alive but no `SpawnedChild` exists yet, so nothing
        // downstream can ever reap or signal it — every remaining failure kills it here rather
        // than orphaning a detached process group (see `command.process_group(0)` above) that
        // would otherwise outlive the whole run holding its pipes open.
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.start_kill();
            return Err(SubagentError::Spawn(std::io::Error::other(
                "child stdout/stderr not piped",
            )));
        };

        let jsonl_writer = match BoundedJsonlWriter::create(jsonl_path).await {
            Ok(writer) => writer,
            Err(err) => {
                let _ = child.start_kill();
                return Err(SubagentError::Spawn(err));
            }
        };

        Ok((child, stdout, stderr, jsonl_writer))
    }

    /// The OS process id of the live child, when available (the child may already have exited
    /// and been reaped, in which case `tokio` no longer exposes a pid).
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(tokio::process::Child::id)
    }

    /// Read and return the next raw line of the child's NDJSON stdout (R-SA-057/058).
    ///
    /// Per line: the raw bytes are teed, unmodified, to the `.jsonl` artifact file FIRST (R-SA-058
    /// — "as they are read", not buffered and written at exit), then the line's text is handed
    /// back verbatim. This method does NOT parse: it is a pure line-source, and typing a line is
    /// [`crate::exec::ndjson::parse_line`]'s job — the crate's single NDJSON schema (see the
    /// comment above [`SpawnedChild`] for why there is no second one here). R-SA-026's tolerance
    /// therefore lives entirely at that parse: an unparseable line still arrives here, still gets
    /// teed, and is simply skipped by the caller's fold rather than aborting the read loop. The
    /// caller drives its own progress/status state from the events it parses out; this method
    /// maintains no progress state of its own.
    ///
    /// Returns `None` once the child's stdout stream reaches EOF (the child closed its stdout,
    /// normally because it exited). A tee-write failure surfaces as `Some(Err(..))` rather than
    /// silently dropping the line — losing the on-disk audit artifact is treated as a real error,
    /// unlike a parse failure downstream, which is tolerated.
    pub async fn next_event(&mut self) -> Option<Result<String, SubagentError>> {
        let line = match self.stdout.next().await {
            BoundedRead::Line(line) => line,
            BoundedRead::Eof => return None,
            // This method cannot express the limit as its own outcome (that is
            // [`ChildStep::ProtocolLimit`], on the richer `next_event_or_exit`), so it degrades to
            // the error channel carrying the same formatted diagnostic — never to a silent EOF,
            // which would report an over-limit child as a clean end of stream.
            BoundedRead::Limit(limit) => {
                return Some(Err(SubagentError::Spawn(std::io::Error::other(
                    format_protocol_output_limit(&limit),
                ))));
            }
            BoundedRead::Err(err) => return Some(Err(SubagentError::Spawn(err))),
        };

        if let Err(err) = self.jsonl_writer.write_line(&line).await {
            return Some(Err(SubagentError::Spawn(err)));
        }

        Some(Ok(line))
    }

    /// [`SpawnedChild::next_event`], plus the third outcome that method cannot express: the process
    /// exiting while its stdout stays open. See [`ChildStep`] for why that is not hypothetical.
    ///
    /// The race lives INSIDE this method on purpose. A caller cannot put `next_event()` and
    /// `wait()` in two arms of its own `tokio::select!` — both need `&mut SpawnedChild`, so the
    /// borrow checker rejects it. That is why the executor's read loop had no exit arm at all: not
    /// an oversight about the failure mode, a structural block on expressing it. Racing the two
    /// disjoint fields behind a single `&mut` borrow is what unblocks it.
    ///
    /// `biased` with stdout FIRST is load-bearing: when a line and the exit are ready in the same
    /// poll, the line wins, so a child's final output is never dropped in favour of its own exit
    /// signal. Both halves are cancellation-safe (`Lines::next_line` retains partial data in its
    /// buffer; `Child::wait` records the status), which the surrounding loop already depends on —
    /// it has raced `next_event()` against cancel/deadline arms since it was written.
    ///
    /// After an [`ChildStep::Exited`] the child is marked reaped and this method degrades to a pure
    /// stdout read, so a caller that keeps draining never double-`wait()`s.
    pub async fn next_event_or_exit(&mut self) -> ChildStep {
        let Self {
            child,
            stdout,
            jsonl_writer,
            exited,
            relay,
            ..
        } = self;

        let read = match (*exited, child.as_mut(), relay.as_mut()) {
            (false, Some(child), _) => tokio::select! {
                biased;
                line = stdout.next() => line,
                status = cyrup_core::child_exit::child_exit(child.wait()) => {
                    *exited = true;
                    return ChildStep::Exited(status);
                }
            },
            // SUBA-100 — a relayed child's "exit" is its relay ending, which happens only after
            // every stdout byte was written; `biased` still lets a buffered line win the race.
            (false, None, Some(relay)) => tokio::select! {
                biased;
                line = stdout.next() => line,
                status = relay.wait() => {
                    *exited = true;
                    return ChildStep::Exited(status);
                }
            },
            // Already reaped — or, structurally unreachable while a caller still holds `&mut self`,
            // the `Child` was handed to the escalation ladder by `terminate_with_graces` (which
            // consumes `self`). Either way: degrade to a pure stdout read, exactly as the reaped
            // case already did, so a caller that keeps draining never double-`wait()`s.
            _ => stdout.next().await,
        };

        let line = match read {
            BoundedRead::Line(line) => line,
            BoundedRead::Eof => return ChildStep::Eof,
            BoundedRead::Limit(limit) => return ChildStep::ProtocolLimit(limit),
            BoundedRead::Err(err) => return ChildStep::Line(Err(SubagentError::Spawn(err))),
        };

        if let Err(err) = jsonl_writer.write_line(&line).await {
            return ChildStep::Line(Err(SubagentError::Spawn(err)));
        }

        ChildStep::Line(Ok(line))
    }

    /// Move the handle on the child's already-running stderr pump out of this [`SpawnedChild`], so
    /// the executor can read the accumulated tail after the child is consumed by
    /// [`SpawnedChild::terminate`]/[`SpawnedChild::finish`] and surface it into the run's error on a
    /// non-zero exit (pi `execution.ts:686`).
    ///
    /// This does NOT start the draining — [`SpawnedChild::spawn`] already did, and it has been
    /// running ever since. Taking the handle late (or never) is therefore safe: the pipe is being
    /// consumed either way. Returns an empty capture on the second and later calls. stderr is not
    /// protocol data (R-SA-046) — this is purely for the diagnostic-into-error surfacing, never for
    /// parsing NDJSON.
    #[must_use]
    pub fn take_stderr(&mut self) -> CapturedStderr {
        self.stderr.take().unwrap_or_else(CapturedStderr::empty)
    }

    /// Wait, with a bounded timeout, for a child that has already emitted its final message to
    /// exit and release its own stdio on its own (R-SA-068) — a "final drain" grace period that
    /// exists purely to avoid treating an otherwise-successful run as hung just because process
    /// teardown (flushing buffered writes, closing file descriptors) takes a little longer than
    /// the last NDJSON line's arrival.
    ///
    /// Returns `Ok(Some(status))` if the child exits within [`FINAL_DRAIN_TIMEOUT`]; `Ok(None)`
    /// if the timeout elapses first (the caller should then fall back to
    /// [`SpawnedChild::terminate`]'s real signal-escalation ladder rather than waiting forever);
    /// `Err` only on a genuine `wait()` I/O failure.
    ///
    /// This is deliberately NOT itself an escalation step — R-SA-068 explicitly frames the final
    /// drain as "without needing a hard-kill escalation for an otherwise-successful run": a
    /// timeout here does not send any signal, it only tells the caller the bounded wait is over
    /// so *they* can decide whether to escalate.
    pub async fn wait_final_drain(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        if let Some(relay) = self.relay.as_mut() {
            if self.exited {
                return Ok(relay.wait().await.ok());
            }
            return tokio::select! {
                biased;
                result = relay.wait() => {
                    let status = result?;
                    self.exited = true;
                    Ok(Some(status))
                }
                () = tokio::time::sleep(FINAL_DRAIN_TIMEOUT) => Ok(None),
            };
        }
        let Some(child) = self.child.as_mut() else {
            // Structurally unreachable: the `Child` is taken only by `terminate_with_graces`, which
            // consumes `self`. Reported as "not confirmed exited" rather than fabricating a status.
            return Ok(None);
        };
        if self.exited {
            return Ok(cyrup_core::child_exit::child_exit(child.wait()).await.ok());
        }
        tokio::select! {
            biased;
            result = cyrup_core::child_exit::child_exit(child.wait()) => {
                let status = result?;
                self.exited = true;
                Ok(Some(status))
            }
            () = tokio::time::sleep(FINAL_DRAIN_TIMEOUT) => Ok(None),
        }
    }

    /// Drive the child through the SIGINT -> (grace) -> SIGTERM -> (grace) -> SIGKILL escalation
    /// ladder (R-SA-059), raced against `cancel`, and return once the OS process is CONFIRMED
    /// gone. Delegates entirely to [`crate::spawn::signal::terminate`] — this method exists only
    /// to also guarantee temp-file cleanup (R-SA-067) runs on this path, since `terminate` itself
    /// has no knowledge of `ChildSpawnSpec::temp_files`.
    ///
    /// Temp-file cleanup (R-SA-067) happens here unconditionally, regardless of which escalation
    /// stage actually confirmed termination — both the success path (child exits cleanly on its
    /// own, reached via [`SpawnedChild::wait_final_drain`] returning `Some`, in which case the
    /// caller need not call this method at all but temp-file cleanup must still happen; see
    /// [`cleanup_temp_files`]) and the failure/cancellation path (this method) MUST clean up.
    ///
    /// # Errors
    ///
    /// Returns an `Err` only if the underlying `wait()` call itself fails at the OS/tokio level;
    /// signal-send failures are swallowed by [`crate::spawn::signal::terminate`] per that
    /// function's own documented contract.
    pub async fn terminate(
        self,
        cancel: &CancelToken,
    ) -> std::io::Result<signal::TerminationOutcome> {
        self.terminate_with_graces(cancel, signal::EscalationGraces::default())
            .await
    }

    /// [`SpawnedChild::terminate`] with the ladder's two inter-rung grace periods supplied
    /// explicitly — see [`signal::EscalationGraces`]. Production goes through
    /// [`SpawnedChild::terminate`]; this exists so a test can assert WHICH escalation rung ended
    /// the child without that assertion secretly depending on the OS reaping it inside a
    /// one-second wall clock.
    ///
    /// # Errors
    ///
    /// Identical to [`SpawnedChild::terminate`]'s.
    pub async fn terminate_with_graces(
        mut self,
        cancel: &CancelToken,
        graces: signal::EscalationGraces,
    ) -> std::io::Result<signal::TerminationOutcome> {
        self.exited = true;
        if let Some(mut relay) = self.relay.take() {
            // SUBA-100 — there is no local process to signal: stopping the relay IS terminating
            // this view of the child, and the placed run's owner closes the remote pane.
            let status = match relay.status {
                Some(status) => status,
                None => {
                    relay.handle.abort();
                    match relay.wait().await {
                        Ok(status) => status,
                        Err(_) => exit_status_from_code(143),
                    }
                }
            };
            return Ok(signal::TerminationOutcome {
                status,
                stage: signal::EscalationStage::Sigterm,
                signal_name: None,
            });
        }
        let Some(child) = self.child.take() else {
            // Structurally unreachable (the `Child` is taken only here, and this method consumes
            // `self`), and deliberately not a panic: this crate forbids them outside tests.
            cleanup_temp_files(&self.temp_files);
            return Err(std::io::Error::other(
                "subagent child was already consumed by the escalation ladder",
            ));
        };
        let outcome = signal::terminate_with_graces(child, cancel, graces).await;
        cleanup_temp_files(&self.temp_files); // R-SA-067: cleaned up on this (failure/cancel) path too
        outcome
    }

    /// Explicit cleanup for the success path: once the caller has confirmed the child exited on
    /// its own (via [`SpawnedChild::wait_final_drain`] or by observing stdout EOF), it MUST call
    /// this to release the `.jsonl` writer handle and remove any temp files (R-SA-067) — the
    /// counterpart to [`SpawnedChild::terminate`]'s cleanup on the failure/cancellation path.
    /// Consuming `self` makes it a compile-time error to keep using a `SpawnedChild` after
    /// either exit path has run.
    pub fn finish(mut self) {
        // SUBA-039: `finish`'s documented precondition is "the caller has CONFIRMED the child
        // exited on its own", so record that confirmation before the value drops. Without it the
        // new `Drop` guard below would read `exited: false` on a perfectly healthy success path
        // and SIGKILL the child's process group — which on the success path means killing whatever
        // descendants the child deliberately left running, a behaviour neither cyrup nor pi has.
        self.exited = true;
        cleanup_temp_files(&self.temp_files); // R-SA-067: cleaned up on this (success) path too
    }
}

/// SUBA-039 — the RAII guard that keeps an ABANDONED subagent child from orphaning its whole
/// detached process group.
///
/// # Why this exists at all: a JS→Rust mechanism gap, not a missing feature
///
/// pi never passes `detached`, so its children stay in pi's own process group and a terminal
/// signal reaches the whole tree however a promise unwinds; and a JS `async` function always
/// settles, so pi's cleanup on the failure path always runs. Neither guarantee exists here. This
/// crate deliberately puts every child in its OWN group (`command.process_group(0)`, so the
/// escalation ladder can reach the child's descendants — see [`signal::terminate`]), and a Rust
/// future can be DROPPED at any `.await`. A `select!` arm that wins, a `tokio::time::timeout` that
/// fires, a `JoinHandle::abort`, or a host abandoning the tool call therefore drops the drive
/// future mid-run — and the only two paths that signalled the child ([`SpawnedChild::terminate`])
/// or cleaned up after it ([`SpawnedChild::finish`]) are *success-shaped* calls that never happen.
///
/// What is left behind is not one process: it is a re-exec'd `cyrup` plus whatever `cargo`/`npm`/
/// `git`/nested subagent it was blocked in, in a process group that `process_group(0)` has already
/// detached from the terminal's foreground group — so the user's own Ctrl-C cannot reach it and it
/// runs for the machine's uptime.
///
/// # Why `kill_on_drop(true)` is NOT the fix
///
/// tokio's `kill_on_drop` targets the bare pid. The direct child is exactly the process this
/// crate cares least about: it is the descendants — the ones `process_group(0)` exists to make
/// reachable — that survive a pid-only kill. This guard sends the group kill instead, through the
/// same [`signal::send_sigkill`] the ladder's own final rung uses, which negates the pid only when
/// the child genuinely LEADS its group (`getpgid(pid) == pid`) and otherwise falls back to the
/// single pid — never signalling a group this process merely belongs to.
///
/// # What it does, and what it deliberately does not
///
/// * Temp files (R-SA-067) are removed on EVERY drop, which is what finally makes that cleanup
///   unconditional; the explicit calls in `finish`/`terminate_with_graces` are retained (removal
///   is idempotent) because they document the two ordinary paths.
/// * The kill fires only when the child was never confirmed exited (`exited == false`) and is
///   still owned here. Every ordinary path — `wait_final_drain` returning a status,
///   `next_event_or_exit` observing `Exited`, `finish`, `terminate` — has already set `exited`, so
///   on those paths this is a pure no-op and no signal is sent.
/// * It cannot `await`, so it does not wait for the group to die. It does not have to: `kill(-pgid,
///   SIGKILL)` is not catchable and not maskable. Dropping the `tokio::process::Child` afterwards
///   hands the pid to tokio's orphan queue, which reaps it on the next `SIGCHLD` — so this leaves
///   no zombie either.
/// * The group kill does not reach a descendant that left the group: the child's `bash` tool starts
///   every command in a session of its own. Those are listed before the child is signalled and
///   killed with it ([`signal::send_sigkill_to_tree`], SUBA-217), as the escalation ladder does.
impl Drop for SpawnedChild {
    fn drop(&mut self) {
        cleanup_temp_files(&self.temp_files);
        if let Some(relay) = self.relay.take() {
            // SUBA-100 — an abandoned relayed child: stop the relay (its ssh processes die with it,
            // `kill_on_drop`); the remote child lives in its pane, never under this process.
            relay.handle.abort();
        }
        if self.exited {
            return;
        }
        let Some(mut child) = self.child.take() else {
            return;
        };
        tracing::warn!(
            pid = ?child.id(),
            "subagent child dropped without terminate()/finish(); SIGKILLing its process group \
             (SUBA-039) so the detached subtree is not orphaned"
        );
        // SUBA-217 — the group kill reaches what stayed in the child's group; what the child's
        // `bash` tool started in sessions of its own is listed first and killed with it.
        signal::send_sigkill_to_tree(&mut child);
    }
}

/// A handle on the background task draining one child's stderr, moved out of a [`SpawnedChild`] by
/// [`SpawnedChild::take_stderr`]. Its trailing content is surfaced into a failed run's error (pi
/// `execution.ts:686`/`:1095`: on a non-zero exit `closeError = stderr.trim()` when no richer error
/// is already set).
///
/// # Why the drain runs CONCURRENTLY with the run
///
/// This is a correctness requirement, not a performance choice. An OS pipe has a fixed buffer
/// (~64 KiB on Linux); once it is full the writer BLOCKS in `write(2)` until someone reads. A
/// parent that only reads stderr *after* waiting for the child therefore deadlocks against any
/// child verbose enough to fill the buffer: the child is blocked writing stderr, the parent is
/// blocked waiting for the child to exit, and neither can proceed. In this crate that is a frozen
/// session — the delegating tool call never returns.
///
/// pi has no such state because its stderr consumer is an event handler installed at spawn time,
/// which drains every chunk as it arrives (`execution.ts:1056-1059`):
///
/// ```text
/// proc.stderr.on("data", (chunk: Buffer) => {
///     stderrTail.push(chunk);
///     stderrReader.push(chunk);
/// });
/// ```
///
/// [`CapturedStderr::pump`] is that handler: a task spawned alongside the child that reads until
/// EOF regardless of whether anyone ever asks for the result.
///
/// # Why the tail is fed RAW CHUNKS
///
/// The error text comes from the BYTE tail, fed raw chunks with no notion of lines at all; the
/// line-bounded reader beside it is a separate diagnostic consumer and has no say over the error.
///
/// At v0.68.0 upstream's foreground path has NO per-line stderr reader and NO byte tail (`execution.ts:1047-1057` is the `tool_execution_start` arm; `git grep BoundedByteTail -- src/` over the pinned tag is empty); the only upstream stderr capture is `subagent-runner.ts:716-721`'s plain `stderr.slice(-4096)` for a herdr hint. The bounded tail here is cyrup's OWN diagnostic design — ported from an earlier tag and since removed upstream — and the tail-vs-truncation argument stands on its own, not on a pi citation.
///
/// That separation is what makes the bound a TAIL rather than a truncation. A child's fatal error
/// is the LAST thing it writes, so a capture that stopped at the first over-long line would report
/// the child's warm-up chatter and drop its cause of death. Feeding the byte tail raw keeps the
/// last [`MAX_CHILD_STDERR_BYTES`] of *everything*, however the child chose to break it into lines
/// — or not to.
///
/// The per-line reader is ported alongside it, on the same chunks, for the same reason pi keeps
/// both: it bounds what a single pathological line can cost the diagnostic path. Its lines go to
/// `tracing` at debug level, not to the live transcript: pi never records a child's stderr
/// stream either — at v0.68.0 its `writeStderrLine` has one caller, the in-process child
/// session's `onExtensionError` hook (`src/runs/shared/child-hooks.ts:30-34`), which writes one
/// `stderr` record per contained extension fault. cyrup's child reports those faults as lines on
/// this very stream (`cyrup_modes::print::extension_error_sink`, `eprintln!`), not as a parsed
/// event, and [`crate::exec::child_transcript::ChildTranscriptWriter`] records parsed stdout
/// events only (see that module's "Scope").
pub struct CapturedStderr {
    /// The last [`MAX_CHILD_STDERR_BYTES`] the child has written so far, shared with the pump task
    /// that is still appending to it. `None` for an [`CapturedStderr::empty`] capture.
    tail: Option<Arc<AsyncMutex<BoundedByteTail>>>,
    /// The pump task, awaited (briefly, bounded) by [`CapturedStderr::drain_to_string`] so the read
    /// sees everything the child wrote rather than racing the last chunk.
    pump: Option<tokio::task::JoinHandle<()>>,
}

impl CapturedStderr {
    /// Start draining `stderr` immediately, into a bounded tail this handle can read back later.
    ///
    /// The task owns the reader and runs to EOF on its own; dropping the returned handle does not
    /// stop it, which is deliberate — the pipe must keep being consumed for as long as the child
    /// might write to it, whether or not this run ever ends up wanting the text.
    fn pump<R>(stderr: R) -> Self
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        // BOUNDED (pi `createBoundedByteTail()`, `execution.ts:1025`, read back at `:1077`): only
        // the LAST `MAX_CHILD_STDERR_BYTES` are retained. This string is surfaced verbatim as a
        // failed run's error, so an unbounded buffer here would let a chatty child grow the
        // parent's heap by exactly as much as it wrote — the same hole the stdout cap closes, on
        // the stream far likelier to be spammed.
        let tail = Arc::new(AsyncMutex::new(BoundedByteTail::new(
            MAX_CHILD_STDERR_BYTES,
        )));
        let pump_tail = Arc::clone(&tail);
        let pump = tokio::spawn(async move {
            let mut reader = stderr;
            // cyrup's own per-line diagnostic reader, fed the identical chunks. No upstream
            // analogue at v0.68.0 (see the type doc above).
            let mut lines = BoundedLineReader::stderr();
            let mut buf = vec![0u8; STDERR_PUMP_CHUNK_BYTES];
            loop {
                let read = match reader.read(&mut buf).await {
                    Ok(0) => break, // EOF: the child closed its write end
                    Ok(read) => read,
                    Err(_) => break, // a broken stderr pipe is diagnostic-only; never fails the run
                };
                let chunk = buf.get(..read).unwrap_or_default();
                pump_tail.lock().await.push(chunk);
                lines.push(chunk);
                drain_stderr_lines(&mut lines);
            }
            lines.end();
            drain_stderr_lines(&mut lines);
        });
        Self {
            tail: Some(tail),
            pump: Some(pump),
        }
    }

    /// A capture with no stderr behind it — what [`SpawnedChild::take_stderr`] returns on its
    /// second and later calls. [`CapturedStderr::drain_to_string`] yields `""`.
    #[must_use]
    fn empty() -> Self {
        Self {
            tail: None,
            pump: None,
        }
    }

    /// Return the LAST [`MAX_CHILD_STDERR_BYTES`] the child wrote to stderr, as one string.
    ///
    /// Intended to be called AFTER the child has been consumed (`terminate`/`finish`) and is
    /// therefore dead: the closed write end EOFs the pipe, the pump finishes, and this returns
    /// everything. The join is bounded by [`STDERR_PUMP_JOIN_TIMEOUT`] so a pipe held open by a
    /// grandchild that inherited the fd degrades to "whatever has arrived so far" instead of
    /// blocking the run — and even then the pump is left running, so the pipe keeps draining.
    ///
    /// Returns an empty string when there was no stderr behind this capture.
    pub async fn drain_to_string(self) -> String {
        let Some(tail) = self.tail else {
            return String::new();
        };
        if let Some(pump) = self.pump {
            // A join error (the task panicked or was aborted) is not itself a run failure: whatever
            // the pump had already pushed is still in `tail`, and that is what gets reported.
            let _ = tokio::time::timeout(STDERR_PUMP_JOIN_TIMEOUT, pump).await;
        }
        tail.lock().await.text()
    }
}

/// Forward whatever [`BoundedLineReader::stderr`] has completed to `tracing`. pi has no stderr
/// feed to stand in for: at v0.68.0 `writeStderrLine` is called only from the child session's
/// `onExtensionError` hook (`src/runs/shared/child-hooks.ts:32`), and cyrup's child emits that
/// notice on stderr (`cyrup_modes::print::extension_error_sink`) rather than as an event, so it
/// arrives here as one of these lines and in the failure tail — the live transcript writer
/// ([`crate::exec::child_transcript`]) takes parsed stdout events only. Debug level because
/// this is a child's ordinary diagnostic chatter; the over-long-line diagnostic is a warning
/// because it means the reader has permanently closed and later lines will not appear here (the
/// error path is unaffected — it reads the raw byte tail, not this).
fn drain_stderr_lines(lines: &mut BoundedLineReader) {
    while let Some(line) = lines.take_line() {
        tracing::debug!(target: "cyrup_ext_subagents::child_stderr", "{line}");
    }
    if let Some(limit) = lines.take_limit() {
        tracing::warn!(
            target: "cyrup_ext_subagents::child_stderr",
            "{}",
            format_protocol_output_limit(&limit)
        );
    }
}

/// Remove every temp file in `paths`, best-effort: a single file already missing (e.g. this crate
/// raced its own cleanup, or a caller pre-removed it) or otherwise unremovable is not treated as
/// a fatal error — R-SA-067 requires cleanup to run on both the success and failure paths, but
/// says nothing about failing the whole run over a temp-file removal that didn't take, so a
/// leftover-but-harmless temp file is preferred over surfacing a spurious error from what is
/// otherwise a successful (or already-failed, and about to report that failure) run.
pub(crate) fn cleanup_temp_files(paths: &[PathBuf]) {
    for path in paths {
        if let Err(err) = std::fs::remove_file(path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to remove subagent temp file (R-SA-067); leaving it in place"
            );
        }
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
    use std::collections::HashMap as StdHashMap;

    fn lookup_from(
        vars: StdHashMap<&'static str, &'static str>,
    ) -> impl Fn(&str) -> Option<String> {
        move |key| vars.get(key).map(|v| (*v).to_string())
    }

    /// Existence predicate answering `true` for EXACTLY the listed paths — the filesystem analog
    /// of [`lookup_from`], so a ladder case can state precisely which candidates are on disk
    /// without touching a real directory (and without the platform-dependence that would come
    /// from probing the real `/proc`, which is what keeps the inode-tier cases below meaningful
    /// on macOS and Windows too).
    fn exists_only<'a>(paths: &'a [&'a str]) -> impl Fn(&Path) -> bool + 'a {
        move |candidate| paths.iter().any(|p| Path::new(p) == candidate)
    }

    // ---- resolve_spawn_command: five-tier priority ladder (R-SA-045, extended) ----
    //
    // These cases assert TIER PRIORITY against synthetic paths that were never meant to be
    // stat'ed, so they inject a constant existence predicate rather than touching the real
    // filesystem. `|_| true` is the faithful translation for every case whose intended winner is
    // tier 1 or tier 2; the one case whose intended winner is tier 5 injects `|_| false`, because
    // a predicate claiming everything exists would let tier 3's `/proc/self/exe` probe win and
    // silently change what that test asserts.

    #[test]
    fn resolve_spawn_command_prefers_the_env_override_when_set_and_non_blank() {
        let vars = StdHashMap::from([(SUBAGENT_BINARY_ENV_VAR, "/opt/scripted/fake-cyrup")]);
        let resolved = resolve_spawn_command_from(
            lookup_from(vars),
            || Ok(PathBuf::from("/should/not/be/used")),
            |_: &Path| true,
        );
        assert_eq!(resolved.binary, PathBuf::from("/opt/scripted/fake-cyrup"));
        assert!(resolved.base_args.is_empty());
    }

    #[test]
    fn resolve_spawn_command_treats_a_blank_override_as_absent() {
        let vars = StdHashMap::from([(SUBAGENT_BINARY_ENV_VAR, "   ")]);
        let resolved = resolve_spawn_command_from(
            lookup_from(vars),
            || Ok(PathBuf::from("/resolved/via/current-exe")),
            |_: &Path| true,
        );
        assert_eq!(
            resolved.binary,
            PathBuf::from("/resolved/via/current-exe"),
            "a whitespace-only override must fall through to tier 2, not be used verbatim"
        );
    }

    #[test]
    fn resolve_spawn_command_falls_back_to_current_exe_when_no_override_is_set() {
        let resolved = resolve_spawn_command_from(
            lookup_from(StdHashMap::new()),
            || Ok(PathBuf::from("/proc/self/exe-resolved")),
            |_: &Path| true,
        );
        assert_eq!(resolved.binary, PathBuf::from("/proc/self/exe-resolved"));
    }

    #[test]
    fn resolve_spawn_command_falls_back_to_literal_cyrup_when_current_exe_fails() {
        // `|_| false` — not `true` — is what preserves this test's intent: it asserts the last
        // resort when NOTHING is resolvable, so every existence probe on the way down (including
        // tier 3's `/proc/self/exe`) must answer "absent".
        let resolved = resolve_spawn_command_from(
            lookup_from(StdHashMap::new()),
            || Err(std::io::Error::other("current_exe unavailable")),
            |_: &Path| false,
        );
        assert_eq!(resolved.binary, PathBuf::from(FALLBACK_BINARY_NAME));
    }

    #[test]
    fn resolve_spawn_command_carries_base_args_from_the_companion_var() {
        let vars = StdHashMap::from([
            (SUBAGENT_BINARY_ENV_VAR, "/opt/wrapper/shim"),
            (
                SUBAGENT_BINARY_ARGS_ENV_VAR,
                r#"["--launch","a b","x,y","say \"hi\""]"#,
            ),
        ]);
        let resolved = resolve_spawn_command_from(
            lookup_from(vars),
            || Ok(PathBuf::from("/should/not/be/used")),
            |_: &Path| true,
        );
        assert_eq!(resolved.binary, PathBuf::from("/opt/wrapper/shim"));
        assert_eq!(
            resolved.base_args,
            vec![
                "--launch".to_string(),
                "a b".to_string(),
                "x,y".to_string(),
                "say \"hi\"".to_string(),
            ],
            "an argv entry may contain spaces, commas and quotes, and every one must survive the \
             round trip — the whole reason this var is JSON rather than a delimited list"
        );
    }

    #[test]
    fn resolve_spawn_command_degrades_malformed_base_args_to_none() {
        for raw in [
            "not json at all",
            r#"{"not":"an array"}"#,
            "[1,2,3]",
            "",
            "[\"unterminated",
        ] {
            let vars = StdHashMap::from([
                (SUBAGENT_BINARY_ENV_VAR, "/opt/scripted/fake-cyrup"),
                (SUBAGENT_BINARY_ARGS_ENV_VAR, raw),
            ]);
            let resolved = resolve_spawn_command_from(
                lookup_from(vars),
                || Ok(PathBuf::from("/should/not/be/used")),
                |_: &Path| true,
            );
            assert_eq!(
                resolved.binary,
                PathBuf::from("/opt/scripted/fake-cyrup"),
                "a malformed args value must not disturb the binary tier: {raw:?}"
            );
            assert!(
                resolved.base_args.is_empty(),
                "malformed args must degrade to no leading argv, never panic or error: {raw:?}"
            );
        }
    }

    #[test]
    fn resolve_spawn_command_ignores_base_args_without_a_binary_override() {
        let vars = StdHashMap::from([(SUBAGENT_BINARY_ARGS_ENV_VAR, r#"["--injected"]"#)]);
        let resolved = resolve_spawn_command_from(
            lookup_from(vars),
            || Ok(PathBuf::from("/resolved/via/current-exe")),
            |_: &Path| true,
        );
        assert_eq!(resolved.binary, PathBuf::from("/resolved/via/current-exe"));
        assert!(
            resolved.base_args.is_empty(),
            "every tier below the override resolves this crate's own binary, which by \
             construction needs no leading argv, so a stray args var must never inject argv \
             into an ordinary run"
        );
    }

    #[test]
    fn resolve_spawn_command_ignores_base_args_when_the_binary_override_is_blank() {
        let vars = StdHashMap::from([
            (SUBAGENT_BINARY_ENV_VAR, "   "),
            (SUBAGENT_BINARY_ARGS_ENV_VAR, r#"["--injected"]"#),
        ]);
        let resolved = resolve_spawn_command_from(
            lookup_from(vars),
            || Ok(PathBuf::from("/resolved/via/current-exe")),
            |_: &Path| true,
        );
        assert_eq!(resolved.binary, PathBuf::from("/resolved/via/current-exe"));
        assert!(
            resolved.base_args.is_empty(),
            "a blank binary override falls through to tier 2, so its companion args must fall \
             through with it rather than attaching to the crate's own binary"
        );
    }

    #[test]
    fn resolve_spawn_command_public_entry_point_resolves_the_real_process() {
        // A smoke test exercising the actual public entry point (which reads real
        // std::env::var / std::env::current_exe) rather than only the injectable core, so the
        // wiring is covered without asserting anything about the real environment's exact value
        // (which is out of this test's control under `cargo test`, e.g. CYRUP_SUBAGENT_BINARY may
        // or may not happen to be set in the ambient CI environment).
        let resolved = resolve_spawn_command();
        assert!(
            !resolved.binary.as_os_str().is_empty(),
            "some non-empty binary path/name must always be resolved"
        );
    }

    // ---- resolve_spawn_command: the inode tier and its neighbours (tiers 3 and 4) ----
    //
    // The cases above only ever settle on tiers 1, 2 and 5, so without the cases below the entire
    // tier-3 branch could be deleted and the suite would stay green — on the one branch that is
    // the whole reason a subagent spawn survives its own binary being rebuilt underneath it.
    // Tier 4 needs them even more: on Linux `/proc/self/exe` always exists, so tier 4 is
    // unreachable in production there and an injected predicate is the ONLY way it ever executes.

    #[test]
    fn resolve_spawn_command_falls_back_to_the_running_inode_when_current_exe_was_deleted() {
        // The exact production failure this ladder exists for: `cargo build` replaced
        // `target/debug/cyrup` by rename while this process was executing it, so the kernel
        // appends " (deleted)" to `/proc/<pid>/exe` and `current_exe()` hands that back as
        // `Ok(..)` rather than `Err(..)`.
        let resolved = resolve_spawn_command_from(
            lookup_from(StdHashMap::new()),
            || Ok(PathBuf::from("/build/target/debug/cyrup (deleted)")),
            exists_only(&[PROC_SELF_EXE]),
        );
        assert_eq!(
            resolved.binary,
            PathBuf::from(PROC_SELF_EXE),
            "a current_exe() path that no longer exists must fall through to the inode tier — \
             returning it verbatim is precisely what made every subagent spawn fail with ENOENT"
        );
        assert!(
            resolved.base_args.is_empty(),
            "the inode tier resolves this crate's own binary, which needs no leading argv"
        );
    }

    #[test]
    fn resolve_spawn_command_falls_back_to_the_running_inode_when_current_exe_fails() {
        let resolved = resolve_spawn_command_from(
            lookup_from(StdHashMap::new()),
            || Err(std::io::Error::other("current_exe unavailable")),
            exists_only(&[PROC_SELF_EXE]),
        );
        assert_eq!(
            resolved.binary,
            PathBuf::from(PROC_SELF_EXE),
            "the PATH fallback must not be reached while this process's own inode is still \
             addressable: PATH may resolve to an entirely different build, whereas the inode is \
             byte-identical to this parent"
        );
    }

    #[test]
    fn resolve_spawn_command_prefers_an_existing_current_exe_over_the_inode_tier() {
        let resolved = resolve_spawn_command_from(
            lookup_from(StdHashMap::new()),
            || Ok(PathBuf::from("/usr/local/bin/cyrup")),
            exists_only(&["/usr/local/bin/cyrup", PROC_SELF_EXE]),
        );
        assert_eq!(
            resolved.binary,
            PathBuf::from("/usr/local/bin/cyrup"),
            "the ordinary case (released install or an untouched `cargo run` build) must keep \
             naming the real program path so argv[0] and `ps` stay natural; the inode tier is \
             strictly for when that path has gone"
        );
    }

    #[test]
    fn resolve_spawn_command_uses_a_real_file_named_deleted_verbatim_without_stripping() {
        // Disambiguation guarantee: the UNSTRIPPED path is probed first, so a file whose name
        // genuinely ends in the kernel's marker is honoured as-is. That ordering is what makes
        // tier 4's strip exact rather than a heuristic — note both the odd name and its stripped
        // neighbour exist here, so a resolver that stripped first would pick the wrong binary.
        let odd = "/opt/builds/cyrup (deleted)";
        let resolved = resolve_spawn_command_from(
            lookup_from(StdHashMap::new()),
            || Ok(PathBuf::from(odd)),
            exists_only(&[odd, "/opt/builds/cyrup", PROC_SELF_EXE]),
        );
        assert_eq!(
            resolved.binary,
            PathBuf::from(odd),
            "an existing file whose name really does end in \" (deleted)\" must be spawned \
             verbatim, never stripped to a different neighbouring binary"
        );
    }

    #[test]
    fn resolve_spawn_command_recovers_the_stripped_path_when_the_inode_tier_is_unavailable() {
        // The non-Linux route: no `/proc`, so the marker-stripped path is the last recovery
        // before PATH.
        let resolved = resolve_spawn_command_from(
            lookup_from(StdHashMap::new()),
            || Ok(PathBuf::from("/opt/cyrup/bin/cyrup (deleted)")),
            exists_only(&["/opt/cyrup/bin/cyrup"]),
        );
        assert_eq!(
            resolved.binary,
            PathBuf::from("/opt/cyrup/bin/cyrup"),
            "with no /proc to address the running inode, the rebuilt binary at the same path is \
             a nearer answer than an unrelated PATH install"
        );
        assert!(resolved.base_args.is_empty());
    }

    #[test]
    fn resolve_spawn_command_prefers_the_env_override_over_the_inode_tier() {
        let vars = StdHashMap::from([(SUBAGENT_BINARY_ENV_VAR, "/opt/scripted/fake-cyrup")]);
        let resolved = resolve_spawn_command_from(
            lookup_from(vars),
            || Ok(PathBuf::from("/build/target/debug/cyrup (deleted)")),
            exists_only(&[PROC_SELF_EXE]),
        );
        assert_eq!(
            resolved.binary,
            PathBuf::from("/opt/scripted/fake-cyrup"),
            "operator intent outranks every self-resolution tier, the inode tier included — a \
             reordering that let /proc/self/exe win would silently ignore the override this \
             crate's own integration tests depend on"
        );
    }

    #[test]
    fn arg0_presents_the_program_name_only_for_the_inode_tier() {
        let inode_tier = SpawnCommand {
            binary: PathBuf::from(PROC_SELF_EXE),
            base_args: Vec::new(),
        };
        assert_eq!(
            inode_tier.arg0(),
            Some(FALLBACK_BINARY_NAME),
            "exec'ing through the magic link must still present a readable argv[0], or every \
             subagent child shows up as \"/proc/self/exe\" in `ps`"
        );

        for ordinary in [
            "/usr/local/bin/cyrup",
            FALLBACK_BINARY_NAME,
            "/opt/scripted/fake-cyrup",
            // Near-misses that must NOT be treated as the inode tier: the match is exact, not a
            // `/proc` prefix heuristic.
            "/proc/self/exe-resolved",
            "/proc/1234/exe",
        ] {
            let command = SpawnCommand {
                binary: PathBuf::from(ordinary),
                base_args: Vec::new(),
            };
            assert_eq!(
                command.arg0(),
                None,
                "a tier that already names a real program path must leave argv[0] alone: \
                 {ordinary}"
            );
        }
    }

    // ---- ChildSpawnSpec::resolve_task_arg (R-SA-047) ----

    #[test]
    fn resolve_task_arg_passes_a_short_task_through_literally() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let (arg, temp_file) = ChildSpawnSpec::resolve_task_arg_with(
            "do the thing",
            dir.path(),
            TaskDelivery::Auto,
            TaskDeliveryHost::Other,
        )
        .expect("short task resolves");
        assert_eq!(arg, "do the thing");
        assert!(
            temp_file.is_none(),
            "a short task must not create a temp file"
        );
    }

    #[test]
    fn resolve_task_arg_writes_a_long_task_to_a_tempfile_reference() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let long_task = "x".repeat(TASK_ARGV_INLINE_THRESHOLD + 1);
        let (arg, temp_file) = ChildSpawnSpec::resolve_task_arg_with(
            &long_task,
            dir.path(),
            TaskDelivery::Auto,
            TaskDeliveryHost::Other,
        )
        .expect("long task resolves");
        assert!(
            arg.starts_with('@'),
            "a task over the threshold must become an @<tempfile> reference, got {arg}"
        );
        let temp_file = temp_file.expect("a temp file must have been created");
        let contents = std::fs::read_to_string(&temp_file).expect("temp file is readable");
        assert_eq!(
            contents, long_task,
            "the temp file must contain the exact task text verbatim"
        );
    }

    /// SUBA-030 — pi writes the task overflow with `{ mode: 0o600 }`
    /// (`runs/shared/pi-args.ts:593` @v0.43.0).
    ///
    /// THE USER ACTION: a delegation whose task text exceeds the argv threshold spills to disk.
    /// Before the fix that spill was a bare `std::fs::write` under the process umask — `0644` on a
    /// default `022` umask — so any local user could read the full task, while this module's own
    /// doc on `cleanup_temp_files` already described these as *"the 0600 task/system-prompt temp
    /// files"*. Red before the fix on any machine with a normal umask; the assertion is on the
    /// permission bits, not on the umask, so it does not depend on the developer's environment.
    #[cfg(unix)]
    #[test]
    fn a_spilled_task_file_is_written_0600_not_under_the_umask() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("real tempdir");
        let long_task = "s3cr3t ".repeat(TASK_ARGV_INLINE_THRESHOLD);
        let (_, temp_file) = ChildSpawnSpec::resolve_task_arg_with(
            &long_task,
            dir.path(),
            TaskDelivery::Auto,
            TaskDeliveryHost::Other,
        )
        .expect("long task resolves");
        let temp_file = temp_file.expect("a temp file must have been created");
        let mode = std::fs::metadata(&temp_file)
            .expect("spilled task file exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "the spilled task must be owner-only; personas and tasks routinely carry project \
             context and occasionally credential-adjacent instructions"
        );
    }

    #[test]
    fn resolve_task_arg_boundary_is_inclusive_of_the_threshold() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let exactly_at_threshold = "y".repeat(TASK_ARGV_INLINE_THRESHOLD);
        let (_, temp_file) = ChildSpawnSpec::resolve_task_arg_with(
            &exactly_at_threshold,
            dir.path(),
            TaskDelivery::Auto,
            TaskDeliveryHost::Other,
        )
        .expect("boundary-length task resolves");
        assert!(
            temp_file.is_none(),
            "a task exactly AT the threshold must still be passed literally, not tempfile'd"
        );
    }

    // ---- CFG-067: PI_SUBAGENT_TASK_DELIVERY (`pi-args.ts:83-102` @v0.64.0) ----

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    /// pi `resolveSubagentTaskDelivery` (`pi-args.ts:87-93`): `?.trim().toLowerCase() === "file"`
    /// — case-insensitive, whitespace-tolerant, and every other value (including `auto` and
    /// garbage) is `Auto`.
    #[test]
    fn task_delivery_is_file_only_for_the_trimmed_lowercased_word_file() {
        assert_eq!(
            resolve_task_delivery(&env_of(&[(TASK_DELIVERY_ENV, "file")])),
            TaskDelivery::File
        );
        assert_eq!(
            resolve_task_delivery(&env_of(&[(TASK_DELIVERY_ENV, "  FILE\n")])),
            TaskDelivery::File
        );
        assert_eq!(
            resolve_task_delivery(&env_of(&[(TASK_DELIVERY_ENV, "auto")])),
            TaskDelivery::Auto
        );
        assert_eq!(
            resolve_task_delivery(&env_of(&[(TASK_DELIVERY_ENV, "files")])),
            TaskDelivery::Auto
        );
        assert_eq!(resolve_task_delivery(&env_of(&[])), TaskDelivery::Auto);
    }

    /// The dropped upstream `PI_SUBAGENT_TASK_DELIVERY` spelling is inert (hard rename): alone
    /// it selects nothing, and beside the real key it never wins.
    #[test]
    fn the_dropped_pi_spelling_is_ignored() {
        assert_eq!(
            resolve_task_delivery(&env_of(&[("PI_SUBAGENT_TASK_DELIVERY", "file")])),
            TaskDelivery::Auto
        );
        assert_eq!(
            resolve_task_delivery(&env_of(&[
                (TASK_DELIVERY_ENV, "file"),
                ("PI_SUBAGENT_TASK_DELIVERY", "auto"),
            ])),
            TaskDelivery::File
        );
    }

    /// pi `shouldDeliverTaskViaFile` (`pi-args.ts:95-102`): three independent legs — explicit
    /// `file`, macOS, or over-threshold — any one of which forces the spill.
    #[test]
    fn should_deliver_task_via_file_has_upstreams_three_legs() {
        let short = "do the thing";
        let long = "x".repeat(TASK_ARGV_INLINE_THRESHOLD + 1);
        assert!(!should_deliver_task_via_file(
            short,
            TaskDelivery::Auto,
            TaskDeliveryHost::Other
        ));
        assert!(should_deliver_task_via_file(
            short,
            TaskDelivery::File,
            TaskDeliveryHost::Other
        ));
        assert!(should_deliver_task_via_file(
            short,
            TaskDelivery::Auto,
            TaskDeliveryHost::MacOs
        ));
        assert!(should_deliver_task_via_file(
            &long,
            TaskDelivery::Auto,
            TaskDeliveryHost::Other
        ));
    }

    /// THE USER ACTION: an operator whose EDR kills children over long argv sets the delivery
    /// override to `file`; a task well under the argv threshold must now reach the child as a
    /// `0600` spill file rather than a literal argument. Before this port `resolve_task_arg` had
    /// only the length rule (`resolve_task_arg_resolves_short_task_literally` above was the whole
    /// behaviour), so there was nothing an operator could set.
    #[test]
    fn file_delivery_spills_even_a_short_task() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let (arg, temp_file) = ChildSpawnSpec::resolve_task_arg_with(
            "do the thing",
            dir.path(),
            TaskDelivery::File,
            TaskDeliveryHost::Other,
        )
        .expect("short task resolves under file delivery");
        let temp_file = temp_file.expect("file delivery must create the spill file");
        assert_eq!(arg, format!("@{}", temp_file.display()));
        assert_eq!(
            std::fs::read_to_string(&temp_file).expect("spill readable"),
            "do the thing"
        );
    }

    /// pi `c68611d9` @v0.63.0 ("keep macOS subagent tasks out of argv"): on macOS every task is
    /// file-delivered, whatever its length or the env says.
    #[test]
    fn macos_spills_every_task_regardless_of_length_or_env() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let (arg, temp_file) = ChildSpawnSpec::resolve_task_arg_with(
            "short",
            dir.path(),
            TaskDelivery::Auto,
            TaskDeliveryHost::MacOs,
        )
        .expect("resolves");
        assert!(temp_file.is_some(), "macOS must spill; got literal {arg}");
    }

    // ---- ChildSpawnSpec::build_argv ordering ----

    #[test]
    fn build_argv_orders_base_args_then_args_then_task_last() {
        let spec = ChildSpawnSpec {
            command: SpawnCommand {
                binary: PathBuf::from("cyrup"),
                base_args: vec!["--base-flag".to_string()],
            },
            args: vec![
                "--print".to_string(),
                "--mode".to_string(),
                "json".to_string(),
            ],
            task_arg: "the task prompt".to_string(),
            env_overlay: HashMap::new(),
            cwd: std::env::temp_dir(),
            temp_files: Vec::new(),
        };
        assert_eq!(
            spec.build_argv(),
            vec![
                "--base-flag",
                "--print",
                "--mode",
                "json",
                "the task prompt"
            ],
            "base_args, then args, then the task prompt argument last"
        );
    }

    // ---- The single NDJSON parse, at the shape the real child actually emits ----

    /// The spawn boundary used to carry its own `NdjsonEvent` whose `tool_execution_start`
    /// variant required snake_case payload keys (`call_id`, `name`). The real producer
    /// (`cyrup --mode json`, serializing `cyrup_agent::AgentEvent`, which carries
    /// `rename_all_fields = "camelCase"`) emits `toolCallId`/`toolName`, so that variant never
    /// once matched a real line — a known `type` tag with a missing required field fails the
    /// whole line's deserialize, and `#[serde(other)]` rescues only an unknown TAG. The fixture
    /// pinning it was hand-written, so CI never saw the drift.
    ///
    /// This is that line as the emitter really writes it, through the crate's one parser.
    #[test]
    fn a_real_tool_execution_start_line_parses_with_a_populated_call_id() {
        let line = r#"{"type":"tool_execution_start","toolCallId":"toolu_01ABC","toolName":"bash","args":{"command":"ls"}}"#;
        let ev = crate::exec::ndjson::parse_line(line)
            .expect("a real emitter line must parse, not degrade to None");
        let crate::exec::ndjson::SubagentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            ..
        } = ev
        else {
            panic!(
                "a real `tool_execution_start` line must parse to the tool-start variant, got {ev:?}"
            );
        };
        assert_eq!(
            tool_call_id.as_str(),
            "toolu_01ABC",
            "the call id must survive the parse, not arrive empty"
        );
        assert_eq!(tool_name, "bash");
    }

    #[test]
    fn ndjson_event_degrades_unknown_tags_rather_than_erroring() {
        let ev = crate::exec::ndjson::parse_line(r#"{"type":"some_future_event","x":1}"#)
            .expect("an unrecognized tag must still parse, degrading to Unknown");
        assert_eq!(ev, crate::exec::ndjson::SubagentEvent::Unknown);
    }

    // ---- Real-subprocess tests: argv/env construction against a scripted stand-in ----
    //
    // Per this crate's testing convention (no mocked subprocess behavior — see
    // `cyrup_ext::caps::proc`/`cyrup_tools::ops::local`'s own real-child-process tests), these
    // spawn a REAL `sh` process as the scripted stand-in `cyrup`-shaped binary (arch-SA §11's
    // "tiny test-double cyrup-shaped binary that emits scripted NDJSON on stdout" convention),
    // never a mock. `resolve_spawn_command`'s own `CYRUP_SUBAGENT_BINARY` override is exactly
    // the mechanism a real scripted-binary substitution would use in production, so exercising
    // `ChildSpawnSpec`/`SpawnedChild` directly against a hand-built spec below is equally
    // faithful without needing to actually set process-global env vars from a test (which, per
    // `spawn::depth`'s own tests, this crate avoids as a matter of policy under edition-2024's
    // `unsafe`-env-mutation rules).

    /// Resolves `sh` to its ABSOLUTE path up front (via this test process's own real, unmodified
    /// `PATH`) rather than leaving `Command::new("sh")` to re-resolve it via `PATH` at spawn
    /// time. This matters specifically for the env-overlay-ordering tests below: once a test
    /// overlays `PATH` in the CHILD's environment, a bare `"sh"` binary name would fail to
    /// resolve at spawn time (the overlay is exactly what R-SA-048 says must win) — using an
    /// already-resolved absolute path sidesteps that entirely and keeps those tests focused on
    /// what they actually assert (the ENV the child observes), not on `PATH`-based binary lookup.
    fn sh_command(script: &str) -> SpawnCommand {
        let sh_path = std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(format!("sh{}", std::env::consts::EXE_SUFFIX)))
                    .find(|candidate| candidate.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("/bin/sh"));
        SpawnCommand {
            binary: sh_path,
            base_args: vec!["-c".to_string(), script.to_string()],
        }
    }

    /// SUBA-S06: a child that exits while a surviving grandchild still holds its stdout open never
    /// produces EOF, so a read loop whose only outcomes are "line" and "EOF" waits forever on
    /// something that cannot happen. The executor's `drive_attempt` was exactly that loop: with no
    /// `timeoutMs` and no terminal assistant stop from the child, not one of its arms could fire,
    /// and the tool call hung permanently while the activity tick spun once a second.
    ///
    /// BOTH halves are asserted on purpose. A fix for a hang is only meaningful if the old shape
    /// demonstrably hung, and a test that just checks the new call works would pass just as
    /// happily against a child that closes stdout normally — i.e. against the case that was never
    /// broken.
    #[tokio::test]
    async fn a_child_that_exits_holding_stdout_open_reports_exited_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        // `sleep 30 &` inherits stdout's write end; the direct child then exits immediately. The
        // pipe stays open long after the process this crate waits on is gone.
        let spec = ChildSpawnSpec {
            command: sh_command("sleep 30 & exit 0"),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: StdHashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };

        // The pre-fix shape: EOF cannot arrive, so this waits out the whole budget.
        let mut hung = SpawnedChild::spawn(spec.clone(), &dir.path().join("hang.jsonl"))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1500), hung.next_event())
                .await
                .is_err(),
            "next_event() must HANG here — if it ever starts returning, the failure mode SUBA-S06 \
             fixes has changed shape, and next_event_or_exit()'s justification needs re-checking \
             rather than the assertion being deleted"
        );
        let _ = hung.terminate(&CancelToken::new()).await;

        // The fix: process exit is itself a wake condition, so the loop is never stranded.
        let mut child = SpawnedChild::spawn(spec, &dir.path().join("exit.jsonl"))
            .await
            .unwrap();
        let step = tokio::time::timeout(Duration::from_secs(5), child.next_event_or_exit())
            .await
            .expect("next_event_or_exit() must observe the exit rather than hang");
        match step {
            ChildStep::Exited(status) => {
                assert!(status.unwrap().success(), "the child exited 0");
            }
            other => panic!("expected ChildStep::Exited, got {other:?}"),
        }
        let _ = child.terminate(&CancelToken::new()).await;
    }

    /// A real spawned child's argv is EXACTLY `base_args` then `args` then the task argument —
    /// verified by having the scripted child echo its own received arguments back as NDJSON,
    /// rather than merely asserting `build_argv`'s return value in isolation (which the earlier
    /// `build_argv_orders_base_args_then_args_then_task_last` test already covers as a pure unit
    /// test) — this test instead proves the SAME ordering survives an actual `tokio::process::
    /// Command::args` call against a real OS process.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawned_child_receives_the_exact_constructed_argv() {
        let dir = tempfile::tempdir().expect("real tempdir");
        // `sh -c '<script>' -- "$@"`: the script's own positional args start at $1, one JSON
        // object per received argument, echoed to stdout.
        let spec = ChildSpawnSpec {
            command: sh_command(
                r#"for a in "$@"; do printf '{"type":"unknown","arg":"%s"}\n' "$a"; done"#,
            ),
            args: vec![
                "--".to_string(),
                "--print".to_string(),
                "--mode".to_string(),
                "json".to_string(),
            ],
            task_arg: "the-task-prompt".to_string(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };

        let jsonl_path = dir.path().join("events.jsonl");
        let mut child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");

        let mut received_args = Vec::new();
        while let Some(result) = child.next_event().await {
            let line = result.expect("no I/O error reading the scripted child's stdout");
            if let Some(arg) = line.strip_prefix(r#"{"type":"unknown","arg":""#) {
                received_args.push(arg.trim_end_matches("\"}").to_string());
            }
        }
        child.finish();

        assert_eq!(
            received_args,
            vec!["--print", "--mode", "json", "the-task-prompt"],
            "the real child observed exactly args (after the -- separator) then the task last"
        );
    }

    /// R-SA-058: the raw stdout tee is written LIVE (line by line as read), not buffered and
    /// flushed only at process exit — verified by reading the `.jsonl` artifact from a SEPARATE
    /// handle mid-stream, before the scripted child has finished emitting all of its lines.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raw_stdout_is_teed_to_the_jsonl_artifact_live_not_buffered_to_exit() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let spec = ChildSpawnSpec {
            command: sh_command(
                r#"printf '{"type":"unknown","n":1}\n'; sleep 2; printf '{"type":"unknown","n":2}\n'"#,
            ),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let jsonl_path = dir.path().join("live.jsonl");
        let mut child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");

        // Read exactly the first event, then check the artifact BEFORE reading the second
        // (which the scripted child deliberately delays by 2s) — the first line must already be
        // on disk.
        let first = child
            .next_event()
            .await
            .expect("first event is present")
            .expect("no I/O error");
        assert!(first.contains("\"n\":1"));

        let mid_stream_contents = tokio::fs::read_to_string(&jsonl_path)
            .await
            .expect("artifact readable mid-stream");
        assert_eq!(
            mid_stream_contents.trim(),
            first,
            "the FIRST line must already be flushed to disk before the child emits its second \
             (deliberately delayed) line — proving live teeing, not buffer-at-exit"
        );

        // Drain the rest so the child exits cleanly and the test does not leak a process.
        while child.next_event().await.is_some() {}
        child.finish();
    }

    /// R-SA-026's tolerance, exercised through the real spawn boundary: a malformed (non-JSON)
    /// line from the child's stdout must still be teed to the artifact (R-SA-058 makes no
    /// exception for unparseable lines) but must NOT abort the read loop or surface as an error —
    /// the line arrives verbatim, the crate's one parser
    /// ([`crate::exec::ndjson::parse_line`]) simply returns `None` for it, and subsequent
    /// well-formed lines still parse normally.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_malformed_line_is_teed_and_skipped_without_aborting_the_stream() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let spec = ChildSpawnSpec {
            command: sh_command(
                r#"printf 'not valid json at all\n'; printf '{"type":"unknown","ok":true}\n'"#,
            ),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let jsonl_path = dir.path().join("tolerant.jsonl");
        let mut child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");

        let first = child
            .next_event()
            .await
            .expect("first (malformed) line is still surfaced")
            .expect("no I/O error, even though the line is not valid JSON");
        assert_eq!(first, "not valid json at all");
        assert!(
            crate::exec::ndjson::parse_line(&first).is_none(),
            "a malformed line must parse to None, not error the run"
        );

        let second = child
            .next_event()
            .await
            .expect("the stream continues past the malformed line")
            .expect("no I/O error");
        assert!(
            crate::exec::ndjson::parse_line(&second).is_some(),
            "a well-formed line after a malformed one still parses"
        );

        child.finish();

        let artifact = tokio::fs::read_to_string(&jsonl_path)
            .await
            .expect("artifact readable");
        assert!(
            artifact.contains("not valid json at all"),
            "the malformed line must still be teed to the artifact verbatim (R-SA-058 has no \
             carve-out for unparseable lines)"
        );
    }

    // ---- Env-overlay ordering: inherited-then-overlay (R-SA-048) ----

    /// The load-bearing ordering assertion: a variable present in the REAL inherited parent
    /// environment (set via `std::env::set_var` is avoided per this crate's policy — instead we
    /// rely on a variable `cargo test` itself already guarantees is set in every child process's
    /// inherited environment, `PATH`) must be OVERRIDABLE by `env_overlay`, and — the actual
    /// point of R-SA-048 — an overlay value for a key that ALSO exists in the inherited
    /// environment must win, never the reverse. This is proven by a real spawned child echoing
    /// back what it actually observes via `sh -c 'echo $VAR'`, not by inspecting `Command`'s
    /// internal state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn env_overlay_wins_over_inherited_value_of_the_same_name() {
        let dir = tempfile::tempdir().expect("real tempdir");
        // `PATH` is guaranteed present in this test process's own environment (needed to find
        // `sh` in the first place) and is therefore guaranteed to be part of the child's
        // INHERITED environment before any overlay is applied.
        let inherited_path =
            std::env::var("PATH").expect("PATH is set in the test process's own environment");
        assert!(!inherited_path.is_empty());

        let mut overlay = HashMap::new();
        overlay.insert("PATH".to_string(), "/overlay-should-win".to_string());
        overlay.insert(
            "CYRUP_SUBAGENT_TEST_ONLY".to_string(),
            "overlay-value".to_string(),
        );

        let spec = ChildSpawnSpec {
            command: sh_command(
                r#"printf '{"type":"unknown","path":"%s"}\n' "$PATH"; \
                   printf '{"type":"unknown","custom":"%s"}\n' "$CYRUP_SUBAGENT_TEST_ONLY""#,
            ),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: overlay,
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let jsonl_path = dir.path().join("env.jsonl");
        let mut child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");

        let mut lines = Vec::new();
        while let Some(result) = child.next_event().await {
            lines.push(result.expect("no I/O error"));
        }
        child.finish();

        assert!(
            lines
                .iter()
                .any(|l| l.contains(r#""path":"/overlay-should-win""#)),
            "the overlay value for PATH (a key ALSO present in the inherited environment) must \
             win over the inherited value — inherited-then-overlay, not overlay-then-inherited; \
             got lines: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains(&inherited_path)),
            "the stale inherited PATH value must NOT leak through once overlaid"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains(r#""custom":"overlay-value""#)),
            "an overlay-only key (absent from the inherited environment) must still reach the \
             child — proving the overlay is additive on top of inheritance, not a replacement"
        );
    }

    /// The other half of R-SA-048: a key present ONLY in the inherited environment (never
    /// mentioned in `env_overlay` at all) must still reach the child unchanged — `env_clear()`
    /// must never be called anywhere on this path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inherited_only_variables_survive_when_the_overlay_does_not_mention_them() {
        let dir = tempfile::tempdir().expect("real tempdir");
        // Not `PATH`, which `sh` on Windows writes in a form of its own.
        let inherited = std::env::var("CARGO_PKG_NAME").expect("cargo sets it for every test");

        let spec = ChildSpawnSpec {
            command: sh_command(r#"printf '{"type":"unknown","name":"%s"}\n' "$CARGO_PKG_NAME""#),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(), // empty overlay: nothing to override
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let jsonl_path = dir.path().join("inherit-only.jsonl");
        let mut child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");

        let first = child
            .next_event()
            .await
            .expect("event present")
            .expect("no I/O error");
        child.finish();

        assert!(
            first.contains(&format!(r#""name":"{inherited}""#)),
            "a variable must be inherited verbatim when the overlay does not mention it at all \
             (env_clear() must never be called), got: {}",
            first
        );
    }

    // ---- Temp-file cleanup (R-SA-067) ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finish_cleans_up_temp_files_on_the_success_path() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let temp_file = dir.path().join("leftover-task.txt");
        std::fs::write(&temp_file, "long task text").expect("seed temp file");

        let spec = ChildSpawnSpec {
            command: sh_command("true"),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: vec![temp_file.clone()],
        };
        let jsonl_path = dir.path().join("cleanup-success.jsonl");
        let mut child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");
        while child.next_event().await.is_some() {}
        child.finish();

        assert!(
            !temp_file.exists(),
            "finish() (the success path) must remove every registered temp file"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_cleans_up_temp_files_on_the_failure_path() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let temp_file = dir.path().join("leftover-task.txt");
        std::fs::write(&temp_file, "long task text").expect("seed temp file");

        let spec = ChildSpawnSpec {
            command: sh_command("trap '' INT TERM; while true; do sleep 1; done"),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: vec![temp_file.clone()],
        };
        let jsonl_path = dir.path().join("cleanup-failure.jsonl");
        let child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");

        let cancel = CancelToken::new();
        let _outcome = child
            .terminate(&cancel)
            .await
            .expect("terminate confirms the real child is gone");

        assert!(
            !temp_file.exists(),
            "terminate() (the failure/cancellation path) must ALSO remove every registered temp \
             file, not only the success path"
        );
    }

    // ---- Bounded final-drain wait (R-SA-068) ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_final_drain_returns_promptly_for_a_child_that_exits_quickly() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let spec = ChildSpawnSpec {
            command: sh_command("exit 0"),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let jsonl_path = dir.path().join("drain-fast.jsonl");
        let mut child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");
        while child.next_event().await.is_some() {}

        let started = tokio::time::Instant::now();
        let status = child
            .wait_final_drain()
            .await
            .expect("no I/O error")
            .expect("a fast-exiting child must be observed within the drain timeout");
        assert!(status.success());
        assert!(
            started.elapsed() < FINAL_DRAIN_TIMEOUT,
            "a child that already exited must return near-instantly, not pay out the full \
             drain timeout"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_final_drain_times_out_on_a_child_that_never_exits() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let spec = ChildSpawnSpec {
            command: sh_command("while true; do sleep 1; done"),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let jsonl_path = dir.path().join("drain-hang.jsonl");
        let mut child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");

        let started = tokio::time::Instant::now();
        let result = child
            .wait_final_drain()
            .await
            .expect("no I/O error even on timeout");
        assert!(
            result.is_none(),
            "a genuinely hung child must report None (timed out), not a status"
        );
        assert!(
            started.elapsed() >= FINAL_DRAIN_TIMEOUT,
            "the full drain timeout must genuinely elapse before giving up"
        );

        // Clean up: the test must not leak the still-running child.
        let cancel = CancelToken::new();
        let _ = child.terminate(&cancel).await;
    }

    // ---- terminate() wiring to spawn::signal ----

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_delegates_to_the_real_signal_escalation_ladder() {
        // The premise of the stage-1 assertion below: a process that inherited `SIGINT = SIG_IGN`
        // (any `cargo test &` / unattended run) passes it straight to this `sh` child, which then
        // cannot die at rung 1 no matter how correct the ladder is. See
        // [`signal::ensure_sigint_reaches_children`].
        signal::ensure_sigint_reaches_children();

        let dir = tempfile::tempdir().expect("real tempdir");
        let spec = ChildSpawnSpec {
            command: sh_command("while true; do sleep 1; done"),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let jsonl_path = dir.path().join("terminate.jsonl");
        let child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");
        let pid = child.id().expect("live child has a pid");

        let cancel = CancelToken::new();
        // A GENEROUS stage-1 grace, deliberately not the 1000ms production constant. The
        // behavioural claim under test is "a plain `sh` loop dies to SIGINT alone, so the ladder
        // stops at rung 1" — asserting that against `SIGINT_GRACE` silently also asserts "and the
        // OS reaps it, and this task gets scheduled, inside one second", which is false on a loaded
        // machine: with all cores pinned this test escalated to `Sigterm` after exactly 1.01s, i.e.
        // it failed on the wall clock while the SIGINT it claims to test had worked perfectly.
        // `SIGINT_GRACE` itself stays at 1000ms — it is the production value and it is correct;
        // only the test's assumption that reaping always beats it was wrong.
        let graces = signal::EscalationGraces {
            sigint: std::time::Duration::from_secs(30),
            ..signal::EscalationGraces::default()
        };
        let started = tokio::time::Instant::now();
        let outcome = child
            .terminate_with_graces(&cancel, graces)
            .await
            .expect("terminate confirms real exit");

        assert_eq!(
            outcome.stage,
            signal::EscalationStage::Sigint,
            "a plain sh loop (no signal traps) must die to SIGINT alone"
        );
        assert!(
            started.elapsed() < graces.sigint,
            "a SIGINT-obeying child must not require escalation past stage 1"
        );

        let alive = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status();
        assert!(
            alive.map(|s| !s.success()).unwrap_or(true),
            "kill -0 must fail after terminate() returns — the OS process is really gone"
        );
    }

    /// The escalation ladder must reach the child's DESCENDANTS, not only the direct child.
    ///
    /// `SpawnedChild::spawn` puts the child in its own process group precisely so this holds; a
    /// pid-only ladder would SIGKILL the direct child at stage 3 and leave its whole subtree
    /// running, orphaned into a detached process group nothing holds a handle to — a real process
    /// leak on every subagent cancel/timeout, since a subagent child is a `cyrup` re-exec that is
    /// normally blocked on a descendant it spawned itself (a bash-tool command, `cargo`, a nested
    /// subagent). Asserts against the OS, not this crate's bookkeeping.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_reaches_the_childs_own_descendants_not_just_the_direct_child() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let pid_path = dir.path().join("grandchild.pid");
        // A FOREGROUND descendant, matching the real subagent shape: the direct child sits in
        // `wait(2)` on a process it spawned itself (a bash-tool command, `cargo`, a nested
        // subagent). Deliberately not `sleep 300 &` — POSIX has a non-interactive shell set
        // SIGINT/SIGQUIT to SIG_IGN in an ASYNCHRONOUS child, which would make the descendant
        // immune to stage 1 for reasons that have nothing to do with signal targeting.
        //
        // The inner `sh` publishes its own pid via an atomic rename (so the file is never read
        // half-written) and then `exec`s, keeping that same pid — the readiness-marker idiom
        // `spawn::signal`'s own tests use, rather than a fixed sleep that CPU contention outruns.
        // The trailing `; :` is load-bearing. `sh_command` runs this through `/bin/sh -c <script>`,
        // and a `-c` script that is a SINGLE simple command triggers the shell's exec-through
        // optimization: the outer shell REPLACES itself with the inner `sh`, which then `exec`s
        // `sleep`, collapsing all three into ONE pid — so the fixture created no descendant at all
        // and the `assert_ne!` below failed with left == right. A second command in the list defeats
        // that optimization, forcing the outer shell to stay resident and genuinely fork the inner
        // one. Deliberately NOT `… & wait`: that would make the descendant an ASYNCHRONOUS child,
        // which POSIX gives SIG_IGN for SIGINT/SIGQUIT — exactly the confound the comment above
        // warns against. `; :` keeps the descendant synchronous.
        let script = format!(
            "sh -c 'echo $$ > \"{path}.tmp\"; mv \"{path}.tmp\" \"{path}\"; exec sleep 300' ; :",
            path = pid_path.display()
        );
        let spec = ChildSpawnSpec {
            command: sh_command(&script),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let jsonl_path = dir.path().join("descendants.jsonl");
        let child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");
        let child_pid = child.id().expect("live child has a pid");

        let grandchild_pid = read_published_pid(&pid_path, Duration::from_secs(10))
            .await
            .expect("the child script publishes its descendant's pid");
        assert_ne!(
            grandchild_pid, child_pid,
            "the script must really have forked a separate descendant process"
        );

        let cancel = CancelToken::new();
        let _outcome = child
            .terminate(&cancel)
            .await
            .expect("terminate confirms real exit");

        assert!(
            pid_is_terminated(grandchild_pid, Duration::from_secs(10)).await,
            "the child's own descendant (pid {grandchild_pid}) must be terminated by the \
             escalation ladder too, not left running as an orphan after the direct child \
             (pid {child_pid}) was signalled"
        );
    }

    /// A descendant that left the child's process group dies with it when the run was CANCELLED.
    ///
    /// The child's `bash` tool starts every command in a session of its own, and a cancelled run
    /// leaves no time for the child's signal handler to kill those groups: with the token already
    /// cancelled the ladder sends SIGINT, SIGTERM and SIGKILL back to back. The group kill then
    /// reached the child and left its tool's command running (`sleep 61` after an abort, parent
    /// pid 1, a group of its own), through the foreground `subagent` tool and through a codemode
    /// script that called it alike. `setsid` here is what the tool does to its command.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_on_a_cancelled_run_reaches_a_descendant_that_left_the_childs_group() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let pid_path = dir.path().join("detached.pid");
        // Foreground `setsid`, so the descendant is synchronous (not SIGINT-ignoring as an `&` job
        // would be) and the outer shell stays resident (the trailing `; :`): see the sibling test.
        let script = format!(
            "setsid sh -c 'echo $$ > \"{path}.tmp\"; mv \"{path}.tmp\" \"{path}\"; exec sleep 300' ; :",
            path = pid_path.display()
        );
        let spec = ChildSpawnSpec {
            command: sh_command(&script),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let child = SpawnedChild::spawn(spec, &dir.path().join("detached.jsonl"))
            .await
            .expect("scripted sh child spawns");
        let child_pid = child.id().expect("live child has a pid");
        let detached_pid = read_published_pid(&pid_path, Duration::from_secs(10))
            .await
            .expect("the child script publishes its descendant's pid");
        let group_of = |pid: u32| {
            nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid as nix::libc::pid_t)))
                .map(nix::unistd::Pid::as_raw)
        };
        assert_eq!(
            group_of(child_pid).ok(),
            i32::try_from(child_pid).ok(),
            "the child leads its own group"
        );
        assert_ne!(
            group_of(detached_pid).ok(),
            i32::try_from(child_pid).ok(),
            "the fixture's descendant must really have left the child's group"
        );

        let cancel = CancelToken::new();
        cancel.cancel();
        let _outcome = child
            .terminate(&cancel)
            .await
            .expect("terminate confirms real exit");

        assert!(
            pid_is_terminated(detached_pid, Duration::from_secs(10)).await,
            "the descendant that left the child's group (pid {detached_pid}) outlived the abort of \
             the child (pid {child_pid})"
        );
    }

    /// The script of the fixtures below: a foreground `setsid` descendant, the way the child's
    /// `bash` tool starts a command (see the abort test above for why it is foreground and why the
    /// outer shell stays resident). It publishes its own pid at `pid_path`.
    #[cfg(target_os = "linux")]
    fn detached_descendant_script(pid_path: &Path) -> String {
        format!(
            "setsid sh -c 'echo $$ > \"{path}.tmp\"; mv \"{path}.tmp\" \"{path}\"; exec sleep 300' ; :",
            path = pid_path.display()
        )
    }

    /// Asserts the fixture's premise: the child leads its own group and the descendant is in
    /// another one, so no group signal sent to the child can reach it.
    #[cfg(target_os = "linux")]
    fn assert_descendant_left_the_group(child_pid: u32, detached_pid: u32) {
        let group_of = |pid: u32| {
            nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid as nix::libc::pid_t)))
                .map(nix::unistd::Pid::as_raw)
        };
        assert_eq!(
            group_of(child_pid).ok(),
            i32::try_from(child_pid).ok(),
            "the child leads its own group"
        );
        assert_ne!(
            group_of(detached_pid).ok(),
            i32::try_from(child_pid).ok(),
            "the fixture's descendant must really have left the child's group"
        );
    }

    /// SUBA-217 — the same, when the child is stopped because its TIMEOUT ran out.
    ///
    /// `terminate_on_timeout` is the ladder of the external CLI runs, the acceptance `verify`
    /// commands and the bounded argv runs; it signalled the child, or its group when it leads one,
    /// and nothing else, so a descendant that moved to a session of its own survived the stop of
    /// the child it belonged to, re-parented to init. The fixture is led by `process_group(0)`
    /// as those callers' children are.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_on_timeout_reaches_a_descendant_that_left_the_childs_group() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let pid_path = dir.path().join("detached.pid");
        let spawn = sh_command(&detached_descendant_script(&pid_path));
        let mut command = tokio::process::Command::new(&spawn.binary);
        command
            .args(&spawn.base_args)
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().expect("scripted sh child spawns");
        let child_pid = child.id().expect("live child has a pid");
        let detached_pid = read_published_pid(&pid_path, Duration::from_secs(10))
            .await
            .expect("the child script publishes its descendant's pid");
        assert_descendant_left_the_group(child_pid, detached_pid);

        signal::terminate_on_timeout_with_grace(&mut child, Duration::from_millis(200))
            .await
            .expect("the timeout ladder confirms the child's exit");

        assert!(
            pid_is_terminated(detached_pid, Duration::from_secs(10)).await,
            "the descendant that left the child's group (pid {detached_pid}) outlived the timeout \
             stop of the child (pid {child_pid})"
        );
    }

    /// SUBA-217 — the same, when the child is ABANDONED: its handle is dropped with no
    /// `terminate`, so the `Drop` guard's group kill is all that runs.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_a_spawned_child_reaches_a_descendant_that_left_the_childs_group() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let pid_path = dir.path().join("detached.pid");
        let spec = ChildSpawnSpec {
            command: sh_command(&detached_descendant_script(&pid_path)),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: Vec::new(),
        };
        let child = SpawnedChild::spawn(spec, &dir.path().join("detached.jsonl"))
            .await
            .expect("scripted sh child spawns");
        let child_pid = child.id().expect("live child has a pid");
        let detached_pid = read_published_pid(&pid_path, Duration::from_secs(10))
            .await
            .expect("the child script publishes its descendant's pid");
        assert_descendant_left_the_group(child_pid, detached_pid);
        assert!(
            !pid_is_terminated(detached_pid, Duration::from_millis(0)).await,
            "precondition: the descendant must be running before the handle is dropped"
        );

        drop(child);

        assert!(
            pid_is_terminated(detached_pid, Duration::from_secs(10)).await,
            "the descendant that left the child's group (pid {detached_pid}) outlived the drop of \
             the child (pid {child_pid})"
        );
    }

    /// SUBA-039 — DROPPING a `SpawnedChild` (rather than calling `terminate`/`finish`) must not
    /// orphan its detached process group.
    ///
    /// THE USER ACTION: an orchestrator cancels a delegation, a `timeout` fires, or a `select!`
    /// arm wins, and the future driving a live child is dropped at an `.await`. This is the
    /// JS→Rust gap: a JS `async` function always settles, so pi's cleanup always runs; a Rust
    /// future can be dropped at ANY await point, and neither of this type's two cleanup entry
    /// points (`terminate`, `finish`) is reached when that happens. Combined with
    /// `process_group(0)` — which detaches the child from the terminal's foreground group so the
    /// user's Ctrl-C cannot reach it either — the whole subtree ran for the machine's uptime.
    ///
    /// The assertion is on the DESCENDANT, and that is the point: `kill_on_drop(true)` would kill
    /// the direct child and leave this pid running, so a test that only checked the direct child
    /// would pass against the inadequate fix. The direct child is deliberately not asserted on —
    /// after its parent (this test process) drops the handle it is a zombie until tokio's orphan
    /// reaper runs on the next SIGCHLD, which is not what this test is about.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_a_spawned_child_kills_its_whole_process_group_rather_than_orphaning_it() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let pid_path = dir.path().join("grandchild.pid");
        // Same fixture shape as the escalation-ladder descendant test above, including the
        // load-bearing trailing `; :` that defeats `sh -c`'s exec-through optimization (SUBA-067:
        // without it all three processes collapse into ONE pid and the test proves nothing).
        let script = format!(
            "sh -c 'echo $$ > \"{path}.tmp\"; mv \"{path}.tmp\" \"{path}\"; exec sleep 300' ; :",
            path = pid_path.display()
        );
        let spec = ChildSpawnSpec {
            command: sh_command(&script),
            args: Vec::new(),
            task_arg: String::new(),
            env_overlay: HashMap::new(),
            cwd: dir.path().to_path_buf(),
            temp_files: vec![dir.path().join("task.txt")],
        };
        std::fs::write(dir.path().join("task.txt"), b"spilled task")
            .expect("write the temp file the drop must also clean up");
        let jsonl_path = dir.path().join("dropped.jsonl");
        let child = SpawnedChild::spawn(spec, &jsonl_path)
            .await
            .expect("scripted sh child spawns");
        let child_pid = child.id().expect("live child has a pid");
        let grandchild_pid = read_published_pid(&pid_path, Duration::from_secs(10))
            .await
            .expect("the child script publishes its descendant's pid");
        assert_ne!(
            grandchild_pid, child_pid,
            "the script must really have forked a separate descendant process"
        );
        // The precondition the absence-assertion below needs (blind spot 4 in the sweep rules): the
        // descendant is genuinely ALIVE right now, so "it is gone" cannot pass vacuously.
        assert!(
            !pid_is_terminated(grandchild_pid, Duration::from_millis(0)).await,
            "precondition: the descendant must be running before the handle is dropped"
        );

        drop(child);

        assert!(
            pid_is_terminated(grandchild_pid, Duration::from_secs(10)).await,
            "an abandoned child's descendant (pid {grandchild_pid}) must be SIGKILLed by the Drop \
             guard, not left running in a detached group nothing holds a handle to"
        );
        assert!(
            !dir.path().join("task.txt").exists(),
            "R-SA-067 temp-file cleanup is now unconditional: the drop path must remove it too"
        );
    }

    /// Poll for the pid published (via an atomic rename, so it is never read half-written) by a
    /// test child script, up to `timeout`. `None` means it never appeared.
    #[cfg(unix)]
    async fn read_published_pid(path: &Path, timeout: Duration) -> Option<u32> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Ok(contents) = std::fs::read_to_string(path)
                && let Ok(pid) = contents.trim().parse::<u32>()
            {
                return Some(pid);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Poll, up to `timeout`, until `pid` is confirmed terminated at the OS level.
    ///
    /// "Terminated" means gone from the process table OR an un-reaped zombie: this pid's parent
    /// (the direct child) dies in the same escalation, so the zombie is awaiting reaping by
    /// whatever it was reparented to, which is outside this test's control and is not the thing
    /// under test — the thing under test is that it stopped running at all.
    #[cfg(unix)]
    async fn pid_is_terminated(pid: u32, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // `kill(pid, None)` sends nothing; it only probes existence/permission. An error
            // (ESRCH) means the pid is genuinely gone from the process table.
            let nix_pid = nix::unistd::Pid::from_raw(pid as nix::libc::pid_t);
            if nix::sys::signal::kill(nix_pid, None).is_err() {
                return true;
            }
            // Still listed: on Linux that can be an un-reaped zombie. `/proc/<pid>/stat`'s state
            // field is the one right after the `(comm)` field, which may itself contain spaces —
            // hence splitting on the LAST ')' rather than on whitespace.
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && stat
                    .rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
            {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
