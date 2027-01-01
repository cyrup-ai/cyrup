//! Per-tool configuration (arch-03 §3.4 `ToolsOptions`).

use crate::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, FIND_MAX_RESULTS, GREP_MAX_MATCHES, LS_MAX_ENTRIES,
};
use std::path::PathBuf;
use std::sync::Arc;

/// The `{command, cwd, env}` an extension may rewrite before `bash` spawns the child
/// (Pi `BashSpawnContext`, bash.ts:150-154). `env` is the set of variable OVERRIDES layered on top
/// of the inherited parent environment (cyrup inherits the parent env by default; Pi materializes
/// the full env with `{...getShellEnv()}`, bash.ts:164). A hook that wants to add/replace a
/// variable pushes/sets it here.
///
/// `env_remove` is the DELETION channel that materialized shape gives Pi for free: `resolveSpawnContext`
/// does five unconditional `delete env.PI_*` (bash.ts:165-170), and a hook can `delete` from the
/// object it receives (docs/extensions.md:2122). Over an inherit-plus-overrides model that has to be
/// explicit, so keys listed here are removed from the child environment BEFORE `env` is applied —
/// meaning a key may legitimately appear in both (delete-then-set, exactly Pi's order).
#[derive(Clone, Debug, Default)]
pub struct BashSpawnContext {
    pub command: String,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

/// The five session-metadata variables `bash` exposes to its child, WITHOUT the vendor prefix
/// (Pi `PI_SESSION_ID` / `PI_SESSION_FILE` / `PI_PROVIDER` / `PI_MODEL` / `PI_REASONING_LEVEL`,
/// bash.ts:165-181, documented at docs/environment-variables.md:19-27).
pub const SESSION_ENV_SUFFIXES: [&str; 5] = [
    "SESSION_ID",
    "SESSION_FILE",
    "PROVIDER",
    "MODEL",
    "REASONING_LEVEL",
];

/// Every fully-qualified key `bash` scrubs from the child environment before repopulating it.
///
/// Pi deletes the five `PI_*` names unconditionally (bash.ts:165-170). cyrup renamed the family to
/// `CYRUP_*`, so it must scrub BOTH: the `CYRUP_*` names it sets itself, and the `PI_*` names,
/// which are exactly the ones Pi deletes and which a pi-flavoured parent (or a script that still
/// reads them) would otherwise see with a stale value. A subagent run is a real re-exec of the
/// `cyrup` binary, so the inheritance path is live.
///
/// The legacy `PI_CODING_AGENT` agency marker rides along (hard rename): cyrup pushes only
/// `CYRUP_CODING_AGENT`, and a pi-flavoured parent's stale `PI_CODING_AGENT` must not survive
/// into the child either. Deletion of the dead spelling is hygiene, not exposure.
pub fn session_env_scrub_keys() -> Vec<String> {
    let mut keys = Vec::with_capacity(SESSION_ENV_SUFFIXES.len() * 2 + 1);
    for suffix in SESSION_ENV_SUFFIXES {
        keys.push(format!("CYRUP_{suffix}"));
        keys.push(format!("PI_{suffix}"));
    }
    keys.push("PI_CODING_AGENT".to_string());
    keys
}

/// The live session metadata `bash` publishes to its child (Pi reads the same five values off the
/// per-call `ExtensionContext`, bash.ts:171-181).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionEnvInfo {
    /// `CYRUP_SESSION_ID` (Pi `ctx.sessionManager.getSessionId()`).
    pub session_id: Option<String>,
    /// `CYRUP_SESSION_FILE`; `None` for an ephemeral/in-memory session, which Pi leaves unset
    /// ("unset for ephemeral sessions", docs/environment-variables.md:22).
    pub session_file: Option<PathBuf>,
    /// `CYRUP_PROVIDER` / `CYRUP_MODEL` — Pi sets the pair together, only when a model is selected.
    pub provider: Option<String>,
    pub model: Option<String>,
    /// `CYRUP_REASONING_LEVEL` (`off`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`).
    pub reasoning_level: Option<String>,
}

/// A shared, mutable handle to [`SessionEnvInfo`].
///
/// The values must be read at SPAWN time, not baked in when the tool is constructed: "The values
/// are resolved when each command starts. Switching models or changing the reasoning level
/// therefore affects the next bash command without restarting Pi"
/// (docs/environment-variables.md:27). Pi gets that for free from its per-call `ExtensionContext`;
/// cyrup's `Tool::execute` has no context argument, so the session layer hands the tool this handle
/// at build time and updates it in place on every `set_model` / `set_thinking_level`.
#[derive(Clone, Debug, Default)]
pub struct SessionEnvHandle(Arc<std::sync::RwLock<SessionEnvInfo>>);

impl SessionEnvHandle {
    pub fn new(info: SessionEnvInfo) -> Self {
        Self(Arc::new(std::sync::RwLock::new(info)))
    }

    /// Snapshot the current metadata (a poisoned lock still yields the last value written).
    pub fn get(&self) -> SessionEnvInfo {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replace the whole snapshot.
    pub fn set(&self, info: SessionEnvInfo) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = info;
    }

    /// Push the active model (Pi's `ctx.model.provider` / `ctx.model.id`).
    pub fn set_model(&self, provider: impl Into<String>, model: impl Into<String>) {
        let mut g = self.0.write().unwrap_or_else(|e| e.into_inner());
        g.provider = Some(provider.into());
        g.model = Some(model.into());
    }

    /// Push the effective reasoning level (Pi's `ctx.thinkingLevel`).
    pub fn set_reasoning_level(&self, level: impl Into<String>) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .reasoning_level = Some(level.into());
    }
}

/// Hook to adjust command, cwd, or env before execution (Pi `BashSpawnHook`, bash.ts:139).
pub type BashSpawnHook = Arc<dyn Fn(BashSpawnContext) -> BashSpawnContext + Send + Sync>;

/// A shared, mutable handle to "can the model that is active RIGHT NOW consume images?".
///
/// Pi answers that question per call, off the `ExtensionContext` it threads into every tool:
/// `getNonVisionImageNote(ctx?.model)` (read.ts:246) over `model.input.includes("image")`
/// (read.ts:87-92). A mid-session `/model` switch therefore changes the very next `read`.
/// cyrup's `Tool::execute` has no context argument — the same gap [`SessionEnvHandle`] closes for
/// `bash` — so the session layer hands `read` this handle at build time and updates it in place on
/// every `set_model`, instead of baking a snapshot into [`ReadOpts::supports_images`].
///
/// The flag is deliberately a plain `bool` and not a modality set: `cyrup-tools` does not depend on
/// `cyrup-provider`, so the caller is the one that evaluates `model.input.contains(&Modality::Image)`.
#[derive(Clone, Debug)]
pub struct ModelVisionHandle(Arc<std::sync::atomic::AtomicBool>);

impl ModelVisionHandle {
    pub fn new(supports_images: bool) -> Self {
        Self(Arc::new(std::sync::atomic::AtomicBool::new(
            supports_images,
        )))
    }

    /// Read the capability of the currently-selected model.
    pub fn get(&self) -> bool {
        // `Relaxed` is sufficient: this flag carries no happens-before relationship with any other
        // state — a `read` racing an in-flight `/model` switch may legitimately see either model.
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Push the capability of a newly-selected model (Pi's `ctx.model` changing under the tool).
    pub fn set(&self, supports_images: bool) {
        self.0
            .store(supports_images, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A shared, mutable handle to "what resize profile does the model that is active RIGHT NOW
/// declare?" — the twin of [`ModelVisionHandle`], for `inputLimits.images.resize`.
///
/// Pi reads the profile PER CALL off the context it threads into every tool:
/// `resizeOptions: ctx?.model?.inputLimits?.images?.resize ?? fallbackResizeOptions`
/// (`core/tools/read.ts:137-138` @v1.0.4), and `ctx.model` is the agent's live state model — so a
/// mid-session `/model` switch changes the very next `read`. cyrup's `Tool::execute` has no context
/// argument, so the session layer hands `read` this handle at build time and re-pushes the profile
/// on every model change, exactly as it does the vision bool.
///
/// A `Mutex` rather than an atomic because the profile is four scalars, not a flag; the lock is held
/// only for a clone-out. The racing semantics are [`ModelVisionHandle`]'s and for the same reason: a
/// `read` racing an in-flight `/model` switch may legitimately see either model's profile.
#[derive(Clone, Debug, Default)]
pub struct ModelResizeHandle(Arc<std::sync::Mutex<Option<cyrup_core::ModelImageResizeOptions>>>);

impl ModelResizeHandle {
    pub fn new(profile: Option<cyrup_core::ModelImageResizeOptions>) -> Self {
        Self(Arc::new(std::sync::Mutex::new(profile)))
    }

    /// The profile of the currently-selected model, cloned out so no guard is held across the
    /// `spawn_blocking` hop the resizer runs on.
    pub fn get(&self) -> Option<cyrup_core::ModelImageResizeOptions> {
        // A poisoned lock means some other reader panicked while holding it; answering `None` (the
        // shared default profile) is strictly better than propagating that panic into a `read`.
        self.0.lock().ok().and_then(|g| g.clone())
    }

    /// Push the profile of a newly-selected model (Pi's `ctx.model` changing under the tool).
    pub fn set(&self, profile: Option<cyrup_core::ModelImageResizeOptions>) {
        if let Ok(mut g) = self.0.lock() {
            *g = profile;
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReadOpts {
    pub max_lines: usize,
    pub max_bytes: usize,
    /// Static fallback for whether the model can consume images (R-03-012 non-vision fallback).
    /// Consulted ONLY when `model_vision` is `None` — i.e. by embedders and tests that never wire a
    /// session layer. Prefer [`ReadOpts::supports_images_now`] over reading this field directly.
    pub supports_images: bool,
    /// The LIVE capability of the active model, read at execute time; overrides `supports_images`
    /// whenever it is set. `None` (no session layer wired) keeps the static fallback, mirroring how
    /// [`BashOpts::session_env`] treats Pi's `ctx === undefined`. See [`ModelVisionHandle`].
    pub model_vision: Option<ModelVisionHandle>,
    /// The request model's `inputLimits.images.resize` — the cache-safe resize profile `read`
    /// applies before an image enters history (Pi `resizeOptions: ctx?.model?.inputLimits?.images?.resize
    /// ?? fallbackResizeOptions`, read.ts:138).
    ///
    /// Every key inside it is `Option` and resolves independently against
    /// [`cyrup_core::DEFAULT_IMAGE_RESIZE`], and `None` resolves to those defaults in full — the
    /// 2000×2000 / 4.5 MiB / quality-80 profile that the previous `max_image_dim: u32` hardcoded.
    /// So the default value of this field is behaviour-identical to the field it replaces, while a
    /// non-square profile (which one `max_dim` could not express, since upstream applies `maxWidth`
    /// and `maxHeight` as two SEQUENTIAL clamps) is now expressible.
    pub image_resize: Option<cyrup_core::ModelImageResizeOptions>,
    /// The LIVE profile of the active model, read at execute time; overrides `image_resize`
    /// whenever it is set. `None` (no session layer wired) keeps the static fallback, exactly as
    /// `model_vision` does for the vision bool. See [`ModelResizeHandle`], and prefer
    /// [`ReadOpts::resize_profile_now`] over reading either field directly.
    pub model_resize: Option<ModelResizeHandle>,
    /// `images.autoResize` (Pi `ReadToolOptions.autoResizeImages`, read.ts:58-60, defaulted at
    /// read.ts:207 with `?? true`). When `false`, `read` skips `resizeImage` entirely and inlines the
    /// NORMALIZED original bytes with no dimension note (image-process.ts's else-branch), so a vision
    /// model sees the full-resolution screenshot.
    ///
    /// Static, not a live handle, on purpose: Pi reads `settingsManager.getImageAutoResize()` once in
    /// `_buildRuntime` and bakes it into the tool definition (agent-session.ts:2553,2564), so a
    /// mid-session toggle only reaches the tool when the runtime is rebuilt. See
    /// [`ModelVisionHandle`] for the cases where Pi genuinely IS per-call.
    pub auto_resize_images: bool,
}

impl ReadOpts {
    /// Resolve image support the way Pi does — from the model active AT CALL TIME (read.ts:246),
    /// not from whatever was selected when the tool was constructed.
    pub fn supports_images_now(&self) -> bool {
        self.model_vision
            .as_ref()
            .map_or(self.supports_images, ModelVisionHandle::get)
    }

    /// Resolve the resize profile the way Pi does — from the model active AT CALL TIME
    /// (`read.ts:138`'s `ctx?.model?.inputLimits?.images?.resize`), falling back to the static
    /// `image_resize` when no session layer wired a handle (Pi's `?? fallbackResizeOptions`).
    ///
    /// The result is OWNED: `read` hands it to `process_image` inside `spawn_blocking`, so nothing
    /// borrowed from the handle may cross that boundary.
    pub fn resize_profile_now(&self) -> Option<cyrup_core::ModelImageResizeOptions> {
        match self.model_resize.as_ref() {
            Some(handle) => handle.get().or_else(|| self.image_resize.clone()),
            None => self.image_resize.clone(),
        }
    }
}

impl Default for ReadOpts {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
            supports_images: true,
            model_vision: None,
            model_resize: None,
            // `None`, not an explicit 2000×2000: an absent profile resolves per key against
            // `DEFAULT_IMAGE_RESIZE`, so this is the same 2000px clamp the old `max_image_dim`
            // default carried, and it stays correct if upstream's defaults ever move.
            image_resize: None,
            // Pi `options?.autoResizeImages ?? true` (read.ts:207).
            auto_resize_images: true,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct WriteOpts;

#[derive(Clone, Debug, Default)]
pub struct EditOpts;

#[derive(Clone)]
pub struct BashOpts {
    pub max_lines: usize,
    pub max_bytes: usize,
    /// Optional command prefix prepended before the command (R-03-025, arch-07).
    pub command_prefix: Option<String>,
    /// Optional explicit shell path from settings (Pi `shellPath`, bash.ts:152). Resolved per-exec;
    /// a non-existent path yields the `Custom shell path not found: …` error (shell.ts:73).
    pub shell_path: Option<String>,
    /// Managed bin directory prepended to the child `PATH` (Pi `getShellEnv`/`getBinDir`,
    /// shell.ts:122-134). `None` ⇒ inherit the parent `PATH` unchanged.
    pub bin_dir: Option<PathBuf>,
    /// Hook to rewrite `{command, cwd, env}` before the child spawns (Pi `spawnHook`, bash.ts:198).
    pub spawn_hook: Option<BashSpawnHook>,
    /// Expose the current session's metadata to the child as `CYRUP_*` variables (Pi
    /// `exposeSessionEnvironment`, bash.ts:194; `options?.exposeSessionEnvironment ?? true`,
    /// bash.ts:322 — DEFAULT TRUE). Turning it off suppresses the injection AND the prompt
    /// guideline, but never the scrub: Pi deletes the keys before it consults this flag
    /// (bash.ts:165-171).
    pub expose_session_environment: bool,
    /// The live metadata source read at spawn time. `None` (no session layer wired) behaves like
    /// Pi's `ctx === undefined`: nothing is injected, the scrub still happens.
    pub session_env: Option<SessionEnvHandle>,
    /// Lets the model leave a command running in the background. `None` (the default) is pi's tool,
    /// which has no such option. The token is the lifetime of the session: cancelling it kills every
    /// background command that still runs.
    pub background: Option<cyrup_core::CancelToken>,
}

impl Default for BashOpts {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
            command_prefix: None,
            shell_path: None,
            bin_dir: None,
            spawn_hook: None,
            // Pi: `options?.exposeSessionEnvironment ?? true` (bash.ts:322).
            expose_session_environment: true,
            session_env: None,
            background: None,
        }
    }
}

impl std::fmt::Debug for BashOpts {
    // Manual: `spawn_hook` is a boxed closure (not `Debug`); render it as a presence marker so
    // `ToolsOptions`/`BashOpts` keep their `Debug` impls.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BashOpts")
            .field("max_lines", &self.max_lines)
            .field("max_bytes", &self.max_bytes)
            .field("command_prefix", &self.command_prefix)
            .field("shell_path", &self.shell_path)
            .field("bin_dir", &self.bin_dir)
            .field("spawn_hook", &self.spawn_hook.as_ref().map(|_| "<hook>"))
            .field(
                "expose_session_environment",
                &self.expose_session_environment,
            )
            .field(
                "session_env",
                &self.session_env.as_ref().map(SessionEnvHandle::get),
            )
            .field("background", &self.background.is_some())
            .finish()
    }
}

/// Pi's `PowerShellToolOptions` (powershell.ts:29-30):
/// `Pick<BashToolOptions, "operations" | "exposeSessionEnvironment" | "spawnHook">`.
///
/// Deliberately NO `shell_path` and NO `command_prefix`. `createPowerShellToolDefinition` forwards
/// only those three keys (powershell.ts:53-56) and `createLocalPowerShellOperations()` accepts no
/// options at all (powershell.ts:32-33), so the settings `shellPath` — which names a bash — can
/// never reach PowerShell. Making them unrepresentable here is what enforces that.
///
/// `bin_dir` IS present: `resolveSpawnContext` is SHARED by both shell tools (bash.ts:341,168) and
/// `getShellEnv()` prepends `getBinDir()` to `PATH` for every shell child (shell.ts:138-150), so a
/// binary cyrup manages into `<agent_dir>/bin` must be on PATH for `powershell` too.
#[derive(Clone)]
pub struct PowerShellOpts {
    pub max_lines: usize,
    pub max_bytes: usize,
    pub bin_dir: Option<PathBuf>,
    pub spawn_hook: Option<BashSpawnHook>,
    pub expose_session_environment: bool,
    pub session_env: Option<SessionEnvHandle>,
    /// See [`BashOpts::background`].
    pub background: Option<cyrup_core::CancelToken>,
}

impl Default for PowerShellOpts {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
            bin_dir: None,
            spawn_hook: None,
            // Pi: `options?.exposeSessionEnvironment ?? true` (bash.ts:342).
            expose_session_environment: true,
            session_env: None,
            background: None,
        }
    }
}

impl std::fmt::Debug for PowerShellOpts {
    // Manual for the same reason as `BashOpts`: `spawn_hook` is a boxed closure.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PowerShellOpts")
            .field("max_lines", &self.max_lines)
            .field("max_bytes", &self.max_bytes)
            .field("bin_dir", &self.bin_dir)
            .field("spawn_hook", &self.spawn_hook.as_ref().map(|_| "<hook>"))
            .field(
                "expose_session_environment",
                &self.expose_session_environment,
            )
            .field(
                "session_env",
                &self.session_env.as_ref().map(SessionEnvHandle::get),
            )
            .field("background", &self.background.is_some())
            .finish()
    }
}

/// Pi's factory takes `BashToolOptions` for BOTH shells (bash.ts:338-341); `PowerShellToolOptions`
/// is only the narrowed public surface. This widening is that fact in Rust — and it is where the
/// two omitted keys are pinned to `None` rather than merely left unset.
impl From<PowerShellOpts> for BashOpts {
    fn from(o: PowerShellOpts) -> Self {
        Self {
            max_lines: o.max_lines,
            max_bytes: o.max_bytes,
            command_prefix: None,
            shell_path: None,
            bin_dir: o.bin_dir,
            spawn_hook: o.spawn_hook,
            expose_session_environment: o.expose_session_environment,
            session_env: o.session_env,
            background: o.background,
        }
    }
}

#[derive(Clone, Debug)]
pub struct GrepOpts {
    pub limit: usize,
    pub max_bytes: usize,
    /// Where to read ripgrep's config from — the `$RIPGREP_CONFIG_PATH` seam.
    ///
    /// Pi's grep spawns the real `rg` binary with no `env` key and no `--no-config`
    /// (`grep.ts:226`), so the child inherits the variable and ripgrep applies the user's config
    /// on every call. cyrup searches in-process, so the path is resolved once, here, and the
    /// tool reads it rather than touching the process environment itself — which keeps the
    /// reader testable without any env mutation (UB under edition 2024).
    ///
    /// [`Default`] is `None` — no ambient environment, so a test never depends on what the
    /// developer running it happens to have exported. The registry fills it from
    /// `$RIPGREP_CONFIG_PATH` when it builds the real tool.
    pub rg_config_path: Option<std::path::PathBuf>,
}

impl Default for GrepOpts {
    fn default() -> Self {
        Self {
            limit: GREP_MAX_MATCHES,
            max_bytes: DEFAULT_MAX_BYTES,
            rg_config_path: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FindOpts {
    pub limit: usize,
    pub max_bytes: usize,
}

impl Default for FindOpts {
    fn default() -> Self {
        Self {
            limit: FIND_MAX_RESULTS,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LsOpts {
    pub limit: usize,
    pub max_bytes: usize,
}

impl Default for LsOpts {
    fn default() -> Self {
        Self {
            limit: LS_MAX_ENTRIES,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ToolsOptions {
    pub read: ReadOpts,
    pub write: WriteOpts,
    pub edit: EditOpts,
    pub bash: BashOpts,
    /// Pi `ToolsOptions.powershell` (index.ts:110).
    pub powershell: PowerShellOpts,
    pub grep: GrepOpts,
    pub find: FindOpts,
    pub ls: LsOpts,
}
