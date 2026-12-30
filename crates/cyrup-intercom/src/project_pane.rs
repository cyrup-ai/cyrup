//! `HerdrErrorCode` / `HerdrResult` / `HerdrClient` / `ProjectPaneLaunch` — the launcher half of
//! `pi-intercom/project-agent.ts` (`v0.12.0`, `:10-186`, `:227-253`), with upstream's Herdr-specific
//! client generalized to a trait so the backend is one `impl`, not a dependency baked into the types.
//!
//! ICOM-042 §5 resolved to **A — Herdr**, so [`HerdrLauncher`] below is upstream's client ported
//! verbatim and every string it produces is byte-identical to `formatHerdrError`'s. The trait stays
//! because it is what keeps the vendor noun out of the *types*: a second backend is one more `impl`
//! and a different binding site, with no change to [`crate::tools::intercom`].
//!
//! **The transport underneath is `cyrup-herdr`, the workspace's one herdr client.** That crate owns
//! everything that is true of *herdr* — spawning the binary, the `HERDR_BIN` ladder, the last-JSON
//! -line scan, the error envelope outranking the exit code, the socket API the inspector verbs and
//! the status bridge speak. This file keeps everything that is true of *this port*: pi's five-code
//! `HerdrErrorCode` union, `normalizeCode`, the 0.7.5 raw-pane gate, the split/run/close
//! choreography, and every sentence `formatHerdrError` renders. So the provenance below is still
//! `pi-intercom`'s `project-agent.ts` — a different upstream from `cyrup-herdr`'s, which is herdr's
//! own source — and there is exactly one implementation of the herdr mechanics in this workspace
//! rather than a second one living here.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cyrup_core::CancelToken;
use cyrup_herdr::Unavailable;
use cyrup_herdr::cli::{CliError, CliOutput, HerdrCli, extract_pane_id, parse_herdr_version};
// `parseLastJson` runs inside `HerdrCli::run` now, so the port has no call of its own — but this
// file's test for it predates the move and must keep passing unmodified against the one
// implementation, which is what this import gives it through `use super::*`.
#[cfg(test)]
use cyrup_herdr::cli::parse_last_json;

use crate::identity::{ENV_CYRUP_BIN, ENV_HERDR_BIN, ENV_INTERCOM_CYRUP_BIN};

/// `DEFAULT_PROJECT_AGENT_TIMEOUT_MS` (`project-agent.ts:7`).
pub const DEFAULT_PROJECT_AGENT_TIMEOUT_MS: u64 = 20_000;
/// `DEFAULT_PROJECT_AGENT_POLL_MS` (`project-agent.ts:8`).
pub const DEFAULT_PROJECT_AGENT_POLL_MS: u64 = 250;

/// `{ timeoutMs: 3_000 }` on the `--version` probe (`project-agent.ts:155`).
const VERSION_PROBE_TIMEOUT_MS: u64 = 3_000;
/// `{ timeoutMs: 15_000 }` on `pane split` and `pane run` (`project-agent.ts:239`, `:246`).
const PANE_COMMAND_TIMEOUT_MS: u64 = 15_000;
/// `{ timeoutMs: 5_000 }` on the compensating `pane close` (`project-agent.ts:248`).
const PANE_CLOSE_TIMEOUT_MS: u64 = 5_000;

/// `HerdrErrorCode` (`project-agent.ts:10-16`), one variant per upstream member.
///
/// The names drop the vendor prefix; [`PaneErrorCode::as_str`] keeps upstream's **wire spelling**,
/// so a launcher named `Herdr` renders `formatHerdrError`'s string byte for byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneErrorCode {
    /// `HERDR_UNAVAILABLE` — the launcher binary is absent, not on PATH, or refused to start
    /// (`:79-82`, `:109-114`).
    Unavailable,
    /// `HERDR_UNSUPPORTED_VERSION` — present but too old to split a raw pane (`:150-152`, `:160`).
    UnsupportedVersion,
    /// `PANE_GONE` — the split reported success but named no pane (`:243`), or the launcher said
    /// `gone` (`:63`).
    PaneGone,
    /// `NOT_FOUND` — the launcher said `not_found` / `not-found` / `no_such_pane` (`:64`).
    NotFound,
    /// `TIMEOUT` — the command's own deadline elapsed, or the [`CancelToken`] fired (`:95-103`).
    Timeout,
    /// `VALIDATION_ERROR` — upstream's default (`:65`): an unparseable version (`:159`) or a
    /// non-zero exit carrying no error envelope (`:133-134`).
    ValidationError,
}

impl PaneErrorCode {
    /// Upstream's wire spelling. `HERDR_*` is preserved for the two launcher-identity codes because
    /// [`PaneLaunchError`]'s `Display` already names the backend, and changing the token would make
    /// a cyrup log unmatchable against an upstream one.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "HERDR_UNAVAILABLE",
            Self::UnsupportedVersion => "HERDR_UNSUPPORTED_VERSION",
            Self::PaneGone => "PANE_GONE",
            Self::NotFound => "NOT_FOUND",
            Self::Timeout => "TIMEOUT",
            Self::ValidationError => "VALIDATION_ERROR",
        }
    }
}

/// The `{ ok: false, error }` arm of `HerdrResult<T>` (`project-agent.ts:18-20`). The `ok: true` arm
/// is Rust's `Ok`, so the union is a `Result` and no envelope type is needed.
#[derive(Clone, Debug)]
pub struct PaneLaunchError {
    /// The backend that produced it — `"Herdr"`, … Renders in [`std::fmt::Display`].
    pub backend: &'static str,
    /// `error.code`.
    pub code: PaneErrorCode,
    /// `error.message`.
    pub message: String,
}

/// `formatHerdrError` (`project-agent.ts:141-143`):
/// `` `Herdr project pane error (${code}): ${message}` ``. With `backend == "Herdr"` this is byte
/// identical to upstream.
impl std::fmt::Display for PaneLaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} project pane error ({}): {}",
            self.backend,
            self.code.as_str(),
            self.message
        )
    }
}

/// `normalizeCode(raw)` (`project-agent.ts:60-66`) — map a backend's own code/diagnostic onto the
/// union. Substring matching on a lowercased haystack, in upstream's order.
#[must_use]
pub fn normalize_code(raw: &str) -> PaneErrorCode {
    let code = raw.to_lowercase();
    if code.contains("timeout") || code.contains("timed_out") {
        PaneErrorCode::Timeout
    } else if code.contains("gone") {
        PaneErrorCode::PaneGone
    } else if code.contains("not_found") || code.contains("not-found") || code == "no_such_pane" {
        PaneErrorCode::NotFound
    } else {
        PaneErrorCode::ValidationError
    }
}

/// `ProjectPaneLaunch` (`project-agent.ts:28-33`). `herdrVersion` → `launcher_version`.
#[derive(Clone, Debug)]
pub struct ProjectPaneLaunch {
    /// `paneId` — the backend's own pane handle, echoed in the tool result and `details.paneId`.
    pub pane_id: String,
    /// `projectRoot` — the **canonicalized** directory (`resolveProjectRoot`, `:179-186`).
    pub project_root: String,
    /// `command` — what was actually started in the pane.
    pub command: String,
    /// `herdrVersion` — the version string the availability probe reported.
    pub launcher_version: String,
    /// The backend that opened THIS pane ([`ProjectPaneLauncher::name`], captured at launch).
    ///
    /// No upstream counterpart: pi has exactly one backend, so `index.ts:2394` hard-codes `Herdr` in
    /// the result line. Carrying the name on the launch is what lets the result name the launcher
    /// that actually opened this pane, rather than re-reading the launcher slot and assuming it
    /// still holds the same one. `&'static str` mirrors [`PaneLaunchError::backend`], which is set
    /// from `name()` the same way.
    pub launcher_name: &'static str,
}

/// `openProjectPane`'s `input`, minus the injected client (`project-agent.ts:227-232`).
pub struct ProjectPaneRequest<'a> {
    /// The already-canonicalized project root (see [`resolve_project_root`]).
    pub project_root: PathBuf,
    /// `input.focus !== false` (`:239`) — **already defaulted to `true`** by the caller.
    pub focus: bool,
    /// Upstream's `AbortSignal` (`:230`).
    pub cancel: &'a CancelToken,
}

/// `HerdrClient` (`project-agent.ts:22-24`) collapsed with `openProjectPane` (`:227-253`).
///
/// Upstream exposes a generic `run(args)` and keeps the pane choreography in a free function
/// because there is exactly one backend. Here the choreography IS the contract — split a pane at
/// `project_root`, start the agent in it, close the pane again if the agent fails to start
/// (`:248`) — so the trait is the whole operation and a backend cannot get the cleanup wrong.
#[async_trait::async_trait]
pub trait ProjectPaneLauncher: Send + Sync {
    /// The backend's display name — `"Herdr"`, or `"cyrup"` for [`UnavailableLauncher`].
    ///
    /// It reaches a reader through four frames and must read correctly in every one:
    ///
    /// | Frame | Where |
    /// | --- | --- |
    /// | `{name} project pane error (CODE): …` | [`PaneLaunchError`]'s `Display` |
    /// | `Opened {name} project pane <id> for <root> …` | the `send` result, via [`ProjectPaneLaunch::launcher_name`] |
    /// | `… to open a {name} project pane and start cyrup there.` | the missing-peer error in [`crate::tools::intercom`] |
    /// | `The {name} pane may still be starting, …` | [`crate::project_target::wait_for_project_session`] |
    ///
    /// The last frame is the only one where the name is NOT followed by the words "project pane".
    /// A value containing that phrase therefore doubles it in the first three — which is why this
    /// must be a bare backend noun, and why [`UnavailableLauncher`] answers `"cyrup"` rather than
    /// anything pane-shaped.
    fn name(&self) -> &'static str;

    /// `openProjectPane(input)` (`:227-253`).
    ///
    /// # Errors
    /// A [`PaneLaunchError`] whose `code` is the real condition, never a catch-all.
    async fn open(
        &self,
        request: ProjectPaneRequest<'_>,
    ) -> Result<ProjectPaneLaunch, PaneLaunchError>;
}

/// The launcher substituted when no backend is configured. Every call answers
/// [`PaneErrorCode::Unavailable`] — the same code upstream returns for a missing binary — so the
/// flag is honoured with a true statement rather than silently ignored.
///
/// **Reachable, not dead code.** [`crate::extension::IntercomExtension`]'s `set_host_services` binds
/// a [`HerdrLauncher`], but `SharedIntercomState::set_host_services` — the state method, which
/// embeddings and tests call directly — does not. Any state built without going through the
/// extension hook therefore has an empty launcher slot, and
/// `tools::intercom::resolve_cwd_delivery_target` substitutes this.
pub struct UnavailableLauncher {
    /// Why. Named so the message can say *which* backend is missing when one is expected.
    pub reason: String,
}

#[async_trait::async_trait]
impl ProjectPaneLauncher for UnavailableLauncher {
    /// `"cyrup"`, not a pane-backend noun: there is no backend here, and this name reaches the
    /// reader only through [`PaneLaunchError`]'s `"{backend} project pane error (…)"` prefix, where
    /// naming the product that could not find one is both accurate and grammatical. A phrase
    /// containing "project pane" would render it twice.
    fn name(&self) -> &'static str {
        "cyrup"
    }
    async fn open(
        &self,
        _request: ProjectPaneRequest<'_>,
    ) -> Result<ProjectPaneLaunch, PaneLaunchError> {
        Err(PaneLaunchError {
            backend: self.name(),
            code: PaneErrorCode::Unavailable,
            message: self.reason.clone(),
        })
    }
}

/// `resolveProjectRoot(cwd)` (`project-agent.ts:179-186`): `resolve()`, then **reject a non-directory**,
/// then `realpathSync`. Runs BEFORE anything is spawned, so a typo'd path costs no process.
///
/// [`crate::cwd::resolve_path`] is the ported `resolve()`; `std::fs::canonicalize` is `realpathSync`.
/// Unlike [`crate::cwd::normalize_cwd`], the failure here is NOT swallowed — upstream throws.
///
/// # Errors
/// `Project target '<path>' is not a directory.` (`:183`, verbatim).
pub fn resolve_project_root(base: &Path, cwd: &str) -> Result<PathBuf, String> {
    let resolved = crate::cwd::resolve_path(base, cwd);
    let is_dir = std::fs::metadata(&resolved)
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if !is_dir {
        return Err(format!(
            "Project target '{}' is not a directory.",
            resolved.display()
        ));
    }
    Ok(cyrup_core::real_path::canonicalize(&resolved).unwrap_or(resolved))
}

// ---------------------------------------------------------------------------------------------
// §5-A — the Herdr backend.
// ---------------------------------------------------------------------------------------------

// `parseLastJson` (`project-agent.ts:52-59`), `String(value)` (`:117`), `extractPaneId`
// (`:164-172`), `shellQuote` (`:174-177`) and `parseHerdrVersion` (`:145-148`) are NOT here any
// more: they are the mechanics of talking to the `herdr` binary, and this workspace has one place
// for that — `cyrup_herdr::cli` (`crates/cyrup-herdr/src/cli.rs`), which is the crate the inspector
// verbs and the status bridge will take their herdr from too, rather than growing a second copy of
// this file's. They are imported at the top of this file under their own names, so the port below
// reads exactly as upstream does and the tests at the foot of this file exercise the one
// implementation rather than a copy of it.
//
// `supportsRawPanes` stays, and stays HERE: it is a version gate pi applies to a decision pi makes
// (`:150-152`), it backs a byte-identical upstream sentence (`:489-495`), and a socket client
// gates on capability instead — `cyrup_herdr::HerdrError::is_unsupported_method`, per herdr's own
// per-method stability rule (`socket-api.mdx:951-959`). Two gates with one spelling would be a
// claim that cyrup checks a version on the socket path, and it does not.

/// `supportsRawPanes(version)` (`project-agent.ts:150-152`) — Herdr 0.7.5+.
const fn supports_raw_panes((major, minor, patch): (u64, u64, u64)) -> bool {
    major > 0 || minor > 7 || (minor == 7 && patch >= 5)
}

/// `PI_INTERCOM_PI_BIN?.trim() || PI_BIN?.trim() || "pi"` (`project-agent.ts:245`), in cyrup's
/// spelling and with the crate's own re-exec fallback appended.
///
/// The two env rungs are upstream's, renamed by the `CYRUP_` prefix rule. The third rung is cyrup's
/// and has no upstream counterpart: pi can name `"pi"` and rely on PATH, but a cyrup built from
/// source may not be on PATH at all, so `current_exe()` — the same answer
/// [`crate::transport::spawn::resolve_broker_command`] gives — is tried before the bare name.
pub(crate) fn resolve_agent_command(env: impl Fn(&str) -> Option<String>) -> String {
    for key in [ENV_INTERCOM_CYRUP_BIN, ENV_CYRUP_BIN] {
        if let Some(value) = env(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "cyrup".to_string())
}

/// The text `herdr pane run` types into the pane's shell for `command`.
///
/// `herdr pane run` joins its argv and sends it as keystrokes (`tmp/herdr/src/cli/pane.rs:1047-1051`),
/// so the pane's shell — not an `exec` — splits it. A command made only of characters no POSIX
/// shell treats specially is returned unchanged, which is upstream's argv byte for byte
/// (`project-agent.ts:240-241@v0.16.1`). Anything else (whitespace, quotes, `$`, `;`, …) is
/// single-quoted on unix via [`cyrup_herdr::remote::shell_quote_remote`] so it reaches the shell as
/// one word. On Windows the pane's shell is not POSIX, a single quote is a literal there, and that
/// literal is exactly the bug `e3a5258` fixed, so the command is returned unchanged.
fn pane_run_command(command: &str) -> String {
    #[cfg(unix)]
    {
        let plain = !command.is_empty()
            && command.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '/' | '.' | '_' | '-' | '+' | ':' | ',' | '=' | '@' | '%')
            });
        if !plain {
            return cyrup_herdr::remote::shell_quote_remote(command);
        }
    }
    command.to_string()
}

/// [`cyrup_herdr::EnvSource`] over a plain `Fn(&str) -> Option<String>`.
///
/// Every `*_with_env` constructor in this crate takes a closure, and its tests are written against
/// that shape; `cyrup-herdr` takes a trait, because its own resolution ladder reads several
/// variables and a trait is what lets a test hand it a whole map. Neither shape is wrong and the
/// adapter is four lines, so the seam is here rather than a change to either crate's API.
struct FnEnv<F>(F);

impl<F: Fn(&str) -> Option<String>> cyrup_herdr::EnvSource for FnEnv<F> {
    fn var(&self, key: &str) -> Option<String> {
        (self.0)(key)
    }
}

/// `createHerdrClient` (`project-agent.ts:68-139`) plus `openProjectPane` (`:227-253`), over
/// [`cyrup_herdr::cli::HerdrCli`].
pub struct HerdrLauncher {
    /// `options.bin ?? process.env.HERDR_BIN ?? "herdr"` (`:69`), resolved by
    /// [`HerdrCli::with_env`] — the same ladder every other cyrup caller of herdr uses.
    ///
    /// Held as the name rather than as a built [`HerdrCli`] because a `HerdrCli` is exactly this
    /// string: constructing one opens nothing, looks nothing up and spawns nothing, so
    /// [`Self::cli`] can make one per verb and there is no second copy of this value to drift.
    bin: String,
    /// The agent binary a launched pane runs — see [`resolve_agent_command`].
    agent_command: String,
}

impl Default for HerdrLauncher {
    fn default() -> Self {
        Self::from_env()
    }
}

impl HerdrLauncher {
    /// The launcher this build uses, resolved against the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self::with_env(|k| std::env::var(k).ok())
    }

    /// The pure core of [`Self::from_env`].
    ///
    /// `HERDR_BIN` is resolved by [`HerdrCli::with_env`] — upstream's `options.bin ??
    /// process.env.HERDR_BIN ?? "herdr"` (`:69`) and cyrup's one implementation of it, shared with
    /// every other caller of herdr in this workspace. [`ENV_HERDR_BIN`] is still named here because
    /// this crate documents its own environment surface in `identity.rs`, and the two spellings are
    /// the same variable by construction: the assertion below is `cyrup_herdr::cli::HERDR_BIN`.
    #[must_use]
    pub fn with_env(env: impl Fn(&str) -> Option<String>) -> Self {
        const _: () = assert!(
            matches!(ENV_HERDR_BIN.as_bytes(), b"HERDR_BIN")
                && matches!(cyrup_herdr::cli::HERDR_BIN.as_bytes(), b"HERDR_BIN")
        );
        let bin = HerdrCli::with_env(&FnEnv(&env)).bin().to_string();
        Self {
            bin,
            agent_command: resolve_agent_command(env),
        }
    }

    /// The message every `ENOENT` path shares (`:79-81`, `:111-113`).
    fn not_installed(&self) -> PaneLaunchError {
        self.fail(
            PaneErrorCode::Unavailable,
            "Herdr is not installed or is not on PATH. Install Herdr 0.7.5+ or set HERDR_BIN."
                .to_string(),
        )
    }

    fn fail(&self, code: PaneErrorCode, message: String) -> PaneLaunchError {
        PaneLaunchError {
            backend: self.name(),
            code,
            message,
        }
    }

    /// The [`HerdrCli`] this launcher runs verbs through.
    ///
    /// Built per verb rather than stored: it is `self.bin` and nothing else — no handle, no
    /// connection, no PATH lookup — so a field would be a second copy of one `String`.
    fn cli(&self) -> HerdrCli {
        HerdrCli::new(self.bin.clone())
    }

    /// `client.run(args, { timeoutMs, signal })` (`project-agent.ts:71-137`) — now
    /// [`HerdrCli::run_cancellable`], with this port supplying the sentences.
    ///
    /// # Errors
    /// Every arm of upstream's `error(...)`: `HERDR_UNAVAILABLE` on a spawn failure, `TIMEOUT` on
    /// the deadline or the token, the backend's own normalized code when stdout/stderr carried an
    /// `error` envelope, and `VALIDATION_ERROR` for a bare non-zero exit.
    async fn run(
        &self,
        args: &[&str],
        timeout_ms: u64,
        cancel: &CancelToken,
    ) -> Result<CliOutput, PaneLaunchError> {
        // `signal.addEventListener("abort", abort)` (`:96-98`): the token is the `AbortSignal`, and
        // `run_cancellable` races it against the deadline and the child exactly as upstream races
        // its two handlers. `kill_on_drop` there is the `child.kill()` both of them call.
        self.cli()
            .run_cancellable(args, Duration::from_millis(timeout_ms), cancel.cancelled())
            .await
            .map_err(|error| self.rendered(timeout_ms, error))
    }

    /// Upstream's `error(code, message)` calls, rebuilt from [`CliError`]'s structure.
    ///
    /// This is the whole of what the migration left behind in this file, and it is the half that
    /// is genuinely pi's: `cyrup_herdr` reports *what herdr did* — a missing binary, an error
    /// envelope, a non-zero exit — and this maps each onto `HerdrErrorCode` plus the sentence
    /// `formatHerdrError` wraps. Every string below is upstream's, byte for byte.
    fn rendered(&self, timeout_ms: u64, error: CliError) -> PaneLaunchError {
        match error {
            // `:79-81` and `:111-113` are one arm here: node distinguishes a synchronous `spawn`
            // throw from a later `error` event, Rust surfaces both as `NotFound`, and the message
            // that names the actionable fix is the same one.
            CliError::Unavailable(Unavailable::BinaryMissing { .. }) => self.not_installed(),
            // `Unavailable` is herdr's open account of "nothing to talk to" and has arms this
            // launcher does not produce today — a resolved socket that refuses, for the socket
            // route AUG §7 adds. They are the same `HERDR_UNAVAILABLE` condition and each carries
            // its own reason, including the path, which upstream has no equivalent for.
            CliError::Unavailable(reason) => {
                self.fail(PaneErrorCode::Unavailable, reason.to_string())
            }
            CliError::SpawnFailed { source, .. } => self.fail(
                PaneErrorCode::Unavailable,
                format!("Failed to start Herdr: {source}"),
            ),
            CliError::WaitFailed { source, .. } => self.fail(
                PaneErrorCode::Unavailable,
                format!("Failed to run Herdr: {source}"),
            ),
            // `:100-103`. `timeout_ms` is the caller's own number rather than the elapsed
            // `Duration` re-rendered, so the sentence cannot drift from the deadline that was set.
            CliError::TimedOut { command, .. } => self.fail(
                PaneErrorCode::Timeout,
                format!("Herdr command '{command}' timed out after {timeout_ms}ms."),
            ),
            // `:95-98` — the abort path, which upstream reports under the same TIMEOUT code.
            CliError::Cancelled { command } => self.fail(
                PaneErrorCode::Timeout,
                format!("Herdr command '{command}' was aborted."),
            ),
            // `:119-123`. `normalize_code` folds herdr's ~60-code space onto upstream's five, and
            // `ApiErrorCode::as_str` hands it the wire spelling unchanged — including a code this
            // workspace has never heard of, which `ApiErrorCode::Other` carries verbatim.
            CliError::Api { code, message, .. } => self.fail(
                normalize_code(code.as_str()),
                message.unwrap_or_else(|| "Herdr command failed.".to_string()),
            ),
            // `:133-134`. A signal-killed child has a null exit code in node too, so the literal
            // `null` is upstream's own rendering.
            CliError::Exit {
                status,
                stderr_line,
                ..
            } => self.fail(
                PaneErrorCode::ValidationError,
                stderr_line.unwrap_or_else(|| {
                    let rendered = status.map_or_else(|| "null".to_string(), |c| c.to_string());
                    format!("Herdr exited with code {rendered}.")
                }),
            ),
        }
    }

    /// `detectHerdr(client, signal)` (`project-agent.ts:154-162`) — availability THEN version, each
    /// with its own code. Returns the version text `ProjectPaneLaunch` carries.
    async fn detect(&self, cancel: &CancelToken) -> Result<String, PaneLaunchError> {
        // `client.run(["--version"], …)` plus `:157`'s `typeof result.data === "string" ?
        // result.data : JSON.stringify(result.data)` — both inside `version_text` now, because
        // "ask the binary what version it is" is herdr's business and not this port's.
        let version_text = self
            .cli()
            .version_text(
                Duration::from_millis(VERSION_PROBE_TIMEOUT_MS),
                cancel.cancelled(),
            )
            .await
            .map_err(|error| self.rendered(VERSION_PROBE_TIMEOUT_MS, error))?;
        let Some(version) = parse_herdr_version(&version_text) else {
            return Err(self.fail(
                PaneErrorCode::ValidationError,
                format!("Could not parse the Herdr version from '{version_text}'."),
            ));
        };
        if !supports_raw_panes(version) {
            return Err(self.fail(
                PaneErrorCode::UnsupportedVersion,
                format!(
                    "Herdr {version_text} does not support raw panes. Upgrade to Herdr 0.7.5 or newer."
                ),
            ));
        }
        Ok(version_text)
    }
}

#[async_trait::async_trait]
impl ProjectPaneLauncher for HerdrLauncher {
    fn name(&self) -> &'static str {
        "Herdr"
    }

    async fn open(
        &self,
        request: ProjectPaneRequest<'_>,
    ) -> Result<ProjectPaneLaunch, PaneLaunchError> {
        // `resolveProjectRoot` already ran at the call site (`tools::intercom`), so a non-directory
        // never reaches a backend at all — upstream's `:233` moved one frame out.
        let project_root = request.project_root.display().to_string();
        let launcher_version = self.detect(request.cancel).await?;

        // `["pane", "split", "--current", "--direction", "right", "--cwd", projectRoot]` (`:237`),
        // `--focus` only when `input.focus !== false` (`:238`).
        let mut split_args = vec![
            "pane",
            "split",
            "--current",
            "--direction",
            "right",
            "--cwd",
            &project_root,
        ];
        if request.focus {
            split_args.push("--focus");
        }
        let split = self
            .run(&split_args, PANE_COMMAND_TIMEOUT_MS, request.cancel)
            .await?;
        let Some(pane_id) = split.json.as_ref().and_then(extract_pane_id) else {
            // `:243` — the literal upstream sentence, produced through `fail` so the prefix stays
            // in one place.
            return Err(self.fail(
                PaneErrorCode::PaneGone,
                "pane split returned no pane id.".to_string(),
            ));
        };

        // `client.run(["pane", "run", paneId, command], …)` (`project-agent.ts:240-241@v0.16.1`,
        // `e3a5258` #143): a plain command is ONE argv token, never pre-quoted. `herdr pane run`
        // takes variadic argv, joins it and types it into the pane's shell itself
        // (`tmp/herdr/src/cli/pane.rs:1047-1051`), so a pre-quote reached the pane as literal
        // quote characters — `"cyrup"` on a Windows pane, which is not a command, so the agent
        // never started and the caller timed out waiting for its session.
        //
        // cyrup diverges for one case upstream never meets by default: pi's default is the bare
        // `pi`, but cyrup's is `current_exe()` ([`resolve_agent_command`]) — an absolute path, and
        // on a default install possibly one with a space in it. Because herdr TYPES the joined text
        // into the pane's shell, an unquoted space splits it there. See [`pane_run_command`]: a
        // command that needs no quoting is passed byte-identical to upstream; one that does is
        // POSIX single-quoted on unix; on Windows it stays unquoted (upstream's trade-off — point
        // `CYRUP_INTERCOM_CYRUP_BIN` at a space-free path or a bare name on PATH).
        let command = self.agent_command.clone();
        let typed = pane_run_command(&command);
        if let Err(e) = self
            .run(
                &["pane", "run", &pane_id, &typed],
                PANE_COMMAND_TIMEOUT_MS,
                request.cancel,
            )
            .await
        {
            // `await client.run(["pane", "close", paneId], { timeoutMs: 5_000 })` (`:248`) — note
            // upstream passes NO signal here, so a cancelled launch still cleans its pane up.
            // [`HerdrCli::run`] has no cancel arm at all, which reproduces that structurally: there
            // is no token to reuse by accident, and reusing `request.cancel` would have skipped the
            // cleanup in exactly the case that needs it most.
            let _ = self
                .cli()
                .run(
                    &["pane", "close", &pane_id],
                    Duration::from_millis(PANE_CLOSE_TIMEOUT_MS),
                )
                .await;
            return Err(e);
        }

        Ok(ProjectPaneLaunch {
            pane_id,
            project_root,
            command,
            launcher_version,
            launcher_name: self.name(),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )]

    use super::*;

    #[test]
    fn normalize_code_follows_upstreams_order_and_defaults_to_validation_error() {
        assert_eq!(normalize_code("TIMED_OUT"), PaneErrorCode::Timeout);
        assert_eq!(normalize_code("pane_timeout"), PaneErrorCode::Timeout);
        assert_eq!(normalize_code("PANE_GONE"), PaneErrorCode::PaneGone);
        assert_eq!(normalize_code("not-found"), PaneErrorCode::NotFound);
        assert_eq!(normalize_code("no_such_pane"), PaneErrorCode::NotFound);
        assert_eq!(normalize_code("whatever"), PaneErrorCode::ValidationError);
        assert_eq!(normalize_code(""), PaneErrorCode::ValidationError);
        // Upstream's order is load-bearing: a code carrying BOTH tokens resolves to TIMEOUT.
        assert_eq!(normalize_code("gone_after_timeout"), PaneErrorCode::Timeout);
    }

    #[test]
    fn the_error_string_is_upstreams_format_herdr_error() {
        let e = PaneLaunchError {
            backend: "Herdr",
            code: PaneErrorCode::PaneGone,
            message: "pane split returned no pane id.".to_string(),
        };
        assert_eq!(
            e.to_string(),
            "Herdr project pane error (PANE_GONE): pane split returned no pane id."
        );
    }

    #[test]
    fn parse_last_json_prefers_the_whole_body_then_the_last_parsable_line() {
        assert_eq!(parse_last_json("  "), None);
        assert_eq!(parse_last_json("{\"a\":1}").unwrap()["a"], 1);
        // Progress noise before the envelope: the LAST parsable line wins.
        let v = parse_last_json("starting\n{\"a\":1}\n{\"a\":2}").unwrap();
        assert_eq!(v["a"], 2);
        assert_eq!(parse_last_json("not json at all"), None);
    }

    #[test]
    fn extract_pane_id_checks_the_nested_pane_then_the_record_in_key_order() {
        let nested = serde_json::json!({ "pane": { "id": "%1", "pane_id": "%2" } });
        // `pane_id` precedes `id` in upstream's key list.
        assert_eq!(extract_pane_id(&nested).unwrap(), "%2");
        let flat = serde_json::json!({ "paneId": "%3" });
        assert_eq!(extract_pane_id(&flat).unwrap(), "%3");
        // An array is not an object.
        assert_eq!(extract_pane_id(&serde_json::json!([1, 2])), None);
        // A non-object `pane` falls back to the record itself.
        assert_eq!(
            extract_pane_id(&serde_json::json!({ "pane": 7, "id": "%4" })).unwrap(),
            "%4"
        );
        assert_eq!(extract_pane_id(&serde_json::json!({ "other": "x" })), None);
    }

    #[test]
    fn parse_herdr_version_takes_the_leftmost_greedy_triple() {
        assert_eq!(parse_herdr_version("herdr 0.7.5"), Some((0, 7, 5)));
        assert_eq!(parse_herdr_version("12.34.56"), Some((12, 34, 56)));
        assert_eq!(parse_herdr_version("v1.2.3.4"), Some((1, 2, 3)));
        assert_eq!(parse_herdr_version("1.2"), None);
        assert_eq!(parse_herdr_version("no digits"), None);
        assert_eq!(parse_herdr_version(""), None);
    }

    #[test]
    fn supports_raw_panes_is_zero_seven_five_and_up() {
        assert!(!supports_raw_panes((0, 7, 4)));
        assert!(supports_raw_panes((0, 7, 5)));
        assert!(supports_raw_panes((0, 8, 0)));
        assert!(supports_raw_panes((1, 0, 0)));
        assert!(!supports_raw_panes((0, 6, 9)));
    }

    #[test]
    fn the_agent_command_ladder_prefers_the_intercom_scoped_variable() {
        let both = |k: &str| match k {
            ENV_INTERCOM_CYRUP_BIN => Some("  /opt/cyrup  ".to_string()),
            ENV_CYRUP_BIN => Some("/usr/bin/cyrup".to_string()),
            _ => None,
        };
        assert_eq!(resolve_agent_command(both), "/opt/cyrup");
        // Blank is not a value: it falls through to the next rung.
        let blank_first = |k: &str| match k {
            ENV_INTERCOM_CYRUP_BIN => Some("   ".to_string()),
            ENV_CYRUP_BIN => Some("/usr/bin/cyrup".to_string()),
            _ => None,
        };
        assert_eq!(resolve_agent_command(blank_first), "/usr/bin/cyrup");
        // Neither set: `current_exe()` is the third rung, and it is never blank.
        assert!(!resolve_agent_command(|_| None).is_empty());
    }

    #[test]
    fn the_herdr_binary_honours_its_vendor_env_var_and_defaults_to_the_bare_name() {
        let l =
            HerdrLauncher::with_env(|k| (k == ENV_HERDR_BIN).then(|| " /opt/herdr ".to_string()));
        assert_eq!(l.bin, "/opt/herdr");
        let d = HerdrLauncher::with_env(|_| None);
        assert_eq!(d.bin, "herdr");
        assert_eq!(d.name(), "Herdr");
    }

    #[tokio::test]
    async fn an_absent_binary_is_unavailable_with_the_install_hint() {
        let l = HerdrLauncher::with_env(|k| {
            (k == ENV_HERDR_BIN).then(|| "cyrup-herdr-does-not-exist".to_string())
        });
        let err = l
            .open(ProjectPaneRequest {
                project_root: std::env::temp_dir(),
                focus: true,
                cancel: &CancelToken::new(),
            })
            .await
            .expect_err("a missing binary cannot open a pane");
        assert_eq!(err.code, PaneErrorCode::Unavailable);
        assert_eq!(
            err.to_string(),
            "Herdr project pane error (HERDR_UNAVAILABLE): Herdr is not installed or is not on \
             PATH. Install Herdr 0.7.5+ or set HERDR_BIN."
        );
    }

    /// The abort arm, end to end — **and its sentence**.
    ///
    /// `CliError::Cancelled` and `CliError::TimedOut` share `PaneErrorCode::Timeout` but render
    /// two DIFFERENT byte-identical upstream sentences (`project-agent.ts:95-98` and `:100-103`).
    /// Asserting only the code leaves the two arms interchangeable: swapping them in
    /// `cyrup-herdr`'s cancel arm would show a user who cancelled a launch a deadline that never
    /// expired, in a sentence pi's logs are matched against. `rendered` became a cross-crate
    /// mapping in this migration, so each arm is pinned on its own — this one here, the deadline
    /// one in `a_deadline_that_expires_renders_upstreams_timeout_sentence`.
    #[tokio::test]
    async fn an_already_cancelled_token_aborts_before_the_deadline() {
        let cancel = CancelToken::new();
        cancel.cancel();
        // `sleep` is the only other branch and it is 3 s away, so a prompt return proves the token
        // won the race rather than the timeout.
        let l = HerdrLauncher::with_env(|k| (k == ENV_HERDR_BIN).then(|| "sleep".to_string()));
        let started = std::time::Instant::now();
        let err = l
            .detect(&cancel)
            .await
            .expect_err("a cancelled launch cannot detect");
        assert_eq!(err.code, PaneErrorCode::Timeout);
        assert!(started.elapsed() < Duration::from_millis(2_500));
        // `:95-98`. "was aborted", NOT "timed out after 3000ms" — the deadline had 3 s left.
        assert_eq!(
            err.to_string(),
            "Herdr project pane error (TIMEOUT): Herdr command '--version' was aborted."
        );
    }

    /// The deadline arm, end to end — the other half of the pair above.
    ///
    /// The fake never answers `--version`, so the only way out is
    /// [`VERSION_PROBE_TIMEOUT_MS`]'s deadline, and the number in the sentence is the caller's own
    /// constant rather than the elapsed time re-rendered (`:100-103`).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_deadline_that_expires_renders_upstreams_timeout_sentence() {
        let dir = tempfile::tempdir().unwrap();
        // Far longer than the probe deadline, so the deadline is the only thing that can end it.
        let bin = fake_herdr_script(dir.path(), "sleep 600");
        let launcher =
            HerdrLauncher::with_env(|k| (k == ENV_HERDR_BIN).then(|| bin.display().to_string()));

        let started = std::time::Instant::now();
        let err = launcher
            .detect(&CancelToken::new())
            .await
            .expect_err("a herdr that never answers cannot be detected");
        let elapsed = started.elapsed();

        assert_eq!(err.code, PaneErrorCode::Timeout);
        assert_eq!(
            err.to_string(),
            "Herdr project pane error (TIMEOUT): Herdr command '--version' timed out after 3000ms."
        );
        assert!(
            elapsed >= Duration::from_millis(2_500),
            "the deadline was waited out, not short-circuited ({elapsed:?})"
        );
        assert_eq!(VERSION_PROBE_TIMEOUT_MS, 3_000);
    }

    #[test]
    fn the_unavailable_launcher_answers_every_request_with_its_reason() {
        let l = UnavailableLauncher {
            reason: "nothing configured".to_string(),
        };
        assert_eq!(l.name(), "cyrup");
        let err = futures_lite_block(l.open(ProjectPaneRequest {
            project_root: PathBuf::from("/tmp"),
            focus: true,
            cancel: &CancelToken::new(),
        }));
        let err = err.expect_err("the unavailable launcher never succeeds");
        assert_eq!(err.code, PaneErrorCode::Unavailable);
        // The prefix names the product, not a backend: there is no backend, and a name containing
        // "project pane" would render the phrase twice.
        assert_eq!(
            err.to_string(),
            "cyrup project pane error (HERDR_UNAVAILABLE): nothing configured"
        );
    }

    /// The one future in these tests that touches no IO, driven without a runtime.
    fn futures_lite_block<F: std::future::Future>(fut: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(fut)
    }

    /// A `herdr` on disk that answers `--version` with `version` and fails every other verb with
    /// `envelope` on stderr — which is where herdr's own CLI writes an error envelope, with exit 1
    /// (`tmp/herdr/src/cli.rs:745-752`).
    ///
    /// The binary is not installed in this container and these tests do not need it: what they
    /// pin is that a herdr answer reaches this port's sentences unchanged now that the spawning,
    /// scanning and envelope reading happen in `cyrup-herdr`.
    #[cfg(unix)]
    fn fake_herdr(dir: &Path, version: &str, envelope: &str) -> PathBuf {
        fake_herdr_script(
            dir,
            &format!(
                "case \"$1\" in\n  --version) echo '{version}' ;;\n  *) echo '{envelope}' >&2; \
                 exit 1 ;;\nesac"
            ),
        )
    }

    /// A `herdr` on disk whose whole body is `body`.
    #[cfg(unix)]
    fn fake_herdr_script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-herdr");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        wait_until_executable(&path);
        path
    }

    /// Block until `path` can actually be `exec`'d, i.e. until no process holds it open for
    /// writing.
    ///
    /// `cargo test` runs a crate's tests as **threads in one process**. When this thread calls
    /// `std::fs::write` on the fake binary, any sibling test that `fork`s during that window
    /// inherits a copy of the write fd, and the kernel answers `ETXTBSY` (`Text file busy`,
    /// `os error 26`) to an `exec` of a file any process still has open for writing. The failure
    /// surfaces as a spawn error from a completely unrelated test, so it reads as if the code
    /// under test were broken.
    ///
    /// One successful `exec` proves no such fd exists any more, and none can appear again —
    /// nothing writes this path after this point, and `fork` only copies fds that already exist.
    /// So a single successful spawn here makes every later spawn of this file safe for the rest
    /// of the process. The child is killed immediately: what is being probed is the `exec`, not
    /// whatever the script goes on to do.
    #[cfg(unix)]
    fn wait_until_executable(path: &Path) {
        for _ in 0..500 {
            match std::process::Command::new(path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                // `ETXTBSY` is 26 on every unix this runs on; `libc` is not a dependency of this
                // crate and one constant does not justify making it one.
                Err(err) if err.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                // Anything else is the spawning test's own business to report.
                Err(_) => return,
            }
        }
    }

    /// The whole port, end to end: `detect` then `pane split`, with herdr's own error envelope
    /// coming back on the split. `normalizeCode` maps herdr's `no_such_pane` onto upstream's
    /// `NOT_FOUND` and `formatHerdrError` renders it, byte for byte — across a crate boundary that
    /// did not exist before the migration.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_herdr_error_envelope_reaches_the_caller_as_upstreams_sentence() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_herdr(
            dir.path(),
            "herdr 0.9.1",
            r#"{"id":"cli:request","error":{"code":"no_such_pane","message":"pane w1:p9 not found"}}"#,
        );
        let launcher =
            HerdrLauncher::with_env(|k| (k == ENV_HERDR_BIN).then(|| bin.display().to_string()));

        let err = launcher
            .open(ProjectPaneRequest {
                project_root: dir.path().to_path_buf(),
                focus: true,
                cancel: &CancelToken::new(),
            })
            .await
            .expect_err("a split that herdr refused cannot open a pane");

        assert_eq!(err.code, PaneErrorCode::NotFound);
        assert_eq!(
            err.to_string(),
            "Herdr project pane error (NOT_FOUND): pane w1:p9 not found"
        );
    }

    /// `detectHerdr` refuses an old herdr BEFORE anything is split (`project-agent.ts:154-162`):
    /// the fake above fails every non-`--version` verb, so reaching the split at all would produce
    /// `NOT_FOUND` instead of this.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_herdr_older_than_zero_seven_five_is_refused_before_a_pane_is_split() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_herdr(
            dir.path(),
            "herdr 0.7.4",
            r#"{"id":"cli:request","error":{"code":"no_such_pane","message":"unreachable"}}"#,
        );
        let launcher =
            HerdrLauncher::with_env(|k| (k == ENV_HERDR_BIN).then(|| bin.display().to_string()));

        let err = launcher
            .open(ProjectPaneRequest {
                project_root: dir.path().to_path_buf(),
                focus: true,
                cancel: &CancelToken::new(),
            })
            .await
            .expect_err("0.7.4 cannot split a raw pane");

        assert_eq!(err.code, PaneErrorCode::UnsupportedVersion);
        // `Herdr ${version}` where `version` is the WHOLE `--version` line, so a herdr that names
        // itself doubles the word. That is upstream's own rendering (`:160`), and the sentence is
        // matched against pi's logs.
        assert_eq!(
            err.to_string(),
            "Herdr project pane error (HERDR_UNSUPPORTED_VERSION): Herdr herdr 0.7.4 does not \
             support raw panes. Upgrade to Herdr 0.7.5 or newer."
        );
    }

    /// Drive [`HerdrLauncher::open`] against a fake herdr that records every argv it is handed, one
    /// token per line, with `agent` as the agent command. Returns the launch's reported command,
    /// the last recorded call (`pane run`) and the whole log.
    #[cfg(unix)]
    async fn launch_recording(agent: &str) -> (String, Vec<String>, String) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("argv.log");
        let bin = fake_herdr_script(
            dir.path(),
            &format!(
                "for a in \"$@\"; do printf '%s\\n' \"$a\" >> '{log}'; done\n\
                 printf -- '--\\n' >> '{log}'\n\
                 case \"$1 $2\" in\n  \
                 --version*) echo 'herdr 0.9.1' ;;\n  \
                 'pane split') echo '{{\"type\":\"pane_info\",\"pane\":{{\"pane_id\":\"w1:p2\"}}}}' ;;\n  \
                 'pane run') echo '{{\"type\":\"ok\"}}' ;;\n  \
                 *) exit 1 ;;\nesac",
                log = log.display()
            ),
        );
        let agent = agent.to_string();
        let launcher = HerdrLauncher::with_env(move |k| match k {
            ENV_HERDR_BIN => Some(bin.display().to_string()),
            ENV_INTERCOM_CYRUP_BIN => Some(agent.clone()),
            _ => None,
        });

        let launch = launcher
            .open(ProjectPaneRequest {
                project_root: dir.path().to_path_buf(),
                focus: false,
                cancel: &CancelToken::new(),
            })
            .await
            .expect("the fake herdr splits and runs");

        assert_eq!(launch.pane_id, "w1:p2");
        let recorded = std::fs::read_to_string(&log).unwrap();
        let last = recorded
            .split("--\n")
            .filter(|c| !c.is_empty())
            .last()
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        (launch.command, last, recorded)
    }

    /// `project-agent.test.ts:93@v0.16.1` (`e3a5258`, #143): `pane run` receives a plain agent
    /// command as one unquoted argv token — `["pane", "run", "pane-1", "pi"]`, not `"'pi'"`. A
    /// pre-quote (or a split) would show up verbatim in the fake's log.
    #[cfg(unix)]
    #[tokio::test]
    async fn pane_run_receives_a_plain_agent_command_as_one_unquoted_argv_token() {
        let (command, last, recorded) = launch_recording("/usr/bin/my-cyrup").await;

        // The launch reports the command it ran (`return { paneId, projectRoot, command … }`,
        // `:247`).
        assert_eq!(command, "/usr/bin/my-cyrup");
        assert_eq!(last, ["pane", "run", "w1:p2", "/usr/bin/my-cyrup"]);
        assert!(
            !recorded.contains('\''),
            "no pre-quote reached herdr: {recorded}"
        );
    }

    /// cyrup's divergence: its default agent command is `current_exe()`, an absolute path that can
    /// hold a space. herdr types the joined argv into the pane's shell, so on unix such a path is
    /// POSIX single-quoted — still ONE argv token, which the shell then reads as one word.
    #[cfg(unix)]
    #[tokio::test]
    async fn pane_run_single_quotes_a_spaced_agent_path_as_one_token_on_unix() {
        let (command, last, _) = launch_recording("/opt/My Apps/cyrup").await;

        // The reported command is still the unquoted path; only the typed text is quoted.
        assert_eq!(command, "/opt/My Apps/cyrup");
        assert_eq!(last, ["pane", "run", "w1:p2", "'/opt/My Apps/cyrup'"]);
        assert_eq!(
            pane_run_command("/it's here/cyrup"),
            "'/it'\\''s here/cyrup'"
        );
    }

    #[test]
    fn resolve_project_root_rejects_a_non_directory_with_upstreams_sentence() {
        let dir = std::env::temp_dir();
        let missing = resolve_project_root(&dir, "definitely-not-here-icom-042");
        let err = missing.expect_err("a non-existent path is not a directory");
        assert!(err.starts_with("Project target '"), "{err}");
        assert!(err.ends_with("' is not a directory."), "{err}");
        // A real directory canonicalizes.
        assert!(resolve_project_root(&dir, ".").is_ok());
    }
}
