//! `/subagents-doctor` concurrent check runner (func-SA §5.6 R-SA-131; arch-SA §6.8,
//! `registration/doctor.rs`).
//!
//! # What this module implements
//!
//! [`DoctorRunner::run`] executes, **concurrently** (`tokio::join!` over independent, read-only
//! probes — never sequentially), the six checks R-SA-131 mandates at minimum plus SUBA-035's
//! model-scope diagnostic — SEVEN [`DoctorCheck`]s in the returned [`DoctorReport`], not six:
//!
//! (a) [`check_binary_resolution`] — resolvability of the `cyrup` binary used for subagent
//!     re-exec, per R-SA-045's five-tier resolution ladder
//!     (`crate::spawn::resolve_spawn_command`: env override, the running image's path, that
//!     image's inode via `/proc/self/exe`, the deleted-marker-stripped path, then `PATH`).
//!     Per arch-SA §6.8's "Doctor check sequencing" note, this is the ONE check that spawns a
//!     subprocess: a short-timeout `<binary> --version` probe, matching R-SA-045's resolution
//!     intent without requiring a real model-probe spawn.
//! (b) [`check_temp_dir_writable`] — writability of the temp-scope root directory used for
//!     async run/artifact storage (the `async_root`/`AsyncRoot` this crate's `background::`
//!     subsystem writes `status.json`/`events.jsonl`/etc. under).
//! (c) [`check_config_json`] — presence and parse-validity of `config.json`
//!     ([`crate::registration::SubagentExtensionConfig`]'s on-disk form).
//! (d), (e) and (g) are ONE function, [`run_discovery_checks`], which runs
//!     [`crate::discovery::discover_agents_all`] (Phase 2, already written) exactly once — reusing
//!     that entry point rather than re-implementing any discovery/walk logic here, and never
//!     running discovery twice — and returns the `(agents, chains, model_scope)` triple:
//!     (d) presence/count of discovered agent persona files across all scopes;
//!     (e) presence/count of discovered chain files, from the same call's `chains` field;
//!     (g) SUBA-035's `subagents.modelScope` diagnostic (see [`model_scope_check`]), derived from
//!     the same call's `model_scope` field.
//! (f) [`check_provider_catalog_freshness`] — provider/model catalog freshness per configured
//!     agent override. Per func-SA §5.6 R-SA-131's own parenthetical and arch-SA §12 item 11, this
//!     intentionally reports only catalog **freshness** (an mtime/staleness stat against the
//!     already-discovered agents' configured models), never catalog **content** — live model-probe
//!     spawning and the catalog-diffing/generation algorithm itself
//!     (`/subagents-refresh-provider-models`, `/subagents-generate-profiles`,
//!     `/subagents-check-profile`) are explicitly deferred to a follow-up addendum (func-SA §9 item
//!     31; arch-SA §12 item 11) — **not implemented in this file, and not implemented anywhere in
//!     this crate as of this phase.**
//!
//! The report's fixed order is (a), (b), (c), (d), (e), (f), (g) — the model-scope check is
//! emitted LAST, after the catalog check, even though it is produced alongside (d)/(e).
//!
//! Each check is independently reportable as Ok/Warn/Fail with a human-readable remedy string
//! (R-SA-131's own text) and **catches and records its own failure rather than aborting the whole
//! report** — this task's own framing. No check function in this module ever returns a bare
//! `Result` up to [`DoctorRunner::run`]'s caller; every fallible step inside a check is caught at
//! that check's own boundary and folded into a [`CheckStatus::Fail`]/[`CheckStatus::Warn`]
//! [`DoctorCheck`] instead, so one misconfigured check (e.g. a missing `config.json`) can never
//! prevent the other six from reporting.
//!
//! # Deferred to later phases (do not implement here)
//!
//! - Live model-probe checks (catalog *content*, not *freshness*) — func-SA §9 item 31, arch-SA
//!   §12 item 11. Owned by a future `registration/profiles.rs`-adjacent addendum, not this file.
//! - `/subagents-doctor`'s own slash-command descriptor/registration (the command name, help text,
//!   completions) — owned by `registration/slash_commands.rs`, a sibling phase of this crate's
//!   build-out that does not exist yet as of this task. This file exposes [`DoctorRunner`] as a
//!   plain, callable type; wiring it to the `/subagents-doctor` command name is that later phase's
//!   job, exactly as `registration/mod.rs`'s own doc comment already documents for
//!   `slash_commands.rs`/`profiles.rs`/`cost.rs`.
//! - Rendering a [`DoctorReport`] to a human-facing string (the actual `ctx.ui.notify`/terminal
//!   output shape) — left to whichever later phase wires this into `HostCtx` output, since this
//!   module has no dependency on `cyrup-tui`/`cyrup-ext`'s UI surface at all (arch-SA §2.1's
//!   crate-boundary rule). [`DoctorReport`] is a plain, `Display`-free data type here; a caller
//!   that wants a rendered string builds it from the public fields.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::discovery::types::AgentSource;
use crate::discovery::{self, AgentDiscoveryConfig, AgentDiscoveryResult};
use crate::registration::SubagentExtensionConfig;
use crate::spawn::{self, SpawnCommand};

/// Bounded timeout for the one subprocess this module ever spawns (the binary-resolution
/// version-probe, check (a)) — matches this file's own "genuinely synchronous, short-lived
/// command" framing (arch-SA §6.8) rather than the much longer deadlines a real subagent run may
/// use elsewhere in this crate.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Staleness threshold for the provider-catalog-freshness check (f): a catalog cache file whose
/// mtime is older than this is reported `Warn`, not `Fail` — a stale catalog is a "you may want to
/// refresh this" signal, never a hard failure that would make `/subagents-doctor` non-conformant
/// just because an operator has not run `/subagents-refresh-provider-models` recently. Target: 7
/// days, generous enough that routine day-to-day use never trips it while still catching a catalog
/// that has clearly gone unmaintained.
const CATALOG_STALE_THRESHOLD: Duration = Duration::from_secs(7 * 24 * 60 * 60);

// =================================================================================================
// CheckStatus / DoctorCheck / DoctorReport (func-SA §4's illustrative `DoctorReport` shape)
// =================================================================================================

/// One check's outcome (func-SA §4: `DoctorCheck{name, status: Ok|Warn|Fail, detail, remedy}`).
///
/// `Ok` means the check found nothing actionable; `Warn` means a non-fatal, "you may want to look
/// at this" condition (e.g. zero agents discovered, a stale provider catalog); `Fail` means a
/// condition that will actually break subagent execution (e.g. the temp-scope root is not
/// writable, `config.json` fails to parse).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    /// The check found nothing actionable.
    Ok,
    /// A non-fatal, advisory condition.
    Warn,
    /// A condition that will actually break subagent execution.
    Fail,
}

impl CheckStatus {
    /// `true` for [`CheckStatus::Warn`] or [`CheckStatus::Fail`] — the two statuses A-SA-16
    /// expects a deliberately misconfigured environment to produce for exactly the checks that are
    /// actually misconfigured.
    #[must_use]
    pub fn is_actionable(self) -> bool {
        !matches!(self, CheckStatus::Ok)
    }
}

impl std::fmt::Display for CheckStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CheckStatus::Ok => "ok",
            CheckStatus::Warn => "warn",
            CheckStatus::Fail => "fail",
        })
    }
}

/// One diagnostic check's full result (func-SA §4 `DoctorCheck`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DoctorCheck {
    /// A short, stable, machine-referenceable name for this check (e.g. `"binary-resolution"`) —
    /// stable across releases so tooling/tests can assert on a specific check by name rather than
    /// by its position in the report's `Vec`.
    pub name: String,
    /// This check's outcome.
    pub status: CheckStatus,
    /// A human-readable sentence describing what was found (present regardless of status — even
    /// an `Ok` check reports what it verified, e.g. `"12 agents discovered"`).
    pub detail: String,
    /// A human-readable remedy string, present whenever `status != Ok` (R-SA-131: "Each check MUST
    /// be independently reportable as Ok/Warn/Fail with a human-readable remedy string"). `None`
    /// for an `Ok` check, which has nothing to remedy.
    pub remedy: Option<String>,
}

impl DoctorCheck {
    /// Constructs an `Ok` check with no remedy.
    #[must_use]
    pub fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: CheckStatus::Ok,
            detail: detail.into(),
            remedy: None,
        }
    }

    /// Constructs a `Warn` check with a remedy.
    #[must_use]
    pub fn warn(
        name: impl Into<String>,
        detail: impl Into<String>,
        remedy: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            status: CheckStatus::Warn,
            detail: detail.into(),
            remedy: Some(remedy.into()),
        }
    }

    /// Constructs a `Fail` check with a remedy.
    #[must_use]
    pub fn fail(
        name: impl Into<String>,
        detail: impl Into<String>,
        remedy: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            status: CheckStatus::Fail,
            detail: detail.into(),
            remedy: Some(remedy.into()),
        }
    }
}

/// The full `/subagents-doctor` report: every check's result, in the fixed order
/// [`DoctorRunner::run`] assembles them (a..f per R-SA-131's own lettering) — never reordered by
/// completion order, even though the checks themselves run concurrently (mirrors this crate's
/// established "concurrent execution, deterministic result ordering" convention, e.g.
/// `spawn::parallel`'s pre-sized `Vec<Option<StepResult>>` indexed by original position).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DoctorReport {
    /// Every check's result, in fixed a..f order.
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    /// `true` if every check reported `Ok`.
    #[must_use]
    pub fn all_ok(&self) -> bool {
        self.checks.iter().all(|c| c.status == CheckStatus::Ok)
    }

    /// Every check whose status is `Warn` or `Fail` (A-SA-16's "exactly the expected Warn/Fail
    /// subset" assertion target).
    #[must_use]
    pub fn actionable(&self) -> Vec<&DoctorCheck> {
        self.checks
            .iter()
            .filter(|c| c.status.is_actionable())
            .collect()
    }

    /// Look up one check by its stable [`DoctorCheck::name`].
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&DoctorCheck> {
        self.checks.iter().find(|c| c.name == name)
    }
}

// =================================================================================================
// Stable check names (used by DoctorCheck::name / DoctorReport::find, and by this module's tests)
// =================================================================================================

/// Check (a): binary resolvability.
pub const CHECK_BINARY_RESOLUTION: &str = "binary-resolution";
/// Check (b): temp-scope root writability.
pub const CHECK_TEMP_DIR_WRITABLE: &str = "temp-dir-writable";
/// Check (c): `config.json` presence/parse-validity.
pub const CHECK_CONFIG_JSON: &str = "config-json";
/// Check (d): discovered agent persona file count.
pub const CHECK_AGENT_DISCOVERY: &str = "agent-discovery";
/// Check (e): discovered chain file count.
pub const CHECK_CHAIN_DISCOVERY: &str = "chain-discovery";
/// Check (f): provider/model catalog freshness.
pub const CHECK_PROVIDER_CATALOG_FRESHNESS: &str = "provider-catalog-freshness";

/// SCOPE_14: the async-root reaper's last recorded pass, read back from its maintenance log.
///
/// **Appended, never inserted.** [`DoctorReport`]'s order is fixed and stable across releases
/// (see its own doc), so a new check goes at the end of [`DoctorRunner::run`]'s vec and every
/// existing index keeps its meaning.
pub const CHECK_ASYNC_RETENTION: &str = "async-retention";

/// SUBA-035: the active `subagents.modelScope` policy — enforcement is live
/// (`exec/model_scope.rs`) but nothing surfaced it, so an operator debugging "why did my model
/// choice not apply" got no hint from `/subagents-doctor` that a scope policy was filtering it.
pub const CHECK_MODEL_SCOPE: &str = "model-scope";

// =================================================================================================
// DoctorRunner
// =================================================================================================

/// Everything one [`DoctorRunner::run`] call needs, assembled by the caller (normally
/// `extension.rs`'s `/subagents-doctor` command handler, a later phase) from cyrup's own resolved
/// directory/settings state — mirrors [`AgentDiscoveryConfig`]'s own "caller assembles already-
/// resolved paths, this type performs no directory-resolution of its own" convention.
#[derive(Clone, Debug)]
pub struct DoctorRunner {
    /// The temp-scope root directory used for async run/artifact storage (check b) — the same
    /// `async_root` this crate's `background::` subsystem writes `status.json`/`events.jsonl`/etc.
    /// under (plain `&Path`, not a dedicated wrapper type, matching `background::control`'s own
    /// established convention of threading `async_root: &Path` through every call site rather than
    /// introducing an `AsyncRoot` newtype).
    pub async_root: PathBuf,
    /// Path to this extension's `config.json` (check c) — the on-disk form of
    /// [`SubagentExtensionConfig`].
    pub config_json_path: PathBuf,
    /// Agent/chain discovery configuration (checks d/e), already resolved by the caller exactly as
    /// [`discovery::discover_agents_all`]'s own doc comment expects.
    pub discovery_config: AgentDiscoveryConfig,
    /// Path to the provider/model catalog cache file (check f), if one is configured. `None` means
    /// no catalog has ever been generated (`/subagents-generate-profiles` has never been run for
    /// this installation) — a normal, `Warn`-not-`Fail` condition, not a missing-config error.
    pub provider_catalog_path: Option<PathBuf>,
}

impl DoctorRunner {
    /// Run all six R-SA-131 checks plus SUBA-035's model-scope diagnostic — SEVEN checks —
    /// **concurrently** (`tokio::join!` over independent, read-only
    /// probes — arch-SA §6.8's "Doctor check sequencing" note: "all checks run concurrently... then
    /// render one `DoctorReport` synchronously"), returning one [`DoctorReport`] in fixed a..g
    /// order. Never fails: every check catches its own errors internally (see this module's own
    /// top-level doc), so this method has no `Result` return type at all — a caller can always
    /// render *something*, even in a maximally broken environment.
    pub async fn run(&self) -> DoctorReport {
        let (binary, temp_dir, config, discovery_result, catalog, async_retention) = tokio::join!(
            check_binary_resolution(),
            check_temp_dir_writable(&self.async_root),
            check_config_json(&self.config_json_path),
            run_discovery_checks(&self.discovery_config),
            check_provider_catalog_freshness(
                self.provider_catalog_path.as_deref(),
                &self.discovery_config,
            ),
            // SCOPE_14 (h). DERIVED from `async_root` rather than carried as a field of its own:
            // the maintenance root is pure path arithmetic over the very directory check (b)
            // already names, so a separate field could only ever disagree with it — or, worse, be
            // left `None` by a caller and silently disable the check.
            check_async_retention(&self.async_root),
        );

        let (agents, chains, model_scope) = discovery_result;

        DoctorReport {
            checks: vec![
                binary,
                temp_dir,
                config,
                agents,
                chains,
                catalog,
                model_scope,
                // (h) APPENDED. Never inserted above: every index in this vec is part of the
                // report's stable contract.
                async_retention,
            ],
        }
    }
}

// =================================================================================================
// (a) Binary resolution (R-SA-045)
// =================================================================================================

/// Check (a): resolvability of the `cyrup` binary used for subagent re-exec, per R-SA-045's
/// five-tier resolution ladder ([`spawn::resolve_spawn_command`]). Per arch-SA §6.8, this is the ONE
/// check in this module that spawns a subprocess: a short-timeout `<binary> --version` probe,
/// bounded by [`VERSION_PROBE_TIMEOUT`] — proving the resolved binary is not merely a path that
/// exists on disk, but one that actually executes and responds, without needing a real model-probe
/// spawn (that is explicitly out of scope here, see this module's top doc).
///
/// - `Fail` if the resolved path does not exist at all (tier 2/3 resolved to nothing usable) —
///   every subagent spawn will fail immediately.
/// - `Warn` if the resolved path exists but the version-probe subprocess did not exit
///   successfully within [`VERSION_PROBE_TIMEOUT`] (spawn failure, non-zero exit, or timeout) —
///   the binary MIGHT still work for a real subagent invocation (a `--version` flag is not
///   guaranteed universally supported by every possible `CYRUP_SUBAGENT_BINARY` override a caller
///   could configure), so this is advisory, not fatal.
/// - `Ok` if the probe subprocess spawns and exits successfully within the timeout.
async fn check_binary_resolution() -> DoctorCheck {
    let resolved = spawn::resolve_spawn_command();
    check_binary_resolution_for(&resolved).await
}

/// The pure(r) core of [`check_binary_resolution`], parameterized over the already-resolved
/// [`SpawnCommand`] so this module's own tests can exercise every branch (missing binary, binary
/// that exists but fails `--version`, binary that succeeds) without depending on
/// `spawn::resolve_spawn_command`'s ambient real-environment resolution.
async fn check_binary_resolution_for(resolved: &SpawnCommand) -> DoctorCheck {
    // A relative/bare binary name (tier-3 PATH fallback, e.g. literal "cyrup") is not something
    // this check can `Path::exists()` against directly — it is resolved by the OS/tokio at spawn
    // time via PATH lookup, which is exactly what the version-probe subprocess spawn below already
    // exercises. Only an ABSOLUTE resolved path (the common tier-1/tier-2 case) is checked for
    // on-disk existence up front, so a bare `PATH`-relative name does not spuriously `Fail` this
    // check before ever attempting the probe.
    if resolved.binary.is_absolute() && !resolved.binary.exists() {
        return DoctorCheck::fail(
            CHECK_BINARY_RESOLUTION,
            format!(
                "resolved subagent binary does not exist: {}",
                resolved.binary.display()
            ),
            format!(
                "verify CYRUP_SUBAGENT_BINARY (if set) points at a real executable, or that \
                 std::env::current_exe() resolves correctly for this installation; resolved path \
                 was {}",
                resolved.binary.display()
            ),
        );
    }

    let mut argv = resolved.base_args.clone();
    argv.push("--version".to_string());

    let mut probe_command = tokio::process::Command::new(&resolved.binary);
    probe_command
        .args(&argv)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // SUBA-037: without this, the `tokio::time::timeout` below drops the `status()` future on
        // expiry and the probe child is LEAKED — `/subagents-doctor` on a misconfigured install
        // (exactly what doctor exists for) would leave a hung `cyrup --version` behind on every
        // invocation, and the report said only that the probe timed out.
        //
        // This probe deliberately does NOT set `process_group(0)` (unlike `spawn/mod.rs`'s subagent
        // children), so the pid-targeted SIGKILL `kill_on_drop` sends is sufficient and no
        // negative-pgid logic is needed here. The pattern is already established in this crate at
        // `extension.rs`'s stream probe and `watchdog/lsp_diagnostics.rs`; this was the one site
        // that missed it.
        .kill_on_drop(true);

    #[cfg(unix)]
    {
        // `spawn::resolve_spawn_command` tier 3 execs through `/proc/self/exe` (this process's
        // inode-pinned image, still valid after a rebuild replaced the file on disk). Present the
        // real program name as `argv[0]` so the version probe reads as `cyrup` in `ps` rather than
        // as the magic link; this changes only `argv[0]`, never which inode runs.
        if let Some(arg0) = resolved.arg0() {
            probe_command.arg0(arg0);
        }
    }

    let probe = probe_command.status();

    match tokio::time::timeout(VERSION_PROBE_TIMEOUT, probe).await {
        Ok(Ok(status)) if status.success() => DoctorCheck::ok(
            CHECK_BINARY_RESOLUTION,
            format!(
                "subagent re-exec binary resolved and responded: {}",
                resolved.binary.display()
            ),
        ),
        Ok(Ok(status)) => DoctorCheck::warn(
            CHECK_BINARY_RESOLUTION,
            format!(
                "resolved binary {} exited non-zero ({status}) on --version probe",
                resolved.binary.display()
            ),
            "confirm the resolved binary is a working cyrup executable; a non-zero --version \
             exit does not necessarily prevent subagent spawns, but is worth investigating"
                .to_string(),
        ),
        Ok(Err(err)) => DoctorCheck::warn(
            CHECK_BINARY_RESOLUTION,
            format!(
                "failed to spawn resolved binary {} for --version probe: {err}",
                resolved.binary.display()
            ),
            "verify CYRUP_SUBAGENT_BINARY (if set) or the current_exe()-resolved path is \
             executable"
                .to_string(),
        ),
        Err(_elapsed) => DoctorCheck::warn(
            CHECK_BINARY_RESOLUTION,
            format!(
                "--version probe against {} did not complete within {:?}",
                resolved.binary.display(),
                VERSION_PROBE_TIMEOUT
            ),
            "the resolved binary may be hung, extremely slow to start, or waiting on stdin; \
             investigate before relying on background subagent runs"
                .to_string(),
        ),
    }
}

// =================================================================================================
// (b) Temp-scope root writability
// =================================================================================================

/// Check (b): writability of the temp-scope root directory used for async run/artifact storage.
///
/// Performed as a real write-probe (create a uniquely named file inside `async_root`, write a
/// handful of bytes, then remove it) rather than a permission-bit inspection — this crate is
/// `#![forbid(unsafe_code)]` and therefore does not call the `access(2)`-class syscalls
/// `cyrup_tools::ops::local::LocalFs::access` uses on Unix; a real write-then-delete probe is
/// portable across platforms, immune to permission-bit/ACL/read-only-filesystem edge cases a
/// metadata-only check could miss, and matches this crate's "spawns real subprocesses, exercises
/// real filesystem behavior" testing convention (this check is not itself a test, but the same
/// "trust the actual OS outcome" philosophy applies).
///
/// - `Fail` if `async_root` does not exist AND cannot be created (parent missing/unwritable), or
///   exists but a real file write inside it fails (permission denied, read-only filesystem, out of
///   space, etc.) — background async runs cannot function without this.
/// - `Ok` if the write-probe round-trips successfully (the probe file is written and removed
///   without error).
async fn check_temp_dir_writable(async_root: &Path) -> DoctorCheck {
    if let Err(err) = tokio::fs::create_dir_all(async_root).await {
        return DoctorCheck::fail(
            CHECK_TEMP_DIR_WRITABLE,
            format!(
                "temp-scope root {} does not exist and could not be created: {err}",
                async_root.display()
            ),
            format!(
                "create {} manually, or point the async-run temp-scope root at a writable \
                 directory",
                async_root.display()
            ),
        );
    }

    let probe_name = format!(
        ".cyrup-subagents-doctor-probe-{}",
        uuid::Uuid::new_v4().as_simple()
    );
    let probe_path = async_root.join(probe_name);

    let write_result = tokio::fs::write(&probe_path, b"doctor-write-probe").await;
    match write_result {
        Ok(()) => {
            // Best-effort cleanup: a failure to remove the probe file does not itself indicate a
            // writability problem (the write above already succeeded, which is the property this
            // check exists to verify) — mirrors `spawn::cleanup_temp_files`'s identical
            // "best-effort, log-don't-fail" convention for its own temp-file removal.
            if let Err(err) = tokio::fs::remove_file(&probe_path).await {
                tracing::warn!(
                    path = %probe_path.display(),
                    error = %err,
                    "doctor temp-dir write-probe file could not be removed after a successful \
                     write; leaving it in place"
                );
            }
            DoctorCheck::ok(
                CHECK_TEMP_DIR_WRITABLE,
                format!("temp-scope root is writable: {}", async_root.display()),
            )
        }
        Err(err) => DoctorCheck::fail(
            CHECK_TEMP_DIR_WRITABLE,
            format!(
                "temp-scope root {} is not writable: {err}",
                async_root.display()
            ),
            format!(
                "check permissions/ownership on {}, or reconfigure the async-run temp-scope root \
                 to a writable directory — background subagent runs cannot persist status/results \
                 without this",
                async_root.display()
            ),
        ),
    }
}

// =================================================================================================
// (c) config.json presence/parse-validity
// =================================================================================================

/// Check (c): presence and parse-validity of `config.json`
/// ([`SubagentExtensionConfig`]'s on-disk form).
///
/// - `Warn` if the file is simply absent — a missing `config.json` is not fatal (tier 5's
///   hardcoded [`SubagentExtensionConfig::default`] applies per R-SA-133), but is worth surfacing
///   so an operator who *intended* to customize it notices the file never got created.
/// - `Fail` if the file exists but is not valid JSON, or does not parse as
///   [`SubagentExtensionConfig`] — the extension will not be able to honor whatever customization
///   the operator intended, and (depending on the caller's own load-time error handling) may
///   surface a confusing downstream error rather than this precise one.
/// - `Ok` if the file exists and parses successfully.
async fn check_config_json(config_json_path: &Path) -> DoctorCheck {
    let contents = match tokio::fs::read_to_string(config_json_path).await {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return DoctorCheck::warn(
                CHECK_CONFIG_JSON,
                format!("config.json not found at {}", config_json_path.display()),
                format!(
                    "this is not fatal — hardcoded defaults apply — but if you intended to \
                     customize subagent settings, create {}",
                    config_json_path.display()
                ),
            );
        }
        Err(err) => {
            return DoctorCheck::fail(
                CHECK_CONFIG_JSON,
                format!(
                    "config.json at {} could not be read: {err}",
                    config_json_path.display()
                ),
                format!("check permissions on {}", config_json_path.display()),
            );
        }
    };

    match serde_json::from_str::<SubagentExtensionConfig>(&contents) {
        Ok(_) => DoctorCheck::ok(
            CHECK_CONFIG_JSON,
            format!(
                "config.json at {} is present and parses successfully",
                config_json_path.display()
            ),
        ),
        Err(err) => DoctorCheck::fail(
            CHECK_CONFIG_JSON,
            format!(
                "config.json at {} failed to parse: {err}",
                config_json_path.display()
            ),
            format!(
                "fix the JSON syntax/shape at {}, or remove the file to fall back to hardcoded \
                 defaults",
                config_json_path.display()
            ),
        ),
    }
}

// =================================================================================================
// (d)/(e)/(g) Agent + chain counts + model-scope policy — ONE discovery pass covers all three
// =================================================================================================

/// Runs [`discovery::discover_agents_all`] exactly once and derives THREE checks from its single
/// result — (d) agent count, (e) chain count and (g) the `subagents.modelScope` policy
/// ([`model_scope_check`]) — so this module never pays the cost of (or risks the counts disagreeing
/// from) running discovery twice.
///
/// All three are caught independently at this function's own boundary (a discovery-level error —
/// R-SA-009's "malformed subagents settings MUST abort discovery" case — surfaces as `Fail` on
/// (d), (e) AND (g), since a single discovery pass covers all three and a failure here means
/// neither count nor policy was obtainable), matching this module's "each check catches its own
/// failure" contract even though the three checks share one underlying computation.
async fn run_discovery_checks(
    cfg: &AgentDiscoveryConfig,
) -> (DoctorCheck, DoctorCheck, DoctorCheck) {
    // Discovery (`discovery::run_discovery`'s callees) is synchronous, real filesystem I/O
    // (R-SA-019: re-scanned per call, never cached) — run it on a blocking-safe spawn so it never
    // blocks this async check's siblings running concurrently in the same `tokio::join!`. The
    // discovery config itself needs to be owned by the spawned task; `AgentDiscoveryConfig`
    // derives `Clone` (arch-SA §3.3), so a cheap clone here is well within this check's own
    // "read-only, independent probe" framing.
    let cfg_owned = cfg.clone();
    let result =
        tokio::task::spawn_blocking(move || discovery::discover_agents_all(&cfg_owned)).await;

    match result {
        Ok(Ok(discovered)) => {
            let agent_count = discovered.agents.len();
            let chain_count = discovered.chains.len();

            let agents_check = if agent_count == 0 {
                DoctorCheck::warn(
                    CHECK_AGENT_DISCOVERY,
                    "0 agent persona files discovered across all scopes",
                    "verify builtin_agents_dir/user/project agent directories are configured and \
                     contain valid .md persona files with name/description frontmatter"
                        .to_string(),
                )
            } else {
                DoctorCheck::ok(
                    CHECK_AGENT_DISCOVERY,
                    format!("{agent_count} agent persona file(s) discovered across all scopes"),
                )
            };

            // A zero chain count is normal and expected (chains are an optional, opt-in feature —
            // unlike agents, a working subagent installation with zero chain files is entirely
            // unremarkable), so this is `Ok`, never `Warn`, regardless of count.
            let chains_check = DoctorCheck::ok(
                CHECK_CHAIN_DISCOVERY,
                format!("{chain_count} chain file(s) discovered across all scopes"),
            );

            (
                agents_check,
                chains_check,
                model_scope_check(discovered.model_scope.as_ref()),
            )
        }
        Ok(Err(err)) => {
            let detail = format!("agent/chain discovery failed: {err}");
            let remedy = "check subagents settings (malformed subagents.* settings abort \
                           discovery entirely per R-SA-009) and agent-directory permissions"
                .to_string();
            (
                DoctorCheck::fail(CHECK_AGENT_DISCOVERY, detail.clone(), remedy.clone()),
                DoctorCheck::fail(CHECK_CHAIN_DISCOVERY, detail.clone(), remedy.clone()),
                // The scope lives in the SAME discovery result, so a failed discovery means the
                // policy is unknown too — reporting "no policy" here would be a lie.
                DoctorCheck::fail(CHECK_MODEL_SCOPE, detail, remedy),
            )
        }
        Err(join_err) => {
            let detail =
                format!("agent/chain discovery task panicked or was cancelled: {join_err}");
            let remedy = "this indicates a bug in discovery itself rather than a configuration \
                           problem; please report it"
                .to_string();
            (
                DoctorCheck::fail(CHECK_AGENT_DISCOVERY, detail.clone(), remedy.clone()),
                DoctorCheck::fail(CHECK_CHAIN_DISCOVERY, detail.clone(), remedy.clone()),
                DoctorCheck::fail(CHECK_MODEL_SCOPE, detail, remedy),
            )
        }
    }
}

/// SUBA-035 — surface the `subagents.modelScope` policy that is actually in force for this cwd.
///
/// Enforcement has been live since SUBA-003 (`exec/model_scope.rs:170-188`), and pi surfaces
/// warn-severity violations and validates the config as part of its settings surface
/// (`runs/shared/model-scope.ts`) — but `rg 'model_scope|modelScope'` over this file returned
/// nothing, so the one place an operator looks when a model override "did not apply" said nothing
/// about the policy filtering it.
///
/// Never `Fail`: a configured scope is a working configuration, not a fault. `Warn` only for the
/// one genuinely broken shape upstream's own `checkModelScope` treats as a no-op — `enforce: true`
/// with no patterns — which looks armed and enforces nothing.
///
/// Includes `strict` (SUBA-050), because once inherited/fallback violations are hard errors an
/// unsurfaced policy becomes an UNEXPLAINED hard failure rather than an unexplained warning.
fn model_scope_check(scope: Option<&crate::exec::model_scope::ModelScopeConfig>) -> DoctorCheck {
    let Some(scope) = scope else {
        return DoctorCheck::ok(
            CHECK_MODEL_SCOPE,
            "no subagents.modelScope policy configured; every resolved model is in scope",
        );
    };
    let patterns = scope.allow.as_deref().unwrap_or(&[]);
    if scope.enforce != Some(true) {
        return DoctorCheck::ok(
            CHECK_MODEL_SCOPE,
            format!(
                "subagents.modelScope present but not enforcing (enforce is not true);                  {} allow pattern(s) are inert",
                patterns.len()
            ),
        );
    }
    if patterns.is_empty() {
        return DoctorCheck::warn(
            CHECK_MODEL_SCOPE,
            "subagents.modelScope has enforce: true with no allow patterns, so it enforces nothing",
            "add an allow list (e.g. [\"anthropic/*\"]) or remove enforce".to_string(),
        );
    }
    DoctorCheck::ok(
        CHECK_MODEL_SCOPE,
        format!(
            "subagents.modelScope enforcing ({}): allow {}; an out-of-scope explicit model is an \
             error, an inherited/fallback one {}",
            if scope.strict == Some(true) {
                "strict"
            } else {
                "non-strict"
            },
            patterns.join(", "),
            if scope.strict == Some(true) {
                "is also an error"
            } else {
                "only warns"
            }
        ),
    )
}

// =================================================================================================
// (f) Provider/model catalog freshness
// =================================================================================================

/// Check (f): provider/model catalog freshness per configured agent override.
///
/// Per R-SA-131's own parenthetical ("Live model-probe checks are explicitly deferred — see §9")
/// and arch-SA §6.8/§12 item 11, this reports only catalog **freshness** (an mtime/staleness stat
/// on the catalog cache file), never catalog **content** — validating that specific configured
/// models actually exist in the catalog, or spawning a live probe against a provider, is the
/// deferred `/subagents-refresh-provider-models`/`/subagents-generate-profiles`/
/// `/subagents-check-profile` algorithm (func-SA §9 item 31), NOT implemented here or anywhere
/// else in this crate as of this phase.
///
/// "Per configured agent override": this check only fires at all when at least one discovered
/// agent actually configures a `model`/`fallback_models` override (an installation with zero
/// model-overriding agents has nothing for a provider catalog to be stale/fresh FOR) — mirroring
/// R-SA-131's own wording ("freshness per configured agent override").
///
/// - `Ok` (with a "no model overrides configured" detail, not a Warn) if no discovered agent
///   configures any `model`/`fallback_models` override — there is nothing to check freshness for.
/// - `Warn` if agents DO configure model overrides but no catalog cache file exists yet, or exists
///   but is older than [`CATALOG_STALE_THRESHOLD`] — advisory, since a missing/stale catalog does
///   not itself break execution (model names are still passed through to the child verbatim; the
///   catalog is a UX/validation aid, not a hard runtime dependency).
/// - `Fail` is never returned by this check — a stale or absent catalog is, by this check's own
///   scope (freshness only, never content/existence-validation), always advisory at worst.
async fn check_provider_catalog_freshness(
    provider_catalog_path: Option<&Path>,
    discovery_cfg: &AgentDiscoveryConfig,
) -> DoctorCheck {
    let cfg_owned = discovery_cfg.clone();
    let has_model_overrides = tokio::task::spawn_blocking(move || {
        discovery::discover_agents_all(&cfg_owned)
            .map(|result| {
                result
                    .agents
                    .iter()
                    .any(|agent| agent.model.is_some() || !agent.fallback_models.is_empty())
            })
            .unwrap_or(false) // a discovery failure here is already fully reported by (d)/(e); this
        // check degrades to "nothing to check" rather than duplicating that
        // failure a third time.
    })
    .await
    .unwrap_or(false);

    if !has_model_overrides {
        return DoctorCheck::ok(
            CHECK_PROVIDER_CATALOG_FRESHNESS,
            "no discovered agent configures a model/fallback-models override; nothing to check \
             catalog freshness against"
                .to_string(),
        );
    }

    let Some(catalog_path) = provider_catalog_path else {
        return DoctorCheck::warn(
            CHECK_PROVIDER_CATALOG_FRESHNESS,
            "one or more agents configure a model override, but no provider/model catalog has \
             ever been generated"
                .to_string(),
            "run /subagents-generate-profiles to build a provider/model catalog cache".to_string(),
        );
    };

    let metadata = match tokio::fs::metadata(catalog_path).await {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return DoctorCheck::warn(
                CHECK_PROVIDER_CATALOG_FRESHNESS,
                format!(
                    "provider catalog cache configured at {} but the file does not exist",
                    catalog_path.display()
                ),
                "run /subagents-generate-profiles to (re)build the provider/model catalog cache"
                    .to_string(),
            );
        }
        Err(err) => {
            return DoctorCheck::warn(
                CHECK_PROVIDER_CATALOG_FRESHNESS,
                format!(
                    "provider catalog cache at {} could not be inspected: {err}",
                    catalog_path.display()
                ),
                format!("check permissions on {}", catalog_path.display()),
            );
        }
    };

    let modified = match metadata.modified() {
        Ok(modified) => modified,
        Err(err) => {
            return DoctorCheck::warn(
                CHECK_PROVIDER_CATALOG_FRESHNESS,
                format!(
                    "provider catalog cache at {} has no readable modification time on this \
                     platform: {err}",
                    catalog_path.display()
                ),
                "freshness cannot be determined on this platform/filesystem; treat the catalog \
                 as potentially stale"
                    .to_string(),
            );
        }
    };

    let age = std::time::SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO); // a modified-in-the-future timestamp (clock skew) is treated
    // as zero age rather than underflowing/erroring.

    if age > CATALOG_STALE_THRESHOLD {
        DoctorCheck::warn(
            CHECK_PROVIDER_CATALOG_FRESHNESS,
            format!(
                "provider catalog cache at {} is {} old (stale threshold: {})",
                catalog_path.display(),
                humanize_duration(age),
                humanize_duration(CATALOG_STALE_THRESHOLD),
            ),
            "run /subagents-refresh-provider-models to refresh the provider/model catalog cache"
                .to_string(),
        )
    } else {
        DoctorCheck::ok(
            CHECK_PROVIDER_CATALOG_FRESHNESS,
            format!(
                "provider catalog cache at {} is fresh ({} old)",
                catalog_path.display(),
                humanize_duration(age),
            ),
        )
    }
}

/// Check (h): what the last async-retention pass in `async_root`'s scope did (SCOPE_14).
///
/// Takes the ASYNC ROOT, not the maintenance root, so there is exactly one place in the crate that
/// knows how the second is derived from the first.
async fn check_async_retention(async_root: &Path) -> DoctorCheck {
    let maintenance_root = crate::background::async_retention::maintenance_root(async_root);
    AsyncRetentionDoctor::resolve(&maintenance_root)
        .await
        .check(&crate::background::async_retention::maintenance_log_path(
            &maintenance_root,
        ))
}

/// Coarse, human-readable duration rendering for doctor detail/remedy strings (e.g. "3d 4h",
/// "45m") — deliberately not a general-purpose formatter, just enough precision for an operator
/// skimming a doctor report.
fn humanize_duration(d: Duration) -> String {
    let total_secs = d.as_secs();
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let minutes = (total_secs % 3_600) / 60;

    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        format!("{total_secs}s")
    }
}

// =================================================================================================
// `/subagents-doctor` human-readable inventory report (pi `buildDoctorReport`, doctor.ts:189-222)
//
// This is the report `/subagents-doctor` actually renders for a terminal user: a Runtime/session
// block, a Filesystem block naming the four scratch directories with each one's existence status,
// and a Discovery block giving per-source agent/chain counts plus a skills inventory. It is a
// DIFFERENT surface from [`DoctorRunner`] above (whose Ok/Warn/Fail concurrent checks remain
// available as a structured, machine-referenceable diagnostic): pi's user-facing doctor is this
// inventory, not a pass/fail check matrix, so this is what the command output reproduces.
//
// The pi Permission-system and Intercom-bridge sections are not rendered here yet. NOTE the
// Intercom-bridge section's rationale changed upstream: since `3ac0ef5` ("Make supervisor
// coordination native", 2026-07-03) `formatIntercomDiagnostic` no longer probes for an installed
// `pi-intercom` package at all — it reports `- supervisor channel: available
// (native:pi-subagents-supervisor-channel)`, which is unconditionally true because the channel is a
// plain filesystem directory (`crate::native_supervisor`). So this section is unported WORK, not an
// "unavailable placeholder" — see `native_supervisor::NATIVE_SUPERVISOR_EXTENSION_DIR`.
//
// The pi Companion-packages section that used to follow the report body is genuinely gone: the same
// commit deleted `companionPackageLines` from `DoctorReportInput` and `extension/companion-
// suggestions.ts` wholesale, so there is nothing left upstream to port.
// =================================================================================================

/// Everything [`build_doctor_report`] renders, assembled by the caller (normally `extension.rs`'s
/// `/subagents-doctor` handler) from cyrup's own resolved directory/session/discovery state — this
/// type performs no I/O beyond the four `Filesystem`-section existence stats [`build_doctor_report`]
/// itself does, mirroring [`DoctorRunner`]'s "caller assembles already-resolved inputs" convention.
#[derive(Clone, Debug)]
pub struct DoctorReportInput<'a> {
    /// The working directory the report is scoped to (Runtime `- cwd:` line).
    pub cwd: &'a Path,
    /// Whether background/async subagent runs can be spawned in this environment (pi
    /// `isAsyncAvailable` — Runtime `- async support:` line).
    pub async_available: bool,
    /// The already-resolved configured session directory string, or `"not configured"` when no
    /// session dir is configured (pi `formatConfiguredSessionDir`).
    pub configured_session_dir: String,
    /// The current session's on-disk `.jsonl` file, if a session is resolvable; its parent
    /// directory is rendered as the `- current session dir:` line.
    pub current_session_file: Option<PathBuf>,
    /// The current session id, if known.
    pub current_session_id: Option<String>,
    /// A non-fatal session-manager error to surface (pi's `- session manager: failed —` line),
    /// rendered only when present.
    pub session_error: Option<String>,
    /// `Filesystem` block: the temp-scope root (pi `TEMP_ROOT_DIR`).
    pub temp_root_dir: PathBuf,
    /// `Filesystem` block: the async-runs directory (pi `ASYNC_DIR`).
    pub async_runs_dir: PathBuf,
    /// `Filesystem` block: the terminal-results directory (pi `RESULTS_DIR`).
    pub results_dir: PathBuf,
    /// `Filesystem` block: the chain-runs directory (pi `CHAIN_RUNS_DIR`).
    pub chain_runs_dir: PathBuf,
    /// The full re-scan-per-call discovery result (pi `discoverAgentsAll(cwd)`), from which the
    /// `Discovery` block derives per-source agent/chain counts and the skills inventory. `Err(msg)`
    /// (pi `lineFromCheck("agents/chains", ...)`, doctor.ts:65-71,131-153 @v0.43.0: a discovery throw — e.g.
    /// R-SA-009's malformed-settings abort — renders `- agents/chains: failed — <msg>` instead of a
    /// fabricated zero-count success.
    pub discovered: Result<&'a AgentDiscoveryResult, &'a str>,
    /// CFG-067 — the already-resolved `Run fan-out budget` block (pi `formatRunFanoutSection`,
    /// `extension/doctor.ts:180-193` @v0.64.0). Resolved by the caller so this report still reads
    /// no environment of its own; [`crate::exec::run_fanout_budget::RunFanoutDoctor::resolve`] is
    /// the production constructor.
    pub run_fanout: crate::exec::run_fanout_budget::RunFanoutDoctor,
    /// SCOPE_9 — the already-resolved `Active async capacity` block (pi
    /// `formatActiveAsyncCapacitySection`, `extension/doctor.ts:188-199` @v0.66.0). Resolved by the
    /// caller, like [`Self::run_fanout`], because measuring it RECONCILES the session's pool — a
    /// filesystem side effect that has no business inside a report formatter.
    pub active_async_capacity: ActiveAsyncCapacityDoctor,
    /// SCOPE_14 — the already-resolved `Async retention` block. Resolved by the caller, like
    /// [`Self::run_fanout`] and [`Self::active_async_capacity`], because reading it is I/O and this
    /// report performs none of its own beyond the `Filesystem` section's four existence stats.
    pub async_retention: AsyncRetentionDoctor,
}

/// pi `formatActiveAsyncCapacitySection` (`extension/doctor.ts:188-199` @v0.66.0) as a VALUE: the
/// reconciled snapshot, resolved once so the report itself touches no filesystem.
///
/// Carries only the snapshot because that is upstream's only variable input — the other two lines
/// are constant prose describing the policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActiveAsyncCapacityDoctor {
    /// `{ used, limit }` for the current session, after reconciliation. `limit: 0` means the
    /// opt-in cap is disabled, and is rendered as `unlimited` — upstream's
    /// `${snapshot.limit || "unlimited"}` (`:195`).
    pub snapshot: crate::background::active_async_capacity::ActiveAsyncCapacitySnapshot,
}

impl ActiveAsyncCapacityDoctor {
    /// The block's lines, from `extension/doctor.ts:194-198`, with the `release:` line rewritten
    /// for cyrup's actual mechanism.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        vec![
            format!(
                "- usage: {}/{} used",
                self.snapshot.used,
                if self.snapshot.limit == 0 {
                    "unlimited".to_string()
                } else {
                    self.snapshot.limit.to_string()
                }
            ),
            "- scope: top-level async runs in the current parent session; foreground and nested \
             children are not charged again"
                .to_string(),
            // Upstream's sentence (`doctor.ts:198`) is reproduced, because it is now TRUE here:
            // `runner_release_verdict`'s first rung is the run's own `process-terminal.json`,
            // matched against the owner's run id and runner instance
            // (`active_async_capacity/inspect.rs`).
            //
            // [CYRUP-DELTA] — one clause is ADDED, and it is operator-visible for a reason. cyrup
            // detaches its runner, so the proof is written by the runner at its own close; a
            // runner that was killed writes none, ever. The confirmed-gone-pid rung beneath the
            // proof is what releases those slots, and an operator reading this line needs to know
            // a slot can come back on a pid verdict rather than on a proof — that is the
            // difference between this build and upstream when a run dies hard.
            "- release: terminal state plus matching observed process-terminal proof, or a \
             confirmed-gone runner pid when the runner died before writing one, or \
             abandoned-timeout for failed runs with a dead runner PID and stale activity when \
             enabled; false keeps unknown-proof slots"
                .to_string(),
        ]
    }
}

/// SCOPE_14 — the `Async retention` block of `/subagents-doctor`, as a VALUE.
///
/// # Why this is a resolved value and not a probe the formatter makes
///
/// [`ActiveAsyncCapacityDoctor`]'s reason, for a different mechanism: the answer lives on disk, in
/// a file written by a DETACHED task in a possibly different process minutes or days ago
/// ([`crate::background::async_retention::append_maintenance_log`]), and reading it is I/O.
/// [`build_doctor_report`] performs none, so [`Self::resolve`] is called by
/// [`crate::extension::SubagentExecutor::run_doctor`] and the formatter renders what it
/// found.
///
/// # Why a log line and not the sweep itself
///
/// The report must never RUN a retention pass. A pass takes a cross-instance lock, renames run
/// trees and deletes them; `/subagents-doctor` is a read-only inventory that an operator may run
/// at any moment, including while a real pass holds that lock. So the doctor reads the pass's own
/// record instead — which is also the only thing it COULD read, the pass having no in-process
/// state to inspect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AsyncRetentionDoctor {
    /// No maintenance log in this scope: retention has not run here yet. A fresh install, or a
    /// session younger than the 60 s schedule delay. Not actionable and not a fault.
    NeverRun,
    /// The last line of the log could not be parsed — a record written by a NEWER build, or a
    /// process killed mid-append. Reported, never treated as a broken installation.
    Unreadable,
    /// The last recorded pass.
    LastPass(Box<crate::background::async_retention::MaintenanceLogLine>),
}

impl AsyncRetentionDoctor {
    /// Read `<maintenance_root>/async-retention-maintenance.jsonl`'s last line.
    ///
    /// `maintenance_root` is [`crate::background::async_retention::maintenance_root`] of the SAME
    /// async root the `Filesystem` block names, so the block describes the scope the operator is
    /// actually in.
    pub async fn resolve(maintenance_root: &Path) -> Self {
        match crate::background::async_retention::read_last_maintenance_line(maintenance_root).await
        {
            crate::background::async_retention::MaintenanceLogRead::Absent => Self::NeverRun,
            crate::background::async_retention::MaintenanceLogRead::Unreadable => Self::Unreadable,
            crate::background::async_retention::MaintenanceLogRead::Line(line) => {
                Self::LastPass(line)
            }
        }
    }

    /// The block's lines.
    ///
    /// Deterministic for a given input: the counts come from a
    /// [`std::collections::BTreeMap`]-backed report and the top skip reason breaks ties on the
    /// reason's own byte order, so two operators reading the same log see the same text.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        match self {
            Self::NeverRun => vec![
                "- last pass: never (no retention pass has run in this scope yet)".to_string(),
                format!(
                    "- policy: run trees older than {} days are reaped, at most {} candidates per \
                     pass",
                    crate::background::async_retention::ASYNC_RETENTION_DAYS,
                    crate::background::async_retention::ASYNC_RETENTION_BATCH_SIZE
                ),
            ],
            Self::Unreadable => vec![
                "- last pass: unreadable (the maintenance log's last line does not parse)"
                    .to_string(),
            ],
            Self::LastPass(line) => {
                let mut lines = vec![format!(
                    "- last pass: scanned {}, reaped {} run(s) and {} tombstone(s), repaired {}",
                    line.scanned, line.deleted_runs, line.reaped_tombstones, line.repaired_runs
                )];
                if !line.acquired {
                    // The single most misleading state to render as a bare zero: nothing was
                    // scanned because another instance in this shared scope held the lock, NOT
                    // because there was nothing to do.
                    lines.push(
                        "- lock: another cyrup instance in this directory held the retention lock"
                            .to_string(),
                    );
                }
                if line.cancelled {
                    lines.push(
                        "- cancelled: the pass stopped at a checkpoint (the session was torn down)"
                            .to_string(),
                    );
                }
                lines.push(format!(
                    "- kept: {}",
                    format_skip_summary(&line.skipped).unwrap_or_else(|| "nothing".to_string())
                ));
                if line.errors > 0 {
                    lines.push(format!(
                        "- errors: {}{}",
                        line.errors,
                        line.first_error
                            .as_deref()
                            .map(|first| format!(" — first: {first}"))
                            .unwrap_or_default()
                    ));
                }
                lines.push(format!(
                    "- coverage: {} entr(ies) listed, {}",
                    line.raw_reads,
                    if line.source_exhausted.get("runs").copied().unwrap_or(false) {
                        "the whole async root was covered this pass"
                    } else {
                        "the batch budget was reached — more will be swept next pass"
                    }
                ));
                lines
            }
        }
    }

    /// The same finding as one [`DoctorCheck`], for [`DoctorRunner::run`]'s structured matrix.
    ///
    /// **Never `Fail`.** A diagnostic that cannot read its own diagnostic is not a broken
    /// installation, and neither is a scope where another instance happens to hold the lock; both
    /// are `Warn`. A fresh install is `Ok` — there is nothing for an operator to do about a pass
    /// that has not been due yet.
    #[must_use]
    pub fn check(&self, log_path: &Path) -> DoctorCheck {
        match self {
            Self::NeverRun => DoctorCheck::ok(
                CHECK_ASYNC_RETENTION,
                "async retention has not run in this scope yet",
            ),
            Self::Unreadable => DoctorCheck::warn(
                CHECK_ASYNC_RETENTION,
                "the async-retention maintenance log's last line does not parse",
                format!(
                    "inspect {} — a record written by a newer build, or a line truncated by a \
                     killed process",
                    log_path.display()
                ),
            ),
            Self::LastPass(line) if line.errors > 0 => DoctorCheck::warn(
                CHECK_ASYNC_RETENTION,
                format!(
                    "the last async-retention pass recorded {} error(s){}",
                    line.errors,
                    line.first_error
                        .as_deref()
                        .map(|first| format!(": {first}"))
                        .unwrap_or_default()
                ),
                format!("inspect {}", log_path.display()),
            ),
            Self::LastPass(line) if !line.acquired => DoctorCheck::warn(
                CHECK_ASYNC_RETENTION,
                "another cyrup instance held the async-retention lock, so the last pass did nothing",
                format!(
                    "expected while another instance is sweeping this directory; a lock that never \
                     clears is left at {}",
                    log_path
                        .parent()
                        .unwrap_or(log_path)
                        .join(crate::background::async_retention::LOCK_NAME)
                        .display()
                ),
            ),
            Self::LastPass(line) => DoctorCheck::ok(
                CHECK_ASYNC_RETENTION,
                format!(
                    "last pass scanned {}, reaped {} run(s) and {} tombstone(s); kept {}",
                    line.scanned,
                    line.deleted_runs,
                    line.reaped_tombstones,
                    format_skip_summary(&line.skipped).unwrap_or_else(|| "nothing".to_string())
                ),
            ),
        }
    }
}

/// `"12 recent, 3 non-terminal"` — every skip reason and its count, in the map's own (byte) order,
/// so the rendered line is deterministic. `None` for an empty tally.
fn format_skip_summary(skipped: &std::collections::BTreeMap<String, usize>) -> Option<String> {
    if skipped.is_empty() {
        return None;
    }
    Some(
        skipped
            .iter()
            .map(|(reason, count)| format!("{count} {reason}"))
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// Per-`AgentSource` tallies for one population (agents or chains), rendered as pi's
/// `"builtin B, package P, user U, project J"` breakdown (pi `formatSourceCounts`,
/// doctor.ts:84-86).
#[derive(Clone, Copy, Debug, Default)]
struct SourceCounts {
    builtin: usize,
    package: usize,
    user: usize,
    project: usize,
}

impl SourceCounts {
    fn record(&mut self, source: AgentSource) {
        match source {
            AgentSource::Builtin => self.builtin += 1,
            AgentSource::Package => self.package += 1,
            AgentSource::User => self.user += 1,
            AgentSource::Project => self.project += 1,
            // SUBA-084: pi's `formatSourceCounts` (doctor.ts:89-91 @v0.64.0) still renders only
            // the four on-disk tiers and its `total` (`:148`) sums only those, so a runtime agent
            // is neither counted nor listed here.
            AgentSource::Runtime => {}
        }
    }

    fn total(self) -> usize {
        self.builtin + self.package + self.user + self.project
    }

    /// pi `formatSourceCounts`: `"builtin {b}, package {p}, user {u}, project {j}"`.
    fn breakdown(self) -> String {
        format!(
            "builtin {}, package {}, user {}, project {}",
            self.builtin, self.package, self.user, self.project
        )
    }
}

/// pi `formatExistingDirectory` (doctor.ts:72-82): render one `Filesystem`-block line reporting
/// whether `dir_path` exists, is a directory, and (implicitly) is usable. cyrup reports existence +
/// directory-ness rather than performing pi's `access(2)` R/W bit probe — this crate forbids the
/// unsafe syscalls that check would need, and a doctor *report* is deliberately read-only (the
/// mutating write-probe that proves real writability lives in [`DoctorRunner`]'s
/// `temp-dir-writable` check, not in this inventory line).
fn format_existing_directory(label: &str, dir_path: &Path) -> String {
    match std::fs::metadata(dir_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            format!("- {label}: missing ({})", dir_path.display())
        }
        Err(err) => format!("- {label}: failed ({}) — {err}", dir_path.display()),
        Ok(meta) if !meta.is_dir() => {
            format!(
                "- {label}: failed ({}) — not a directory",
                dir_path.display()
            )
        }
        Ok(_) => format!("- {label}: ok ({})", dir_path.display()),
    }
}

/// The `Discovery` block (pi `formatDiscovery`, doctor.ts:130-153): per-source agent + chain counts
/// plus a skills inventory. Full skill discovery (pi `discoverAvailableSkills`) is a separate,
/// not-yet-implemented subsystem (Tier 5, C4) in this crate, so the skills line reports the distinct
/// skill *pointers* declared across discovered agents (real data available today) and names the
/// deferral, rather than fabricating a source-tiered available-skills inventory that no code
/// produces yet.
///
/// A discovery failure (`Err`) renders pi's `lineFromCheck` failure shape instead — `- agents/chains:
/// failed — <err>` and `- skills: failed — <err>` — never the fabricated `total 0` success a silent
/// `unwrap_or_default()` would otherwise produce (doctor.ts:65-71,131-153 @v0.43.0). Since this crate derives
/// its skills line from the SAME discovery pass (no separate `discoverAvailableSkills` call exists
/// yet), a discovery error necessarily fails both lines, not just the agents/chains one.
fn format_discovery(discovered: Result<&AgentDiscoveryResult, &str>) -> Vec<String> {
    let discovered = match discovered {
        Ok(discovered) => discovered,
        Err(err) => {
            return vec![
                format!("- agents/chains: failed — {err}"),
                format!("- skills: failed — {err}"),
            ];
        }
    };

    let mut agent_counts = SourceCounts::default();
    for agent in &discovered.agents {
        agent_counts.record(agent.source);
    }
    let mut chain_counts = SourceCounts::default();
    for chain in &discovered.chains {
        chain_counts.record(chain.source);
    }

    let mut skill_pointers: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for agent in &discovered.agents {
        for skill in &agent.skills {
            skill_pointers.insert(skill.as_str());
        }
    }
    let skills_line = if skill_pointers.is_empty() {
        "- skills: total 0 (full skill discovery not implemented in this build — Tier 5)"
            .to_string()
    } else {
        format!(
            "- skills: total {} referenced by agents ({}) — full skill discovery not implemented \
             in this build (Tier 5)",
            skill_pointers.len(),
            skill_pointers.into_iter().collect::<Vec<_>>().join(", ")
        )
    };

    let mut lines = vec![format!(
        "- agents: total {} ({})",
        agent_counts.total(),
        agent_counts.breakdown()
    )];
    // SUBA-086 — pi `formatDiscovery` (`doctor.ts:146-150` @v0.64.0): one
    // `- invalid agent <name ?? filePath> (<source>): <error>` line per agent diagnostic,
    // directly under the counts line.
    lines.extend(discovered.agent_diagnostics.iter().map(|d| {
        format!(
            "- invalid agent {} ({}): {}",
            d.label(),
            doctor_source_label(d.source),
            d.error
        )
    }));
    lines.push(format!(
        "- chains: total {} ({})",
        chain_counts.total(),
        chain_counts.breakdown()
    ));
    lines.push(skills_line);
    lines
}

/// pi's `AgentSource` string as the doctor prints it (`doctor.ts:149` interpolates the raw
/// union member: `builtin` | `package` | `user` | `project` | `runtime`).
fn doctor_source_label(source: AgentSource) -> &'static str {
    match source {
        AgentSource::Builtin => "builtin",
        AgentSource::Package => "package",
        AgentSource::User => "user",
        AgentSource::Project => "project",
        AgentSource::Runtime => "runtime",
    }
}

/// Render the `Runtime` block's session lines (pi `formatSessionLines`, doctor.ts:118-128).
fn format_session_lines(input: &DoctorReportInput) -> Vec<String> {
    let session_file = input.current_session_file.as_deref();
    let mut lines = vec![
        format!("- configured session dir: {}", input.configured_session_dir),
        format!(
            "- current session file: {}",
            session_file.map_or_else(
                || "not available".to_string(),
                |path| path.display().to_string()
            )
        ),
        format!(
            "- current session dir: {}",
            session_file.and_then(Path::parent).map_or_else(
                || "not available".to_string(),
                |dir| dir.display().to_string()
            )
        ),
        format!(
            "- current session id: {}",
            input
                .current_session_id
                .clone()
                .unwrap_or_else(|| "not available".to_string())
        ),
    ];
    if let Some(error) = &input.session_error {
        lines.push(format!("- session manager: failed — {error}"));
    }
    lines
}

/// Build the `/subagents-doctor` inventory report (pi `buildDoctorReport`, doctor.ts:189-222):
/// a `Runtime` block (cwd, async support, session file/dir/id), a `Filesystem` block naming the
/// four scratch directories with each one's existence status, and a `Discovery` block with
/// per-source agent/chain counts plus a skills inventory.
#[must_use]
pub fn build_doctor_report(input: &DoctorReportInput) -> String {
    let mut lines = vec![
        "Subagents doctor report".to_string(),
        String::new(),
        "Runtime".to_string(),
        format!("- cwd: {}", input.cwd.display()),
        format!(
            "- async support: {}",
            if input.async_available {
                "available"
            } else {
                "unavailable"
            }
        ),
    ];
    lines.extend(format_session_lines(input));

    lines.push(String::new());
    lines.push("Filesystem".to_string());
    lines.push(format_existing_directory("temp root", &input.temp_root_dir));
    lines.push(format_existing_directory(
        "async runs",
        &input.async_runs_dir,
    ));
    lines.push(format_existing_directory("results", &input.results_dir));
    lines.push(format_existing_directory(
        "chain runs",
        &input.chain_runs_dir,
    ));

    lines.push(String::new());
    lines.push("Discovery".to_string());
    lines.extend(format_discovery(input.discovered));

    // CFG-067 / pi `buildDoctorReport`'s `"Run fan-out budget"` block (`extension/doctor.ts:257`
    // @v0.64.0). Upstream puts a `"Spawn budget"` block between Discovery and this one; that
    // section is not rendered here yet (the per-SESSION budget itself is ported —
    // `crate::exec::spawn_budget` — only its doctor surface is not), so this block follows
    // Discovery directly rather than being reordered.
    lines.push(String::new());
    lines.push("Run fan-out budget".to_string());
    lines.extend(input.run_fanout.lines());

    // SCOPE_9 — pi renders this block from `buildDoctorReport` immediately after the fan-out one
    // (`extension/doctor.ts` @v0.66.0). It is the operator-visible half of the per-session cap:
    // without it an operator hitting `Active async run capacity exhausted` has nowhere to read
    // what the cap is or why a slot is still held.
    lines.push(String::new());
    lines.push("Active async capacity".to_string());
    lines.extend(input.active_async_capacity.lines());

    // SCOPE_14 — the async-root reaper's only operator-visible surface. Without this block an
    // operator has no way at all to tell whether retention is running in this directory, whether it
    // is being blocked by another instance's lock, or why a root is still growing: the pass is
    // detached, holds no in-process state, and typically ran in a process that has since exited.
    lines.push(String::new());
    lines.push("Async retention".to_string());
    lines.extend(input.async_retention.lines());

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;
    use crate::exec::run_fanout_budget::{MaxSpawnsPerRunSource, RunFanoutDoctor};

    /// The `Run fan-out budget` block a process with no inherited ledger and no configured limit
    /// resolves to — stated as a literal so these reports never read the ambient environment.
    fn run_fanout_default() -> RunFanoutDoctor {
        RunFanoutDoctor::Configured {
            limit: 64,
            source: MaxSpawnsPerRunSource::Default,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------------------------

    fn write_agent(dir: &Path, file_name: &str, name: &str) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(
            dir.join(file_name),
            format!("---\nname: {name}\ndescription: d\n---\n\nBody.\n"),
        )
        .expect("write agent file");
    }

    fn write_agent_with_model(dir: &Path, file_name: &str, name: &str, model: &str) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(
            dir.join(file_name),
            format!("---\nname: {name}\ndescription: d\nmodel: {model}\n---\n\nBody.\n"),
        )
        .expect("write agent file");
    }

    fn empty_discovery_config() -> AgentDiscoveryConfig {
        AgentDiscoveryConfig::default()
    }

    // -----------------------------------------------------------------------------------------
    // CheckStatus / DoctorCheck / DoctorReport plumbing
    // -----------------------------------------------------------------------------------------

    #[test]
    fn check_status_is_actionable_excludes_only_ok() {
        assert!(!CheckStatus::Ok.is_actionable());
        assert!(CheckStatus::Warn.is_actionable());
        assert!(CheckStatus::Fail.is_actionable());
    }

    #[test]
    fn doctor_check_ok_has_no_remedy() {
        let check = DoctorCheck::ok("x", "detail");
        assert_eq!(check.status, CheckStatus::Ok);
        assert!(check.remedy.is_none());
    }

    #[test]
    fn doctor_check_warn_and_fail_always_carry_a_remedy() {
        let warn = DoctorCheck::warn("x", "detail", "remedy");
        assert_eq!(warn.status, CheckStatus::Warn);
        assert_eq!(warn.remedy.as_deref(), Some("remedy"));

        let fail = DoctorCheck::fail("x", "detail", "remedy");
        assert_eq!(fail.status, CheckStatus::Fail);
        assert_eq!(fail.remedy.as_deref(), Some("remedy"));
    }

    #[test]
    fn doctor_report_all_ok_true_only_when_every_check_is_ok() {
        let report = DoctorReport {
            checks: vec![DoctorCheck::ok("a", "d"), DoctorCheck::ok("b", "d")],
        };
        assert!(report.all_ok());

        let report_with_warn = DoctorReport {
            checks: vec![DoctorCheck::ok("a", "d"), DoctorCheck::warn("b", "d", "r")],
        };
        assert!(!report_with_warn.all_ok());
    }

    #[test]
    fn doctor_report_actionable_returns_exactly_the_warn_and_fail_subset() {
        let report = DoctorReport {
            checks: vec![
                DoctorCheck::ok("ok-check", "d"),
                DoctorCheck::warn("warn-check", "d", "r"),
                DoctorCheck::fail("fail-check", "d", "r"),
            ],
        };
        let actionable_names: Vec<&str> = report
            .actionable()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(actionable_names, vec!["warn-check", "fail-check"]);
    }

    #[test]
    fn doctor_report_find_locates_by_stable_name() {
        let report = DoctorReport {
            checks: vec![DoctorCheck::ok(CHECK_BINARY_RESOLUTION, "d")],
        };
        assert!(report.find(CHECK_BINARY_RESOLUTION).is_some());
        assert!(report.find("nonexistent-check").is_none());
    }

    #[test]
    fn check_status_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&CheckStatus::Ok).unwrap(), "\"ok\"");
        assert_eq!(
            serde_json::to_string(&CheckStatus::Warn).unwrap(),
            "\"warn\""
        );
        assert_eq!(
            serde_json::to_string(&CheckStatus::Fail).unwrap(),
            "\"fail\""
        );
    }

    #[test]
    fn doctor_report_round_trips_through_json() {
        let report = DoctorReport {
            checks: vec![
                DoctorCheck::ok("a", "d"),
                DoctorCheck::warn("b", "d", "r"),
                DoctorCheck::fail("c", "d", "r"),
            ],
        };
        let json = serde_json::to_string(&report).expect("serializes");
        let back: DoctorReport = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back, report);
    }

    // -----------------------------------------------------------------------------------------
    // (a) check_binary_resolution
    // -----------------------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn binary_resolution_fails_when_resolved_absolute_path_does_not_exist() {
        let resolved = SpawnCommand {
            binary: std::env::temp_dir().join("definitely/does/not/exist/cyrup-fake"),
            base_args: Vec::new(),
        };
        let check = check_binary_resolution_for(&resolved).await;
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(check.remedy.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn binary_resolution_ok_when_probe_succeeds() {
        // `true` (a real, universally present executable) exits 0 with no args — stands in for a
        // `--version`-supporting binary succeeding, since this test does not depend on a real
        // `cyrup` binary being built.
        let true_path = std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(format!("true{}", std::env::consts::EXE_SUFFIX)))
                    .find(|candidate| candidate.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("/usr/bin/true"));

        // `true --version` still exits 0 (GNU coreutils' `true` ignores all arguments and always
        // exits 0), so this exercises the Ok path faithfully.
        let resolved = SpawnCommand {
            binary: true_path,
            base_args: Vec::new(),
        };
        let check = check_binary_resolution_for(&resolved).await;
        assert_eq!(check.status, CheckStatus::Ok);
        assert!(check.remedy.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn binary_resolution_warns_when_probe_exits_non_zero() {
        let false_path = std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(format!("false{}", std::env::consts::EXE_SUFFIX)))
                    .find(|candidate| candidate.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("/usr/bin/false"));

        let resolved = SpawnCommand {
            binary: false_path,
            base_args: Vec::new(),
        };
        let check = check_binary_resolution_for(&resolved).await;
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.remedy.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn binary_resolution_warns_when_spawn_itself_fails() {
        // A relative, non-PATH-resolvable, nonexistent name: `is_absolute()` is false so the
        // up-front existence check is skipped, and the actual spawn attempt fails.
        let resolved = SpawnCommand {
            binary: PathBuf::from("cyrup-doctor-test-nonexistent-relative-binary"),
            base_args: Vec::new(),
        };
        let check = check_binary_resolution_for(&resolved).await;
        assert_eq!(check.status, CheckStatus::Warn);
    }

    // -----------------------------------------------------------------------------------------
    // (b) check_temp_dir_writable — including the deliberately-misconfigured (read-only) case
    // -----------------------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn temp_dir_writable_ok_for_a_normal_writable_directory() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let check = check_temp_dir_writable(dir.path()).await;
        assert_eq!(check.status, CheckStatus::Ok);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn temp_dir_writable_creates_a_missing_directory_and_reports_ok() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let nested = dir.path().join("nested").join("async-root");
        assert!(!nested.exists());
        let check = check_temp_dir_writable(&nested).await;
        assert_eq!(check.status, CheckStatus::Ok);
        assert!(nested.is_dir());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg(unix)]
    async fn temp_dir_writable_fails_for_a_real_read_only_directory() {
        // Real chmod against a real directory (this crate's own no-mocking convention) — R-SA-131
        // /A-SA-16's "unwritable temp root via chmod" fixture.
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("real tempdir");
        let ro_dir = dir.path().join("read-only-async-root");
        std::fs::create_dir_all(&ro_dir).expect("mkdir");
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500))
            .expect("chmod read-only");

        let check = check_temp_dir_writable(&ro_dir).await;

        // Restore write permission so the tempdir guard can clean up on drop, regardless of the
        // assertion outcome below.
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700))
            .expect("restore permissions for cleanup");

        // Root (common in some CI/container environments) bypasses the read-only bit entirely, so
        // this assertion is skipped rather than spuriously failing when running as uid 0.
        if !running_as_root() {
            assert_eq!(
                check.status,
                CheckStatus::Fail,
                "a real chmod'd-read-only directory must report Fail: {check:?}"
            );
            assert!(check.remedy.is_some());
        }
    }

    /// (b)'s uid-INDEPENDENT fixture: a temp-scope root whose path is already a regular FILE
    /// cannot be created as a directory by any uid, so this `Fail` is asserted unconditionally.
    ///
    /// It exists because the chmod fixture above asserts NOTHING when the suite runs as uid 0 —
    /// which containers and CI commonly do — leaving check (b)'s failure arm entirely uncovered in
    /// exactly the environments this crate is usually tested in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn temp_dir_writable_fails_when_the_root_path_is_not_a_directory() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let occupied = dir.path().join("async-root");
        std::fs::write(&occupied, b"a regular file sitting where the root must go")
            .expect("write file");

        let check = check_temp_dir_writable(&occupied).await;
        assert_eq!(
            check.status,
            CheckStatus::Fail,
            "a root that cannot be created must report Fail for every uid: {check:?}"
        );
        assert!(check.remedy.is_some());
    }

    // -----------------------------------------------------------------------------------------
    // SCOPE_14 — the async-retention block: the reaper's only operator-visible surface.
    // -----------------------------------------------------------------------------------------

    /// Write a real maintenance line through the real writer, so these tests prove the
    /// writer/reader pair and not a hand-built struct the writer never produces.
    async fn write_last_pass(
        async_root: &Path,
        mutate: impl FnOnce(&mut crate::background::async_retention::AsyncRetentionResult),
    ) {
        let mut result = crate::background::async_retention::AsyncRetentionResult {
            acquired: true,
            scanned: 12,
            deleted_runs: 2,
            reaped_tombstones: 1,
            repaired_runs: 1,
            raw_reads: 14,
            ..Default::default()
        };
        result.source_exhausted.insert("runs".to_string(), true);
        crate::background::async_retention::increment(&mut result.skipped, "recent");
        mutate(&mut result);
        crate::background::async_retention::append_maintenance_log(
            &crate::background::async_retention::maintenance_root(async_root),
            &result,
            1_700_000_000_000,
            &["run:a".to_string()],
        )
        .await
        .expect("append the maintenance line");
    }

    #[tokio::test]
    async fn the_async_retention_check_reports_the_last_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_last_pass(dir.path(), |_| {}).await;

        let check = check_async_retention(dir.path()).await;
        assert_eq!(check.status, CheckStatus::Ok);
        assert_eq!(check.name, CHECK_ASYNC_RETENTION);
        assert!(check.detail.contains("scanned 12"), "{}", check.detail);
        assert!(check.detail.contains("2 run(s)"), "{}", check.detail);
        assert!(check.detail.contains("1 recent"), "{}", check.detail);
        assert!(check.remedy.is_none());
    }

    #[tokio::test]
    async fn the_async_retention_check_warns_on_a_pass_that_recorded_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_last_pass(dir.path(), |result| {
            result.errored_candidates = 1;
            result
                .errors
                .push("permission denied (os error 13)".to_string());
        })
        .await;

        let check = check_async_retention(dir.path()).await;
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            check.detail.contains("permission denied"),
            "{}",
            check.detail
        );
        let remedy = check.remedy.expect("a Warn always carries a remedy");
        assert!(
            remedy.contains(crate::background::async_retention::MAINTENANCE_LOG_NAME),
            "the remedy must name the log an operator has to open: {remedy}"
        );
    }

    #[tokio::test]
    async fn the_async_retention_check_warns_when_another_instance_held_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_last_pass(dir.path(), |result| {
            result.acquired = false;
            result.scanned = 0;
            result.deleted_runs = 0;
            result.reaped_tombstones = 0;
            result.repaired_runs = 0;
            result.skipped.clear();
            crate::background::async_retention::increment(&mut result.skipped, "lock-busy");
        })
        .await;

        let check = check_async_retention(dir.path()).await;
        assert_eq!(
            check.status,
            CheckStatus::Warn,
            "a pass that did nothing because another instance was sweeping must not read as a \
             healthy zero"
        );
        let remedy = check.remedy.expect("a Warn always carries a remedy");
        assert!(
            remedy.contains(crate::background::async_retention::LOCK_NAME),
            "{remedy}"
        );
    }

    #[tokio::test]
    async fn a_missing_maintenance_log_is_ok_not_warn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let check = check_async_retention(dir.path()).await;
        assert_eq!(
            check.status,
            CheckStatus::Ok,
            "a fresh install, or a session younger than the 60 s schedule delay, is not actionable"
        );
        assert!(check.remedy.is_none());
    }

    #[tokio::test]
    async fn an_unparseable_maintenance_line_warns_and_never_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let maintenance_root = crate::background::async_retention::maintenance_root(dir.path());
        tokio::fs::create_dir_all(&maintenance_root)
            .await
            .expect("mkdir");
        tokio::fs::write(
            crate::background::async_retention::maintenance_log_path(&maintenance_root),
            b"{not json\n".as_slice(),
        )
        .await
        .expect("write");

        let check = check_async_retention(dir.path()).await;
        assert_eq!(
            check.status,
            CheckStatus::Warn,
            "a diagnostic that cannot read its own diagnostic is not a broken installation"
        );
    }

    #[tokio::test]
    async fn the_doctor_report_order_is_unchanged_and_the_new_check_is_appended() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = DoctorRunner {
            async_root: dir.path().join("async"),
            config_json_path: dir.path().join("config.json"),
            discovery_config: empty_discovery_config(),
            provider_catalog_path: None,
        };

        let report = runner.run().await;
        let names: Vec<&str> = report.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                CHECK_BINARY_RESOLUTION,
                CHECK_TEMP_DIR_WRITABLE,
                CHECK_CONFIG_JSON,
                CHECK_AGENT_DISCOVERY,
                CHECK_CHAIN_DISCOVERY,
                CHECK_PROVIDER_CATALOG_FRESHNESS,
                CHECK_MODEL_SCOPE,
                CHECK_ASYNC_RETENTION,
            ],
            "indices 0..6 keep their meaning; the new check is APPENDED at index 7"
        );
        assert!(report.find(CHECK_ASYNC_RETENTION).is_some());
    }

    #[tokio::test]
    async fn the_inventory_report_renders_what_the_last_pass_did() {
        // The user-facing half: `/subagents-doctor` renders an INVENTORY, and without this block an
        // operator has no way to tell whether retention is running in this directory at all.
        let dir = tempfile::tempdir().expect("tempdir");
        write_last_pass(dir.path(), |_| {}).await;
        let retention = AsyncRetentionDoctor::resolve(
            &crate::background::async_retention::maintenance_root(dir.path()),
        )
        .await;

        let discovered = AgentDiscoveryResult::default();
        let report = build_doctor_report(&DoctorReportInput {
            cwd: Path::new("/tmp/project"),
            async_available: true,
            configured_session_dir: "not configured".to_string(),
            current_session_file: None,
            current_session_id: None,
            session_error: None,
            temp_root_dir: dir.path().to_path_buf(),
            async_runs_dir: dir.path().to_path_buf(),
            results_dir: dir.path().to_path_buf(),
            chain_runs_dir: dir.path().to_path_buf(),
            discovered: Ok(&discovered),
            run_fanout: run_fanout_default(),
            active_async_capacity: ActiveAsyncCapacityDoctor::default(),
            async_retention: retention,
        });

        assert!(report.contains("Async retention"), "{report}");
        assert!(report.contains("scanned 12"), "{report}");
        assert!(
            report.contains("reaped 2 run(s) and 1 tombstone(s)"),
            "{report}"
        );
        assert!(report.contains("- kept: 1 recent"), "{report}");
        assert!(
            report.contains("the whole async root was covered this pass"),
            "{report}"
        );
    }

    /// The capacity block's `release:` line is what an operator reads to know WHY a slot has not
    /// come back. It must name upstream's proof first (`doctor.ts:198`) — because that is the rung
    /// `runner_release_verdict` consults first — and cyrup's pid fallback second, because a runner
    /// killed before it could finalize writes no proof and only the pid rung can speak for it.
    ///
    /// Pinned because it is a SENTENCE, not a computation: nothing else would notice it drifting
    /// away from the ladder it describes, and an operator acting on a stale one looks for a proof
    /// that is never coming.
    #[test]
    fn the_capacity_block_states_the_proof_rung_before_the_pid_fallback() {
        let doctor = ActiveAsyncCapacityDoctor {
            snapshot: crate::background::active_async_capacity::ActiveAsyncCapacitySnapshot {
                used: 1,
                limit: 0,
            },
        };
        let lines = doctor.lines();
        assert_eq!(lines[0], "- usage: 1/unlimited used");
        let release = &lines[2];
        let proof = release
            .find("matching observed process-terminal proof")
            .expect(release);
        let pid = release.find("confirmed-gone runner pid").expect(release);
        assert!(
            proof < pid,
            "the proof is the FIRST rung and the sentence must say so: {release}"
        );
        assert!(
            release.contains("false keeps unknown-proof slots"),
            "{release}"
        );
    }

    #[test]
    fn a_scope_that_has_never_swept_says_so_and_still_states_the_policy() {
        let lines = AsyncRetentionDoctor::NeverRun.lines();
        assert!(lines[0].contains("never"), "{lines:?}");
        assert!(
            lines[1].contains("30 days") && lines[1].contains("100 candidates"),
            "an operator who has never seen a pass still needs to know what one would do: {lines:?}"
        );
    }

    #[test]
    fn the_rendered_skip_summary_is_deterministic() {
        let mut skipped = std::collections::BTreeMap::new();
        skipped.insert("recent".to_string(), 3);
        skipped.insert("non-terminal".to_string(), 1);
        assert_eq!(
            format_skip_summary(&skipped).as_deref(),
            Some("1 non-terminal, 3 recent")
        );
        assert_eq!(
            format_skip_summary(&std::collections::BTreeMap::new()),
            None
        );
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        // `libc::geteuid` would need `unsafe`, which this crate forbids; shelling out to `id -u`
        // is the same "spawn a real process, trust its real output" convention this crate already
        // uses elsewhere, applied to a one-off test-only environment probe.
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim() == "0")
            .unwrap_or(false)
    }

    // -----------------------------------------------------------------------------------------
    // (c) check_config_json — including the deliberately-misconfigured (missing) case
    // -----------------------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn config_json_warns_when_file_is_missing() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let missing = dir.path().join("does-not-exist").join("config.json");
        let check = check_config_json(&missing).await;
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.remedy.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn config_json_ok_when_valid() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let path = dir.path().join("config.json");
        let cfg = SubagentExtensionConfig::default();
        tokio::fs::write(&path, serde_json::to_vec(&cfg).unwrap())
            .await
            .expect("write config.json");

        let check = check_config_json(&path).await;
        assert_eq!(check.status, CheckStatus::Ok);
        assert!(check.remedy.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn config_json_fails_when_present_but_malformed() {
        let dir = tempfile::tempdir().expect("real tempdir");
        let path = dir.path().join("config.json");
        tokio::fs::write(&path, b"{ this is not valid json")
            .await
            .expect("write malformed config.json");

        let check = check_config_json(&path).await;
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(check.remedy.is_some());
    }

    // -----------------------------------------------------------------------------------------
    // (d)/(e) run_discovery_checks
    // -----------------------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_checks_warn_zero_agents_but_ok_zero_chains() {
        let cfg = empty_discovery_config();
        let (agents, chains, _scope) = run_discovery_checks(&cfg).await;
        assert_eq!(agents.status, CheckStatus::Warn, "{agents:?}");
        assert!(agents.detail.contains('0'));
        assert_eq!(
            chains.status,
            CheckStatus::Ok,
            "zero chains is normal, not actionable: {chains:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_checks_ok_when_agents_present() {
        let dir = tempfile::tempdir().expect("real tempdir");
        write_agent(dir.path(), "scout.md", "scout");
        write_agent(dir.path(), "worker.md", "worker");

        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().to_path_buf()],
            ..AgentDiscoveryConfig::default()
        };

        let (agents, chains, _scope) = run_discovery_checks(&cfg).await;
        assert_eq!(agents.status, CheckStatus::Ok);
        assert!(agents.detail.contains('2'));
        assert_eq!(chains.status, CheckStatus::Ok);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_checks_report_chain_count() {
        let dir = tempfile::tempdir().expect("real tempdir");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.path().join("release.chain.json"),
            "{\"name\":\"release\",\"description\":\"d\",\"chain\":[]}",
        )
        .expect("write chain file");

        let cfg = AgentDiscoveryConfig {
            project_chain_dirs: vec![dir.path().to_path_buf()],
            ..AgentDiscoveryConfig::default()
        };

        let (_agents, chains, _scope) = run_discovery_checks(&cfg).await;
        assert_eq!(chains.status, CheckStatus::Ok);
        assert!(chains.detail.contains('1'));
    }

    #[test]
    fn malformed_settings_json_is_rejected_upstream_of_agent_discovery_config() {
        // `run_discovery_checks` maps a `discover_agents_all` `Err` to `Fail` on BOTH (d) and (e)
        // (see its own doc comment) — but `discovery::merge::discover_and_merge` (the sole `Err`
        // source `discover_agents_all` can propagate, per R-SA-009) never actually returns `Err`
        // for any state reachable through an already-typed `AgentDiscoveryConfig.settings:
        // SubagentSettings`, because `SubagentSettings` has no invalid state representable once
        // constructed (its `overrides: BTreeMap<String, AgentOverrideConfig>` and other fields are
        // already-validated typed values, not raw JSON). R-SA-009's actual malformed-settings
        // MUST-abort behavior lives one layer up, at the raw-JSON parse boundary
        // (`discovery::parse_subagent_settings`) — a caller assembling an `AgentDiscoveryConfig`
        // is contractually required to have already called that fallible parse first (see
        // `AgentDiscoveryConfig::settings`'s own doc: "a malformed value here is the caller's
        // problem to have already surfaced"). This test verifies that upstream boundary directly
        // (already covered exhaustively by `discovery/mod.rs`'s own
        // `parse_subagent_settings_malformed_shape_is_an_error` test; restated here only to
        // document — not silently assume — why `run_discovery_checks`'s Fail-mapping arm below has
        // no reachable unit-test fixture of its own under this crate's current type contracts).
        let raw = serde_json::json!({ "agentOverrides": "not-an-object" });
        let result = discovery::parse_subagent_settings(Some(&raw));
        assert!(
            matches!(
                result,
                Err(crate::error::SubagentError::MalformedSettings(_))
            ),
            "a caller MUST reject malformed subagents settings before ever constructing an \
             AgentDiscoveryConfig from them (R-SA-009) — this is the actual abort point, not \
             run_discovery_checks itself"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_checks_never_fail_on_the_ordinary_empty_config_path() {
        // Baseline sanity: the ordinary empty-config path used elsewhere in this file must not be
        // confused with a failure — zero agents is Warn, never Fail; zero chains is Ok.
        let cfg = empty_discovery_config();
        let (agents, chains, _scope) = run_discovery_checks(&cfg).await;
        assert_ne!(agents.status, CheckStatus::Fail);
        assert_ne!(chains.status, CheckStatus::Fail);
    }

    // -----------------------------------------------------------------------------------------
    // (f) check_provider_catalog_freshness
    // -----------------------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_freshness_ok_when_no_agent_configures_a_model_override() {
        let dir = tempfile::tempdir().expect("real tempdir");
        write_agent(dir.path(), "plain.md", "plain-agent"); // no `model:` field

        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().to_path_buf()],
            ..AgentDiscoveryConfig::default()
        };

        let check = check_provider_catalog_freshness(None, &cfg).await;
        assert_eq!(check.status, CheckStatus::Ok);
        assert!(check.remedy.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_freshness_warns_when_overrides_exist_but_no_catalog_path_configured() {
        let dir = tempfile::tempdir().expect("real tempdir");
        write_agent_with_model(
            dir.path(),
            "opus.md",
            "opus-agent",
            "anthropic/claude-opus-4",
        );

        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().to_path_buf()],
            ..AgentDiscoveryConfig::default()
        };

        let check = check_provider_catalog_freshness(None, &cfg).await;
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.remedy.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_freshness_warns_when_configured_path_does_not_exist() {
        let dir = tempfile::tempdir().expect("real tempdir");
        write_agent_with_model(
            dir.path(),
            "opus.md",
            "opus-agent",
            "anthropic/claude-opus-4",
        );
        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().to_path_buf()],
            ..AgentDiscoveryConfig::default()
        };

        let missing_catalog = dir.path().join("catalog.json");
        let check = check_provider_catalog_freshness(Some(&missing_catalog), &cfg).await;
        assert_eq!(check.status, CheckStatus::Warn);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_freshness_ok_when_catalog_file_is_fresh() {
        let dir = tempfile::tempdir().expect("real tempdir");
        write_agent_with_model(
            dir.path(),
            "opus.md",
            "opus-agent",
            "anthropic/claude-opus-4",
        );
        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().to_path_buf()],
            ..AgentDiscoveryConfig::default()
        };

        let catalog_path = dir.path().join("catalog.json");
        tokio::fs::write(&catalog_path, b"{}")
            .await
            .expect("write fresh catalog file");

        let check = check_provider_catalog_freshness(Some(&catalog_path), &cfg).await;
        assert_eq!(check.status, CheckStatus::Ok, "{check:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_freshness_warns_when_catalog_file_is_stale() {
        let dir = tempfile::tempdir().expect("real tempdir");
        write_agent_with_model(
            dir.path(),
            "opus.md",
            "opus-agent",
            "anthropic/claude-opus-4",
        );
        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().to_path_buf()],
            ..AgentDiscoveryConfig::default()
        };

        let catalog_path = dir.path().join("catalog.json");
        tokio::fs::write(&catalog_path, b"{}")
            .await
            .expect("write catalog file");

        // Backdate the file's mtime well past the staleness threshold using `filetime`-free plain
        // std: `std::fs::File::set_modified` is stable and portable, no extra dependency needed.
        let stale_time =
            std::time::SystemTime::now() - (CATALOG_STALE_THRESHOLD + Duration::from_secs(3600));
        let file = std::fs::File::options()
            .write(true)
            .open(&catalog_path)
            .expect("reopen catalog file");
        file.set_modified(stale_time).expect("backdate mtime");
        drop(file);

        let check = check_provider_catalog_freshness(Some(&catalog_path), &cfg).await;
        assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
        assert!(check.remedy.is_some());
    }

    // -----------------------------------------------------------------------------------------
    // humanize_duration
    // -----------------------------------------------------------------------------------------

    #[test]
    fn humanize_duration_renders_days_hours_minutes_seconds_by_magnitude() {
        assert_eq!(humanize_duration(Duration::from_secs(30)), "30s");
        assert_eq!(humanize_duration(Duration::from_secs(90)), "1m");
        assert_eq!(humanize_duration(Duration::from_secs(3661)), "1h 1m");
        assert_eq!(humanize_duration(Duration::from_secs(90_000)), "1d 1h");
    }

    // -----------------------------------------------------------------------------------------
    // A-SA-16 (end-to-end): DoctorRunner::run against a deliberately misconfigured environment
    // reports Warn/Fail for EXACTLY the expected subset, Ok for the rest.
    // -----------------------------------------------------------------------------------------

    /// SUBA-035 — the active `subagents.modelScope` policy must be visible in the doctor report.
    ///
    /// THE USER ACTION: an operator's `model:` override "did not apply" and they run
    /// `/subagents-doctor` — the one place designed to answer that. Before the fix the file had
    /// ZERO references to the scope (`rg 'model_scope|modelScope' doctor.rs` across all 1803 lines
    /// returned nothing), so the report was silent about the policy filtering their choice.
    /// Compounds with SUBA-050: once `strict` exists, an unsurfaced policy turns an unexplained
    /// warning into an unexplained hard failure.
    #[test]
    fn the_doctor_report_surfaces_the_active_model_scope_policy() {
        use crate::exec::model_scope::ModelScopeConfig;

        let none = model_scope_check(None);
        assert_eq!(none.name, CHECK_MODEL_SCOPE);
        assert_eq!(none.status, CheckStatus::Ok);
        assert!(
            none.detail
                .contains("no subagents.modelScope policy configured"),
            "{}",
            none.detail
        );

        let armed = model_scope_check(Some(&ModelScopeConfig {
            enforce: Some(true),
            strict: None,
            allow: Some(vec!["anthropic/*".to_string()]),
            agents: None,
        }));
        assert_eq!(armed.status, CheckStatus::Ok);
        assert!(armed.detail.contains("anthropic/*"), "{}", armed.detail);
        assert!(armed.detail.contains("non-strict"), "{}", armed.detail);
        assert!(armed.detail.contains("only warns"), "{}", armed.detail);

        let strict = model_scope_check(Some(&ModelScopeConfig {
            enforce: Some(true),
            strict: Some(true),
            allow: Some(vec!["anthropic/*".to_string()]),
            agents: None,
        }));
        assert!(strict.detail.contains("strict"), "{}", strict.detail);
        assert!(
            strict.detail.contains("is also an error"),
            "{}",
            strict.detail
        );

        // Present but not enforcing: reported, and reported as inert.
        let inert = model_scope_check(Some(&ModelScopeConfig {
            enforce: None,
            strict: None,
            allow: Some(vec!["anthropic/*".to_string()]),
            agents: None,
        }));
        assert_eq!(inert.status, CheckStatus::Ok);
        assert!(inert.detail.contains("not enforcing"), "{}", inert.detail);

        // The one genuinely broken shape — armed with nothing to enforce — is the only Warn.
        let broken = model_scope_check(Some(&ModelScopeConfig {
            enforce: Some(true),
            strict: None,
            allow: None,
            agents: None,
        }));
        assert_eq!(broken.status, CheckStatus::Warn);
        assert!(
            broken.detail.contains("enforces nothing"),
            "{}",
            broken.detail
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[cfg(unix)]
    async fn doctor_runner_reports_exactly_the_expected_warn_fail_subset_a_sa_16() {
        let dir = tempfile::tempdir().expect("real tempdir");

        // A healthy, discoverable agent (no model override) so (d) is Ok and (f) is Ok
        // ("nothing to check freshness against").
        write_agent(&dir.path().join("agents"), "scout.md", "scout");

        // Misconfiguration 1: config.json is simply absent (R-SA-131/A-SA-16's own fixture wording).
        let config_json_path = dir.path().join("config.json"); // never written

        // Misconfiguration 2: the async-root temp-scope directory cannot be used as a directory at
        // all — its path is already a regular FILE, which `create_dir_all` refuses for EVERY uid.
        //
        // The original fixture here was a chmod 0o500 directory, which root bypasses: under uid 0
        // — containers and CI commonly are — the whole strict-subset assertion below was skipped,
        // so this end-to-end test asserted nothing beyond the report's length in exactly the
        // environments it usually runs in. The chmod fixture is still exercised, for non-root, by
        // `temp_dir_writable_fails_for_a_real_read_only_directory`, and its uid-independent twin
        // by `temp_dir_writable_fails_when_the_root_path_is_not_a_directory`.
        let async_root = dir.path().join("occupied-async-root");
        std::fs::write(
            &async_root,
            b"a regular file sitting where the temp-scope root must go",
        )
        .expect("write the blocking file");

        let discovery_config = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().join("agents")],
            ..AgentDiscoveryConfig::default()
        };

        let runner = DoctorRunner {
            async_root: async_root.clone(),
            config_json_path,
            discovery_config,
            provider_catalog_path: None,
        };

        let report = runner.run().await;

        assert_eq!(
            report.checks.len(),
            8,
            "all six R-SA-131 checks plus SUBA-035's model-scope diagnostic and SCOPE_14's \
             async-retention check must always be present"
        );

        // `CHECK_BINARY_RESOLUTION` is excluded from this strict-subset assertion: under `cargo
        // test`, `std::env::current_exe()` (R-SA-045 tier 2) resolves to the TEST HARNESS binary
        // itself, not a real `cyrup` build, so its `--version` probe legitimately exits non-zero
        // in this ambient test environment — an artifact of running under `cargo test`, not a
        // misconfiguration this test deliberately introduced. Its exact Ok/Warn/Fail behavior
        // against a controlled `SpawnCommand` is exhaustively covered by the dedicated
        // `binary_resolution_*` unit tests above instead; here it is asserted only to be present
        // in the report (below), with whatever status the ambient environment happens to produce.
        let actionable_names: std::collections::BTreeSet<&str> = report
            .actionable()
            .iter()
            .map(|c| c.name.as_str())
            .filter(|&name| name != CHECK_BINARY_RESOLUTION)
            .collect();

        assert_eq!(
            actionable_names,
            std::collections::BTreeSet::from([CHECK_TEMP_DIR_WRITABLE, CHECK_CONFIG_JSON,]),
            "exactly the deliberately-misconfigured checks (temp-dir, config.json) must be \
             actionable; every other check (other than binary-resolution, excluded above for its \
             own documented reason) must report Ok. Full report: {report:#?}"
        );

        assert_eq!(
            report.find(CHECK_TEMP_DIR_WRITABLE).map(|c| c.status),
            Some(CheckStatus::Fail)
        );
        assert_eq!(
            report.find(CHECK_CONFIG_JSON).map(|c| c.status),
            Some(CheckStatus::Warn)
        );
        assert_eq!(
            report.find(CHECK_AGENT_DISCOVERY).map(|c| c.status),
            Some(CheckStatus::Ok)
        );
        assert_eq!(
            report.find(CHECK_CHAIN_DISCOVERY).map(|c| c.status),
            Some(CheckStatus::Ok)
        );
        assert_eq!(
            report
                .find(CHECK_PROVIDER_CATALOG_FRESHNESS)
                .map(|c| c.status),
            Some(CheckStatus::Ok)
        );
        // Binary resolution depends on the real ambient test environment's current_exe()/PATH
        // resolving to *something* that spawns; it is deliberately not part of THIS test's
        // misconfiguration and is asserted only to be present, not to any specific status, since
        // `cargo test`'s own current_exe() is the test binary itself, not a real `cyrup` — its
        // exact Ok/Warn outcome is exercised precisely by the dedicated
        // `binary_resolution_*` unit tests above instead.
        assert!(report.find(CHECK_BINARY_RESOLUTION).is_some());
    }

    // -----------------------------------------------------------------------------------------
    // build_doctor_report (pi `buildDoctorReport`, doctor.ts:189-222)
    // -----------------------------------------------------------------------------------------

    #[test]
    fn build_doctor_report_has_four_filesystem_dirs_and_per_source_counts() {
        let dir = tempfile::tempdir().expect("real tempdir");

        // Two project-scope agents + one project-scope chain, so the Discovery block reports a
        // per-source count of exactly 2 agents / 1 chain, all at project scope.
        write_agent(&dir.path().join("agents"), "scout.md", "scout");
        write_agent(&dir.path().join("agents"), "worker.md", "worker");
        std::fs::write(
            dir.path().join("agents").join("release.chain.json"),
            "{\"name\":\"release\",\"description\":\"d\",\"chain\":[]}",
        )
        .expect("write chain file");

        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().join("agents")],
            project_chain_dirs: vec![dir.path().join("agents")],
            ..AgentDiscoveryConfig::default()
        };
        let discovered = discovery::discover_agents_all(&cfg).expect("discovery succeeds");

        // Four real filesystem dirs: three exist, `results` is deliberately never created so the
        // report's `missing` status is exercised too.
        let temp_root = dir.path().join("temp-root");
        let async_runs = dir.path().join("async");
        let chain_runs = dir.path().join("chain-runs");
        let results = dir.path().join("results-never-created");
        for existing in [&temp_root, &async_runs, &chain_runs] {
            std::fs::create_dir_all(existing).expect("mkdir dir");
        }

        let session_file = dir.path().join("sessions").join("s.jsonl");
        let input = DoctorReportInput {
            cwd: dir.path(),
            async_available: true,
            configured_session_dir: "not configured".to_string(),
            current_session_file: Some(session_file.clone()),
            current_session_id: Some("sess-123".to_string()),
            session_error: None,
            temp_root_dir: temp_root.clone(),
            async_runs_dir: async_runs.clone(),
            results_dir: results.clone(),
            chain_runs_dir: chain_runs.clone(),
            discovered: Ok(&discovered),
            run_fanout: run_fanout_default(),
            active_async_capacity: ActiveAsyncCapacityDoctor::default(),
            async_retention: AsyncRetentionDoctor::NeverRun,
        };

        let report = build_doctor_report(&input);

        // CFG-067 — the `Run fan-out budget` block, pi `buildDoctorReport`'s own header
        // (`extension/doctor.ts:257` @v0.64.0), with its three lines plus cyrup's enforcement
        // disclosure.
        assert!(report.contains("\nRun fan-out budget\n"), "{report}");
        assert!(
            report.contains("\n- configured limit: 64 (default)\n"),
            "{report}"
        );
        assert!(
            report.contains("\n- usage: available after a run starts\n"),
            "{report}"
        );
        // The operator must not read a cap nothing applies as a cap that applies (batch-4 review).
        assert!(
            report.contains(
                "\n- enforcement: NOT WIRED — no run creates or claims against this budget yet, \
                 so the limit above is reported but not applied\n"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "- reset boundary: cumulative claims are never released; a new top-level run \
                 creates a new budget"
            ),
            "{report}"
        );

        // Header + the three mandated sections.
        assert!(report.starts_with("Subagents doctor report\n"), "{report}");
        assert!(report.contains("\nRuntime\n"), "{report}");
        assert!(report.contains("\nFilesystem\n"), "{report}");
        assert!(report.contains("\nDiscovery\n"), "{report}");

        // The four Filesystem directory lines, each labelled + path + status.
        assert!(
            report.contains(&format!("- temp root: ok ({})", temp_root.display())),
            "{report}"
        );
        assert!(
            report.contains(&format!("- async runs: ok ({})", async_runs.display())),
            "{report}"
        );
        assert!(
            report.contains(&format!("- results: missing ({})", results.display())),
            "a never-created dir must render `missing`: {report}"
        );
        assert!(
            report.contains(&format!("- chain runs: ok ({})", chain_runs.display())),
            "{report}"
        );

        // Per-source Discovery counts.
        assert!(
            report.contains("- agents: total 2 (builtin 0, package 0, user 0, project 2)"),
            "{report}"
        );
        assert!(
            report.contains("- chains: total 1 (builtin 0, package 0, user 0, project 1)"),
            "{report}"
        );
        assert!(report.contains("- skills: total 0"), "{report}");

        // Runtime/session block.
        assert!(report.contains("- async support: available"), "{report}");
        assert!(
            report.contains(&format!("- cwd: {}", dir.path().display())),
            "{report}"
        );
        assert!(
            report.contains("- current session id: sess-123"),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "- current session dir: {}",
                dir.path().join("sessions").display()
            )),
            "the current session dir must be the session file's parent: {report}"
        );
    }

    #[test]
    fn build_doctor_report_renders_session_error_and_unavailable_async() {
        let discovered = AgentDiscoveryResult::default();
        let input = DoctorReportInput {
            cwd: Path::new("/tmp/proj"),
            async_available: false,
            configured_session_dir: "not configured".to_string(),
            current_session_file: None,
            current_session_id: None,
            session_error: Some("boom".to_string()),
            temp_root_dir: PathBuf::from("/tmp/subagents/temp"),
            async_runs_dir: PathBuf::from("/tmp/subagents/async"),
            results_dir: PathBuf::from("/tmp/subagents/results"),
            chain_runs_dir: PathBuf::from("/tmp/subagents/chain-runs"),
            discovered: Ok(&discovered),
            run_fanout: run_fanout_default(),
            active_async_capacity: ActiveAsyncCapacityDoctor::default(),
            async_retention: AsyncRetentionDoctor::NeverRun,
        };

        let report = build_doctor_report(&input);
        assert!(report.contains("- async support: unavailable"), "{report}");
        assert!(
            report.contains("- current session file: not available"),
            "{report}"
        );
        assert!(
            report.contains("- current session id: not available"),
            "{report}"
        );
        assert!(
            report.contains("- session manager: failed — boom"),
            "{report}"
        );
        assert!(
            report.contains("- agents: total 0 (builtin 0, package 0, user 0, project 0)"),
            "{report}"
        );
    }

    /// Regression for the divergence where a discovery `Err` (e.g. R-SA-009's malformed-settings
    /// abort) was silently mapped to `AgentDiscoveryResult::default()`, rendering a healthy-looking
    /// `- agents: total 0 (builtin 0, package 0, user 0, project 0)` with no failure indication —
    /// exactly what pi's `lineFromCheck` wrapping prevents (doctor.ts:65-71,131-153 @v0.43.0: a discovery
    /// throw renders `- agents/chains: failed — <err>` instead). This test fails against the
    /// pre-fix behavior, which fed `Ok(&discovered)`/`.unwrap_or_default()` unconditionally and
    /// could never produce a "failed" Discovery line at all.
    #[test]
    fn build_doctor_report_renders_failed_discovery_line_on_error_not_a_fabricated_zero_count() {
        let input = DoctorReportInput {
            cwd: Path::new("/tmp/proj"),
            async_available: true,
            configured_session_dir: "not configured".to_string(),
            current_session_file: None,
            current_session_id: None,
            session_error: None,
            temp_root_dir: PathBuf::from("/tmp/subagents/temp"),
            async_runs_dir: PathBuf::from("/tmp/subagents/async"),
            results_dir: PathBuf::from("/tmp/subagents/results"),
            chain_runs_dir: PathBuf::from("/tmp/subagents/chain-runs"),
            discovered: Err("malformed subagents settings: agentOverrides must be an object"),
            run_fanout: run_fanout_default(),
            active_async_capacity: ActiveAsyncCapacityDoctor::default(),
            async_retention: AsyncRetentionDoctor::NeverRun,
        };

        let report = build_doctor_report(&input);
        assert!(
            report.contains(
                "- agents/chains: failed — malformed subagents settings: agentOverrides must be \
                 an object"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "- skills: failed — malformed subagents settings: agentOverrides must be an object"
            ),
            "{report}"
        );
        assert!(
            !report.contains("- agents: total"),
            "a discovery failure must never render a fabricated total-count success line: {report}"
        );
    }

    /// SUBA-086 — pi `formatDiscovery` (`doctor.ts:146-150` @v0.64.0) prints one
    /// `- invalid agent <name> (<source>): <error>` line per agent diagnostic under the counts.
    #[test]
    fn build_doctor_report_lists_each_invalid_agent_definition() {
        let dir = tempfile::tempdir().expect("real tempdir");
        write_agent(&dir.path().join("agents"), "scout.md", "scout");
        std::fs::write(
            dir.path().join("agents").join("worker.md"),
            "---\nname: worker\ndescription: d\ntimeoutMs: 30s\n---\n\nBody.\n",
        )
        .expect("write broken agent file");
        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![dir.path().join("agents")],
            ..AgentDiscoveryConfig::default()
        };
        let discovered = discovery::discover_agents_all(&cfg).expect("discovery succeeds");
        let temp_root = dir.path().join("temp-root");
        let async_runs = dir.path().join("async");
        let chain_runs = dir.path().join("chain-runs");
        let results = dir.path().join("results");
        for existing in [&temp_root, &async_runs, &chain_runs, &results] {
            std::fs::create_dir_all(existing).expect("mkdir dir");
        }
        let input = DoctorReportInput {
            cwd: dir.path(),
            async_available: true,
            configured_session_dir: "not configured".to_string(),
            current_session_file: None,
            current_session_id: None,
            session_error: None,
            temp_root_dir: temp_root,
            async_runs_dir: async_runs,
            results_dir: results,
            chain_runs_dir: chain_runs,
            discovered: Ok(&discovered),
            run_fanout: run_fanout_default(),
            active_async_capacity: ActiveAsyncCapacityDoctor::default(),
            async_retention: AsyncRetentionDoctor::NeverRun,
        };

        let report = build_doctor_report(&input);
        assert!(
            report.contains(
                "- agents: total 1 (builtin 0, package 0, user 0, project 1)\n- invalid agent worker (project): Agent 'worker' has invalid timeoutMs frontmatter; expected a positive integer.\n- chains: total 0"
            ),
            "{report}"
        );
    }
}
