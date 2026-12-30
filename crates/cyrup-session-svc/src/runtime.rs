//! `AgentSessionRuntime` — owns the active [`AgentSession`] + its cwd-bound services and replaces
//! them atomically on `new_session`/`switch_session`/`fork`/`dispose` (arch-11 §3.4; Pi
//! `agent-session-runtime.ts:74-398`). Every replacement follows the same protocol: emit a *before*
//! extension event that may veto, tear down the current session (`session_shutdown` + dispose),
//! invalidate prior subscriptions (terminal `SessionReplaced`, R-11-021), rebuild the next session
//! via the stored [`SessionFactory`] (recreating cwd-bound services), apply it, bump the generation
//! `watch`, and emit `session_start`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use cyrup_core::CancelToken;
use cyrup_ext::{HostEvent, Reduced};
use cyrup_session::manager::SessionManager;
use serde_json::Value;
use tokio::sync::{RwLock, watch};

use crate::builder::SessionTarget;
use crate::error::SessionServiceError;
use crate::factory::SessionFactory;
use crate::session::{AgentSession, ForkPosition};

/// The host-owned callback pi calls `beforeSessionInvalidate` (agent-session-runtime.ts:76).
///
/// Registered once with [`AgentSessionRuntime::set_before_session_invalidate`] and fired on every
/// teardown — each replacement (`new`/`resume`/`fork`/`import`/`reload`) and the runtime's own
/// `dispose` — at the single instant after all `session_shutdown` handlers have finished and before
/// the outgoing session is invalidated.
///
/// It is `Fn()`, not a future: pi's own doc is "This is for host-owned UI teardown that must not
/// yield to the event loop, such as detaching extension-provided TUI components before the old
/// extension context becomes stale" (agent-session-runtime.ts:122-127). `Send + Sync` because the
/// runtime is shared across tasks; `Fn` (not `FnOnce`) because a host registers it once and every
/// subsequent teardown fires the same closure — unlike [`AgentSessionRuntime::reload`]'s one-shot
/// `before_start`, which is supplied per call.
pub type BeforeSessionInvalidate = Arc<dyn Fn() + Send + Sync>;

/// The result of a replacement op (Pi `{cancelled}`, agent-session-runtime.ts:200).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwitchResult {
    /// `true` when a `session_before_*` handler vetoed the replacement (the session is unchanged).
    pub cancelled: bool,
}

/// The result of an entry-anchored runtime fork (Pi `{cancelled, selectedText}`).
#[derive(Clone, Debug, Default)]
pub struct RuntimeForkResult {
    pub cancelled: bool,
    pub selected_text: Option<String>,
}

/// A diagnostic collected while building the active session (Pi `AgentSessionRuntimeDiagnostic`,
/// agent-session-services.ts:78). Surfaced to the host so it can warn the user about a degraded
/// build (e.g. a resumed model that could not be restored). Most diagnostics originate from
/// extension provider-registration (`#23`, outer-layer-L6) and so the list is empty until that
/// lands; the model-restore fallback is the one source available at this tier today.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeDiagnostic {
    /// `"warning"` | `"error"` (Pi `severity`).
    pub severity: String,
    /// Human-readable message.
    pub message: String,
    /// What produced the diagnostic (`"model"`, `"provider"`, …), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Option bag for [`AgentSessionRuntime::new_session_with`] (Pi `newSession` options,
/// runtime.ts:223). The `withSession`/`setup` host callbacks are L6-fed (see gap `#26`/`#27`); the
/// data-carrying `parent_session` is honored here.
#[derive(Clone, Debug, Default)]
pub struct NewSessionOptions {
    /// Record this file as the new session's parent (Pi `parentSession`, runtime.ts:224).
    pub parent_session: Option<String>,
}

/// Option bag for [`AgentSessionRuntime::switch_session_with`] (Pi `switchSession` options,
/// runtime.ts:195). The `withSession`/`projectTrustContextFactory` host callbacks are L6-fed (see
/// gap `#27`); the data-carrying `cwd_override` is honored here.
#[derive(Clone, Debug, Default)]
pub struct SwitchSessionOptions {
    /// Override the cwd the resumed session binds to (Pi `cwdOverride`, runtime.ts:196). When
    /// `None`, the cwd is derived from the session file (the prior behavior).
    pub cwd_override: Option<PathBuf>,
}

struct RuntimeInner {
    session: Arc<AgentSession>,
    generation: u64,
    diagnostics: Vec<RuntimeDiagnostic>,
}

/// Collect the build-time diagnostics for `session` (Pi `runtime.diagnostics`, main.ts:730-740).
/// Two tier-available sources today: the CLI extension-flag reconciliation errors (SEAM-S01) and
/// the contained extension LOAD failures (EXT-S01). Extension provider-registration diagnostics
/// (`#23`) join here once that lands.
///
/// Order matches Pi's array construction: `services.diagnostics` (the provider-registration errors
/// plus `applyExtensionFlagValues`, agent-session-services.ts:154-181) first, then the mapped
/// `resourceLoader.getExtensions().errors` (main.ts:735-738).
///
/// The `modelFallbackMessage` is deliberately NOT here. pi carries it as a SEPARATE constructor
/// argument alongside `diagnostics` (`new AgentSessionRuntime(session, services, createRuntime,
/// result.diagnostics, result.modelFallbackMessage)` — agent-session-runtime.ts:425-431) and its only
/// consumer is the interactive `showWarning` (interactive-mode.ts:883-884) — `reportDiagnostics`
/// (main.ts:842) never prints it. Pushing it in here made every NON-interactive run echo the banner
/// on stderr ahead of pi's own `main.ts:852-855` message, i.e. print it twice; read it off
/// [`AgentSessionRuntime::model_fallback_message`] instead.
fn collect_diagnostics(session: &AgentSession) -> Vec<RuntimeDiagnostic> {
    let mut out = Vec::new();
    // SEAM-S01: `Unknown option(s): --foo` / `Extension flag "--foo" requires a value`. Pi pushes
    // these onto the SAME `services.diagnostics` array (agent-session-services.ts:182) that becomes
    // `runtime.diagnostics`, and the bin reports them + exits 1 (main.ts:843-848).
    for message in &session.services().startup_diagnostics.flags {
        out.push(RuntimeDiagnostic {
            severity: "error".to_string(),
            message: message.clone(),
            source: Some("extension-flag".to_string()),
        });
    }
    // CFG-088: the session's settings load failures, as warnings, between `services.diagnostics`
    // and the extension errors — pi's array order (`main.ts:782-789` @v0.87.1).
    for message in &session.services().startup_diagnostics.settings {
        out.push(RuntimeDiagnostic {
            severity: "warning".to_string(),
            message: message.clone(),
            source: Some("settings".to_string()),
        });
    }
    // EXT-S01: a CONTAINED extension load failure is still an ERROR. Pi maps every entry of
    // `resourceLoader.getExtensions().errors` onto `runtime.diagnostics` as
    // `{type:"error", message:'Failed to load extension "<path>": <err>'}` (main.ts:735-738) and the
    // bin exits 1 on it (main.ts:843-849) — in every mode, not just interactive. Without this the
    // `[Extension issues]` panel is the ONLY consumer, and that panel is built solely by
    // `run_interactive`, so `cyrup -p …` would drop a failed security built-in silently at exit 0.
    for ext in &session.services().startup_diagnostics.extensions {
        if !ext.fatal {
            // The project-trust skip: Pi never records it as a load error (see `LoadError::fatal`).
            continue;
        }
        out.push(RuntimeDiagnostic {
            severity: "error".to_string(),
            message: format!(
                "Failed to load extension \"{}\": {}",
                ext.path.display(),
                ext.error
            ),
            source: Some("extension".to_string()),
        });
    }
    out
}

/// The RUNTIME-tier half of a loaded extension's `control` capability — the sink an
/// [`AgentSession`] routes `new-session`/`switch`/`fork`/`reload` to (SEAM-003).
///
/// This is cyrup's `ExtensionCommandContextActions` (Pi `extensions/types.ts:1652-1672`). Pi
/// binds it with REAL implementations in every host — `modes/rpc/rpc-mode.ts:321-346` and
/// `modes/print-mode.ts:75-95` both pass a `commandContextActions` bag wired to
/// `runtimeHost.newSession`/`fork`/`switchSession` and `session.reload` — stores it at
/// `agent-session.ts:2236-2238` and installs it from `_applyExtensionBindings` (:2308-2310) via
/// `runner.bindCommandContext(...)`, so `ctx.newSession()` inside a command handler executes
/// INLINE. cyrup used to queue the op onto `LiveHostServices`'s control channel and then discard
/// the drained vector, so every one of these was a no-op end to end.
///
/// The session-LOCAL ops (`navigateTree`/`waitForIdle`/`sendMessage`) deliberately do NOT live here:
/// they need no runtime host and are applied in place by
/// [`AgentSession::apply_pending_control`].
///
/// Pi documents the resulting context staleness (`extensions/loader.ts:206-208`: "Do not use a
/// captured pi or command ctx after `ctx.newSession()`, `ctx.fork()`, `ctx.switchSession()`, or
/// `ctx.reload()`") — cyrup inherits it, since each of these disposes the session that queued the op.
#[async_trait::async_trait]
pub trait RuntimeActions: Send + Sync {
    /// Pi `ctx.newSession(options)`. `opts` is the raw guest bag (`{parentSession, withSession}`).
    async fn new_session(&self, opts: &Value) -> Result<(), SessionServiceError>;
    /// Pi `ctx.switchSession(sessionPath, options)`.
    async fn switch_session(
        &self,
        session_id: &str,
        opts: &Value,
    ) -> Result<(), SessionServiceError>;
    /// Pi `ctx.fork(entryId, {position, withSession})`.
    async fn fork(&self, entry_id: &str, opts: &Value) -> Result<(), SessionServiceError>;
    /// Pi `ctx.reload()`.
    async fn reload(&self) -> Result<(), SessionServiceError>;
}

/// The [`RuntimeActions`] implementation backed by a live [`AgentSessionRuntime`].
///
/// Holds a `Weak` so the runtime → session → actions → runtime chain is not a reference cycle: the
/// runtime owns the active session, the session holds this sink, and this sink must therefore NOT
/// own the runtime. An op arriving after the runtime is dropped degrades to a typed
/// [`SessionServiceError::NoRuntimeHost`], never a panic.
struct RuntimeHostActions(Weak<AgentSessionRuntime>);

impl RuntimeHostActions {
    fn runtime(&self, op: &'static str) -> Result<Arc<AgentSessionRuntime>, SessionServiceError> {
        self.0
            .upgrade()
            .ok_or(SessionServiceError::NoRuntimeHost(op))
    }
}

#[async_trait::async_trait]
impl RuntimeActions for RuntimeHostActions {
    async fn new_session(&self, opts: &Value) -> Result<(), SessionServiceError> {
        let rt = self.runtime("new_session")?;
        let options = NewSessionOptions {
            parent_session: opts
                .get("parentSession")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        rt.new_session_with(options).await.map(|_| ())
    }

    async fn switch_session(
        &self,
        session_id: &str,
        opts: &Value,
    ) -> Result<(), SessionServiceError> {
        let rt = self.runtime("switch_session")?;
        let options = SwitchSessionOptions {
            cwd_override: opts
                .get("cwdOverride")
                .and_then(Value::as_str)
                .map(PathBuf::from),
        };
        rt.switch_session_with(PathBuf::from(session_id), options)
            .await
            .map(|_| ())
    }

    async fn fork(&self, entry_id: &str, opts: &Value) -> Result<(), SessionServiceError> {
        let rt = self.runtime("fork")?;
        // Pi `fork(entryId, {position: "before" | "at"})` (types.ts:1661-1664); the default is
        // "before" (`const position = options?.position ?? "before"`, agent-session-runtime.ts:266).
        let position = match opts.get("position").and_then(Value::as_str) {
            Some("at") => ForkPosition::At,
            _ => ForkPosition::Before,
        };
        rt.fork(cyrup_core::EntryId::from(entry_id), position)
            .await
            .map(|_| ())
    }

    async fn reload(&self) -> Result<(), SessionServiceError> {
        self.runtime("reload")?.reload(None).await
    }
}

/// Owns the active session + rebuilds it on every cwd/session switch (arch-11 §3.4).
pub struct AgentSessionRuntime {
    factory: Arc<SessionFactory>,
    inner: RwLock<RuntimeInner>,
    gen_tx: watch::Sender<u64>,
    /// The [`RuntimeActions`] sink installed onto EVERY session this runtime owns — the initial one
    /// in [`Self::create`] and each replacement in [`Self::install_inner`] (SEAM-003). Built once,
    /// in `create`, because it needs a `Weak<Self>` that only exists after the `Arc` is minted.
    actions: OnceLock<Arc<dyn RuntimeActions>>,
    /// The host's `beforeSessionInvalidate` hook (Pi `private beforeSessionInvalidate?`,
    /// agent-session-runtime.ts:76). `None` until a host registers one; re-readable and replaceable
    /// for the runtime's lifetime, which is why it is a lock rather than a `OnceLock`.
    before_session_invalidate: RwLock<Option<BeforeSessionInvalidate>>,
}

impl AgentSessionRuntime {
    /// Build the initial runtime from a `factory` + initial `target` (Pi `createAgentSessionRuntime`,
    /// agent-session-runtime.ts:406).
    ///
    /// The initial session is ANNOUNCED here (`session_start{reason:"startup"}`) — the mirror image
    /// of the `session_shutdown` [`Self::dispose`] emits at teardown. Pi's hosts do this by calling
    /// `session.bindExtensions()` right after `createAgentSessionRuntime` (rpc-mode.ts:318 via
    /// `rebindSession`, interactive-mode.ts:1698), which emits the session's `_sessionStartEvent`;
    /// for an initial runtime `main.ts:674` passes no `sessionStartEvent`, so it defaults to
    /// `{type:"session_start", reason:"startup"}` (agent-session.ts:389). Replacements are announced
    /// instead by [`Self::install_inner`] with their own reason.
    ///
    /// This is the convenience shape for a host with NOTHING to configure between build and
    /// announcement. A host that applies post-build CLI configuration first (`--name`, `--models`,
    /// `--thinking`) must use [`Self::create_unannounced`] and let its dispatch entry point
    /// announce, or the announcement races ahead of the configuration — see that constructor's
    /// SEAM-033 note.
    pub async fn create(
        factory: Arc<SessionFactory>,
        target: SessionTarget,
    ) -> Result<Arc<Self>, SessionServiceError> {
        let this = Self::create_unannounced(factory, target).await?;
        this.session().await.bind_extensions().await;
        Ok(this)
    }

    /// Build the runtime WITHOUT announcing the initial session — pi's `createAgentSessionRuntime`
    /// verbatim (agent-session-runtime.ts:414-432: it constructs and returns, and never touches
    /// `bindExtensions`).
    ///
    /// SEAM-033 ordering: pi's HOST announces, and it does so only after `main.ts` has finished
    /// configuring the session — `sessionManager.appendSessionInfo(name)` at main.ts:650 and the
    /// `scopedModels` fold into `sessionOptions` at main.ts:742-750 both run strictly BEFORE
    /// `createAgentSessionRuntime` at main.ts:793, and the announcement itself lands later still, in
    /// `runPrintMode`'s `rebindSession()` → `session.bindExtensions(...)` (print-mode.ts:119 → :73 →
    /// agent-session.ts:2250). A host that must apply post-build configuration (`--name`,
    /// `--models`, `--thinking`) therefore builds with THIS constructor, configures, and lets the
    /// dispatch entry point announce; a host with nothing to configure first uses [`Self::create`].
    ///
    /// Announcing too early is observable: a `session_start` handler — the permission gate's policy
    /// refresh, intercom's registration, a subagent's background-run reset — reads session state
    /// that would still be unconfigured, and since print/json is the arm a spawned subagent child
    /// re-execs into, every subagent run inherits whatever it sees.
    ///
    /// SEAM-003: the runtime is returned as an `Arc` because it must hand every session it owns a
    /// `Weak`-backed [`RuntimeActions`] sink, and that `Weak` can only be taken from the `Arc`. The
    /// sink is installed here, BEFORE any announcement, so a `session_start` handler that
    /// immediately calls `ctx.newSession()`/`ctx.reload()` reaches a live host rather than a dead
    /// queue — Pi installs `commandContextActions` as an argument OF `bindExtensions`
    /// (rpc-mode.ts:342-346), so they are bound before the emit at its tail (agent-session.ts:2250).
    pub async fn create_unannounced(
        factory: Arc<SessionFactory>,
        target: SessionTarget,
    ) -> Result<Arc<Self>, SessionServiceError> {
        Self::create_unannounced_at(factory, target, None).await
    }

    /// [`Self::create_unannounced`] with an explicit working directory, i.e.
    /// `SessionFactory::build(target, cwd)` rather than `build(target, None)`.
    ///
    /// The factory's `base_config.cwd` is the one the **process** was launched in, which is the
    /// right default for every front-end that is launched inside the project it serves — the TUI,
    /// print/json, `--mode rpc`. It is the wrong default for a front-end whose peer *names* the
    /// project: ACP's `session/new` carries a `cwd` (gap-analysis 15 `ACP-056`), and building with
    /// `None` silently rooted that session in the editor's launch directory instead — wrong
    /// services cwd, wrong session directory, and a transcript `session/list` could not find under
    /// the cwd the client asked for.
    ///
    /// `Some(cwd)` binds it to both the rebuilt services and, for a `Resume` target, the resumed
    /// manager's own `cwd_override`; see [`SessionFactory::build`].
    pub async fn create_unannounced_at(
        factory: Arc<SessionFactory>,
        target: SessionTarget,
        cwd: Option<std::path::PathBuf>,
    ) -> Result<Arc<Self>, SessionServiceError> {
        let session = factory.build(target, cwd).await?.into_shared();
        let diagnostics = collect_diagnostics(&session);
        let (gen_tx, _rx) = watch::channel(0);
        let this = Arc::new(Self {
            factory,
            inner: RwLock::new(RuntimeInner {
                session: session.clone(),
                generation: 0,
                diagnostics,
            }),
            gen_tx,
            actions: OnceLock::new(),
            before_session_invalidate: RwLock::new(None),
        });
        let actions: Arc<dyn RuntimeActions> = Arc::new(RuntimeHostActions(Arc::downgrade(&this)));
        let _ = this.actions.set(actions.clone());
        session.install_runtime_actions(actions);
        Ok(this)
    }

    /// The active session (cheap `Arc` clone). Re-read after any replacement.
    pub async fn session(&self) -> Arc<AgentSession> {
        self.inner.read().await.session.clone()
    }

    /// The current replacement generation (bumped on every successful switch/fork/new).
    pub async fn generation(&self) -> u64 {
        self.inner.read().await.generation
    }

    /// The build-time diagnostics for the active session (Pi `diagnostics` getter, runtime.ts:109).
    /// Recomputed on every replacement. Empty when the session built cleanly.
    pub async fn diagnostics(&self) -> Vec<RuntimeDiagnostic> {
        self.inner.read().await.diagnostics.clone()
    }

    /// The active session's model-restore fallback warning, re-surfaced at the runtime tier (Pi
    /// `AgentSessionRuntime.modelFallbackMessage` getter, agent-session-runtime.ts:113). `None` when
    /// the resumed model resolved cleanly.
    pub async fn model_fallback_message(&self) -> Option<String> {
        self.inner
            .read()
            .await
            .session
            .model_fallback_message()
            .map(str::to_string)
    }

    /// Observe replacement generations; a change means the active session was swapped and any held
    /// subscription is stale (R-11-021).
    pub fn watch_generation(&self) -> watch::Receiver<u64> {
        self.gen_tx.subscribe()
    }

    /// Register (or, with `None`, clear) the host's [`BeforeSessionInvalidate`] hook — Pi
    /// `setBeforeSessionInvalidate` (agent-session-runtime.ts:129-131).
    ///
    /// The hook runs after the outgoing session's `session_shutdown` handlers finish and before that
    /// session is invalidated, on every teardown path: [`Self::new_session_with`],
    /// [`Self::switch_session_with`], [`Self::fork`], [`Self::import_from_jsonl`], [`Self::reload`]
    /// and [`Self::dispose`].
    ///
    /// This is the ONE lifecycle point a host cannot reconstruct from [`Self::watch_generation`].
    /// The generation watch is an *after-the-fact* notification — cyrup's stand-in for pi's
    /// `setRebindSession`, and the TUI's `rebind_session` is driven by it — so by the time a watcher
    /// wakes, the outgoing session is already invalidated and any component still rendering from its
    /// extension context has already been driven against a dead context. Pi's hook is synchronous
    /// precisely to close that window (`interactive-mode.ts:452` registers
    /// `() => { this.resetExtensionUI(); }` and nothing else).
    ///
    /// Registering replaces any previous hook; pi's setter has the same last-writer-wins shape and
    /// its own test clears it with `setBeforeSessionInvalidate(undefined)`
    /// (test/agent-session-runtime-events.test.ts:205).
    pub async fn set_before_session_invalidate(&self, hook: Option<BeforeSessionInvalidate>) {
        *self.before_session_invalidate.write().await = hook;
    }

    /// Snapshot the registered hook for one teardown. Cloning the `Arc` out (rather than holding the
    /// read guard across the call) keeps a hook that re-enters
    /// [`Self::set_before_session_invalidate`] from deadlocking against its own lock.
    async fn before_invalidate_hook(&self) -> Option<BeforeSessionInvalidate> {
        self.before_session_invalidate.read().await.clone()
    }

    /// Whether a `session_before_*` handler vetoes the replacement (Pi `emitBeforeSwitch`/Fork).
    async fn vetoed(&self, current: &AgentSession, event: HostEvent) -> bool {
        let cancel = CancelToken::new();
        let reduced = current
            .ext_host()
            .dispatcher()
            .dispatch_block_mutate(event, &cancel)
            .await;
        matches!(reduced, Reduced::Blocked { .. })
    }

    /// Tear down `current`, invalidate its subscriptions, install `next`, bump the generation, and
    /// emit `session_start` on the new session (the shared replacement tail).
    async fn install(
        &self,
        next: Arc<AgentSession>,
        reason: &str,
        previous_session_file: Option<String>,
    ) {
        self.install_inner(next, reason, previous_session_file, None)
            .await;
    }

    /// The replacement tail with an optional host pre-start hook run after install but before
    /// `session_start` is emitted (Pi `beforeSessionStart`, runtime.ts:2470).
    async fn install_inner(
        &self,
        next: Arc<AgentSession>,
        reason: &str,
        previous_session_file: Option<String>,
        before_start: Option<Box<dyn FnOnce() + Send>>,
    ) {
        // Tear down the outgoing session: `session_shutdown` to its streams + extensions.
        let new_gen = {
            let g = self.inner.read().await;
            g.generation + 1
        };
        {
            let current = self.session().await;
            // SEAM-164 — the replacement speaks through the mode's effect drain from its first
            // moment. The mode rebinds onto the new session only after the generation bump below,
            // which is after the announcement, so without this a status or title the new
            // session's `session_start` handlers set was dropped: the replacement's host services
            // had no drain yet. pi's `rebindSession` binds the mode's `uiContext` before
            // `bindExtensions` emits `session_start` (`rpc-mode.ts:317-320` @f1b2e77f5). The mode
            // re-attaching the same drain on its rebind is a no-op.
            if let Some(drain) = current.services().host_services.attached_ui_effect_sink() {
                next.services().host_services.set_ui_effect_sink(drain);
            }
            // Pi `teardownCurrent` (agent-session-runtime.ts:167-177): abort+settle, emit
            // `session_shutdown`, run the host's `beforeSessionInvalidate`, THEN invalidate. cyrup's
            // `dispose_with` carries the middle two and fires the hook at pi's exact position (after
            // the extension notify, before `session_cancel`).
            //
            // Pi's `reload` is session-tier and keeps the same `AgentSession` object, so it does not
            // route through `teardownCurrent`; its interactive host instead calls `resetExtensionUI()`
            // by hand at the top of `handleReloadCommand` (interactive-mode.ts:5340). cyrup's
            // `reload` REPLACES the session object through this same tail, so firing the hook here
            // gives a cyrup host the identical net effect from one registration.
            // SEAM-025: pi's `teardownCurrent(reason, targetSessionFile)` — the INCOMING session's
            // file, so an extension's `session_shutdown` handler can name where the session is
            // going (`agent-session-runtime.ts:165`, `:171-174`; every replacement caller supplies
            // it, `:210`/`:239`/`:300`/`:322`/`:341`). Read from the replacement before the
            // outgoing one is torn down.
            let target_session_file = next.session_file().await.map(|p| p.display().to_string());
            current
                .dispose_with(
                    reason,
                    self.before_invalidate_hook().await,
                    target_session_file,
                )
                .await;
            // Invalidate prior subscriptions with a terminal `SessionReplaced` (R-11-021).
            current.notify_replaced(new_gen).await;
        }
        // SEAM-003: hand the REPLACEMENT session the same runtime sink before it is announced, so a
        // `ctx.newSession()` from a command on the new session works exactly as it did on the old
        // one. Pi re-runs `bindExtensions({commandContextActions})` on every rebind
        // (rpc-mode.ts:341-346 `rebindSession`), which is the same guarantee.
        if let Some(actions) = self.actions.get() {
            next.install_runtime_actions(actions.clone());
        }
        // Install + bump generation; recompute the build diagnostics for the new session.
        let diagnostics = collect_diagnostics(&next);
        {
            let mut g = self.inner.write().await;
            g.session = next.clone();
            g.generation = new_gen;
            g.diagnostics = diagnostics;
        }
        let _ = self.gen_tx.send(new_gen);
        // Host pre-start hook (reload only): runs after the new session is installed but before
        // its `session_start` fans out (Pi `beforeSessionStart`, runtime.ts:2470).
        if let Some(hook) = before_start {
            hook();
        }
        // Announce the new session.
        next.emit_session_start(reason, previous_session_file).await;
    }

    /// Start a fresh session in the same cwd (Pi `newSession`, agent-session-runtime.ts:223).
    pub async fn new_session(&self) -> Result<SwitchResult, SessionServiceError> {
        self.new_session_with(NewSessionOptions::default()).await
    }

    /// Start a fresh session in the same cwd, honoring the [`NewSessionOptions`] bag (Pi `newSession`
    /// options, runtime.ts:223-257). `parent_session` is recorded on the new session file.
    pub async fn new_session_with(
        &self,
        options: NewSessionOptions,
    ) -> Result<SwitchResult, SessionServiceError> {
        let current = self.session().await;
        // SEAM-012 — pi's `emitBeforeSwitch("new", targetSessionFile?)`
        // (`agent-session-runtime.ts:133-148` @v0.83.0, called with `"new"` at `:229`). A fresh
        // session has no target file yet, so `targetSessionFile` is genuinely `undefined` here; the
        // load-bearing field is `reason`, which is what lets a gate extension permit a `/new` and
        // deny a `switchSession`. cyrup used to send an empty-string `target_id` and no reason at
        // all, so the two cases were indistinguishable.
        if self
            .vetoed(
                &current,
                HostEvent::SessionBeforeSwitch {
                    reason: "new".to_string(),
                    target_session_file: None,
                },
            )
            .await
        {
            return Ok(SwitchResult { cancelled: true });
        }
        let previous = current
            .session_file()
            .await
            .map(|p| p.display().to_string());
        drop(current);
        let next = self
            .factory
            .build_with_parent(SessionTarget::New, None, options.parent_session)
            .await?
            .into_shared();
        self.install(next, "new", previous).await;
        Ok(SwitchResult { cancelled: false })
    }

    /// Resume a session file, recreating cwd-bound services for its cwd (Pi `switchSession`,
    /// agent-session-runtime.ts:193). Asserts the resumed session's cwd still exists (#42,
    /// `MissingSessionCwd`).
    pub async fn switch_session(
        &self,
        path: impl Into<PathBuf>,
    ) -> Result<SwitchResult, SessionServiceError> {
        self.switch_session_with(path, SwitchSessionOptions::default())
            .await
    }

    /// Resume a session file, honoring the [`SwitchSessionOptions`] bag (Pi `switchSession` options,
    /// runtime.ts:193-220). A `cwd_override` rebinds the resumed session to a caller-supplied cwd
    /// instead of the one derived from the file.
    pub async fn switch_session_with(
        &self,
        path: impl Into<PathBuf>,
        options: SwitchSessionOptions,
    ) -> Result<SwitchResult, SessionServiceError> {
        let path = path.into();
        let current = self.session().await;
        // SEAM-012 — `emitBeforeSwitch("resume", sessionPath)` (`agent-session-runtime.ts:133-148`,
        // called with `"resume"` and the target path at `:199`).
        let target_session_file = Some(path.display().to_string());
        if self
            .vetoed(
                &current,
                HostEvent::SessionBeforeSwitch {
                    reason: "resume".to_string(),
                    target_session_file,
                },
            )
            .await
        {
            return Ok(SwitchResult { cancelled: true });
        }
        // Pre-flight: resolve the effective cwd (override wins, else derived from the file) and
        // assert it still exists BEFORE teardown (Pi `assertSessionCwdExists`, runtime.ts:208).
        let cwd = match options.cwd_override {
            Some(c) => c,
            None => SessionManager::open(&path)?.cwd().to_path_buf(),
        };
        if !cwd.exists() {
            return Err(SessionServiceError::MissingSessionCwd(
                cwd.display().to_string(),
            ));
        }
        let previous = current
            .session_file()
            .await
            .map(|p| p.display().to_string());
        drop(current);
        let next = self
            .factory
            .build(SessionTarget::Resume(path), Some(cwd))
            .await?
            .into_shared();
        self.install(next, "resume", previous).await;
        Ok(SwitchResult { cancelled: false })
    }

    /// Fork at an entry, then switch the runtime to the new branched session (Pi `fork`,
    /// agent-session-runtime.ts:259). `position:"before"` returns the anchor's `selected_text`.
    pub async fn fork(
        &self,
        entry: cyrup_core::EntryId,
        position: ForkPosition,
    ) -> Result<RuntimeForkResult, SessionServiceError> {
        let current = self.session().await;
        // SEAM-012 — pi spreads the whole options bag into the event:
        // `runner.emit({ type: "session_before_fork", entryId, ...options })`
        // (`agent-session-runtime.ts:150-161`), and `options` is `{ position: "before" | "at" }`
        // (`:151`). cyrup passed only the entry id, so a policy that permits a fork AT an entry but
        // denies one BEFORE it was unwritable — the exact distinction the field exists for.
        let veto = self
            .vetoed(
                &current,
                HostEvent::SessionBeforeFork {
                    entry_id: entry.to_string(),
                    position: position.as_str().to_string(),
                },
            )
            .await;
        if veto {
            return Ok(RuntimeForkResult {
                cancelled: true,
                selected_text: None,
            });
        }
        let previous = current
            .session_file()
            .await
            .map(|p| p.display().to_string());
        let session_file = current.session_file().await;
        let cwd = current.services().cwd.clone();

        // SEAM-009 — resolve (and VALIDATE) the anchor against the LIVE session manager BEFORE the
        // persisted/in-memory split, exactly as Pi does: `getEntry(entryId)` +
        // `throw new Error("Invalid entry ID for forking")` at agent-session-runtime.ts:275-283 sit
        // ABOVE the `isPersisted()` branch at :290. Resolving inside the persisted arm (as this used
        // to) meant an unsaved session accepted any entry id, valid or not, and branched at none of
        // them.
        let (target_leaf, selected_text) = current.fork_anchor_live(&entry, position).await?;

        // Mirror Pi (agent-session-runtime.ts:287-350): for a persisted session, open a throwaway
        // manager from the current file, branch it in place at the resolved leaf, and hand THAT
        // manager object to the factory (its on-disk write may still be deferred). For an in-memory
        // session, settle the outgoing run, then branch the LIVE manager and hand it over (Pi
        // reuses `this.session.sessionManager` verbatim, :335-341 @v0.87.1). Only a "fork before
        // the first message" — no anchor at all — is a brand-new empty session, on either path (Pi
        // `newSession(...)`, :291/:335).
        let next = match (&target_leaf, session_file) {
            (Some(leaf), Some(file)) => {
                // SEAM-056 — pi's actionable guard, verbatim and in pi's PLACE: inside the
                // persisted has-target-leaf branch, immediately above `SessionManager.open`
                // (`agent-session-runtime.ts:312-316` @v0.83.0). cyrup defers the first file write
                // until an assistant message exists, so `/fork` or `/clone` on a brand-new session
                // used to surface whatever `SessionManager::open` returned — an IO error naming an
                // internal path, with no remedy — where pi tells the user exactly what to do.
                if !file.exists() {
                    return Err(SessionServiceError::SessionNotSaved);
                }
                let mut mgr = SessionManager::open(&file)?;
                // Reuse the current session file's OWN directory literally (Pi
                // `createBranchedSession`'s `this.sessionDir` reuse, session-manager.ts:1343)
                // — it is already fully resolved, so re-encoding it would nest the branch one
                // level too deep (gap-analysis 05, Finding 1). Falls back to the cwd itself
                // only if the file somehow has no parent.
                let root = file
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| cwd.clone());
                let layout = cyrup_session::SessionLayout::literal(root, cwd);
                mgr.create_branched_session(leaf, &layout)?;
                self.factory.build_from_manager(mgr).await?.into_shared()
            }
            // SEAM-009: the non-persisted branch. The transcript lives ONLY in memory, so the live
            // manager is the sole copy — branch it and carry it into the forked session rather than
            // building an empty `SessionTarget::New` and losing the whole conversation.
            //
            // The three steps are ordered as pi's are since v0.85.0 (#8937, SEAM-130):
            // `await this.teardownCurrent("fork", …)` settles the outgoing run FIRST, and only then
            // is the live manager branched (agent-session-runtime.ts:335-341 @v0.87.1). Everything
            // the aborted turn appends while it settles is therefore a descendant of the fork
            // point and stays out of the fork. `take_manager` comes last because
            // `build_from_manager` takes the manager BY VALUE, and it is safe only once nothing is
            // still writing to it.
            (Some(leaf), None) => {
                current.abort_and_settle().await;
                current.branch_live_manager(leaf).await?;
                let mgr = current.take_manager().await?;
                self.factory.build_from_manager(mgr).await?.into_shared()
            }
            // Fork before the first message: a brand-new session (both persistence modes) — and it
            // records the outgoing file as its PARENT, because both of pi's no-leaf branches do:
            // `sessionManager.newSession({ parentSession: … })` at `agent-session-runtime.ts:298`
            // (persisted, before `teardownCurrent`) and `:338` (in-memory, after it since v0.85.0's
            // #8937) @v0.87.1. Without it the session tree loses the edge back to the
            // session that was forked, silently — the fork still reports `cancelled:false`.
            // SEAM-049. `previous` is the same value pi passes, already bound above for the
            // `session_start{reason:"fork"}` event.
            (None, _) => self
                .factory
                .build_with_parent(SessionTarget::New, None, previous.clone())
                .await?
                .into_shared(),
        };
        drop(current);
        self.install(next, "fork", previous).await;
        Ok(RuntimeForkResult {
            cancelled: false,
            selected_text,
        })
    }

    /// Import a session JSONL file and switch the runtime to it (Pi `importFromJsonl`,
    /// agent-session-runtime.ts:353-388). The file is copied into the ACTIVE session's own session
    /// directory (Pi `sessionManager.getSessionDir()`, :367 — the per-cwd dir, not the root), the
    /// `session_before_switch` veto is offered, the imported session's cwd is asserted to exist, and
    /// the runtime is replaced via the standard teardown→install protocol. Errors with
    /// [`SessionServiceError::ImportFileNotFound`] when the source path does not exist.
    pub async fn import_from_jsonl(
        &self,
        input_path: impl Into<PathBuf>,
        cwd_override: Option<PathBuf>,
    ) -> Result<SwitchResult, SessionServiceError> {
        let resolved = input_path.into();
        if !resolved.exists() {
            return Err(SessionServiceError::ImportFileNotFound(
                resolved.display().to_string(),
            ));
        }
        // Pi copies into `this.session.sessionManager.getSessionDir()`
        // (agent-session-runtime.ts:367) — the LIVE manager's OWN directory, which in the default
        // layout is the per-cwd `<root>/--<enc-cwd>--` (`getDefaultSessionDirPath`,
        // session-manager.ts:484,999-1000) and only equals the sessions root when `--session-dir`
        // pinned it there. Copying into the root instead would make the imported session invisible
        // to every listing path: `listing::list` scans `layout.dir()` (listing.rs:43-45) and
        // `list_all` only descends into the per-project subdirectories (listing.rs:76-83).
        //
        // cyrup's `SessionManager` does not retain its `SessionLayout`, so the live session's
        // directory is read off its own file — identical by construction on both sides: a created
        // session's file is `layout.dir()/<ts>_<uuid>.jsonl`, and an opened one derives its dir from
        // exactly that parent (Pi `SessionManager.open`, session-manager.ts:1548).
        let current = self.session().await;
        let current_file = current.session_file().await;
        let session_dir = match current_file.as_deref().and_then(Path::parent) {
            Some(dir) => dir.to_path_buf(),
            // A non-persisted session has no file to read a directory off (Pi's in-memory manager
            // still carries one); fall back to the factory's configured sessions dir.
            None => self.factory.session_dir(),
        };
        std::fs::create_dir_all(&session_dir)
            .map_err(|e| SessionServiceError::Io(e.to_string()))?;
        let file_name = resolved.file_name().ok_or_else(|| {
            SessionServiceError::ImportFileNotFound(resolved.display().to_string())
        })?;
        // SEAM-122 — never overwrite a stored session. Pi (`agent-session-runtime.ts:372-380`
        // @v0.87.1, since v0.85.0) keeps the basename only when the source IS the stored file;
        // otherwise it probes `name-1.ext`, `name-2.ext`, … until one is free, BEFORE the veto, so
        // `session_before_switch` names the path actually used. `fs::copy` onto an existing stored
        // session truncated it and replaced its transcript with the (usually older) import.
        let mut destination = session_dir.join(file_name);
        let source_already_stored = cyrup_core::real_path::canonicalize(&destination)
            .ok()
            .is_some_and(|d| Some(d) == cyrup_core::real_path::canonicalize(&resolved).ok());
        if !source_already_stored {
            destination = free_import_destination(&session_dir, Path::new(file_name));
        }

        // SEAM-012 — an import lands as a RESUME of the copied file (pi's `importFromJsonl` ends in
        // the same replace-and-announce protocol as `switchSession`,
        // `agent-session-runtime.ts:353-388`), so the reason is `"resume"` and the target is the
        // destination path.
        let target_session_file = Some(destination.display().to_string());
        if self
            .vetoed(
                &current,
                HostEvent::SessionBeforeSwitch {
                    reason: "resume".to_string(),
                    target_session_file,
                },
            )
            .await
        {
            return Ok(SwitchResult { cancelled: true });
        }
        let previous = current_file.map(|p| p.display().to_string());
        drop(current);

        // Copy the source into the sessions dir (skip when it is already the destination). Pi
        // copies with `COPYFILE_EXCL` (`:389`): `create_new` is that flag, so a file that appeared
        // at the chosen name since the probe fails the import instead of being truncated.
        if !source_already_stored {
            copy_exclusive(&resolved, &destination)
                .map_err(|e| SessionServiceError::Io(e.to_string()))?;
        }

        // Resolve the imported session's cwd and assert it still exists BEFORE teardown (#42).
        let cwd = match cwd_override {
            Some(c) => c,
            None => SessionManager::open(&destination)?.cwd().to_path_buf(),
        };
        if !cwd.exists() {
            return Err(SessionServiceError::MissingSessionCwd(
                cwd.display().to_string(),
            ));
        }
        let next = self
            .factory
            .build(SessionTarget::Resume(destination), Some(cwd))
            .await?
            .into_shared();
        self.install(next, "resume", previous).await;
        Ok(SwitchResult { cancelled: false })
    }

    /// Reload the active session in place (Pi `reload`, agent-session.ts:2451): re-emit
    /// `session_shutdown{reload}`, rebuild the session via the factory — which re-loads settings,
    /// re-discovers resources, re-derives the system prompt, and resets the provider — then re-emit
    /// `session_start{reload}`. A persisted session is rebuilt by re-opening its file (preserving the
    /// transcript); an in-memory session has no file to re-open and is rebuilt fresh. `before_start`
    /// runs after the rebuild is installed but before `session_start` fans out (Pi
    /// `options.beforeSessionStart`, agent-session.ts:2470). The generation bumps (held subscriptions
    /// re-subscribe, R-11-021).
    pub async fn reload(
        &self,
        before_start: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), SessionServiceError> {
        let current = self.session().await;
        let previous = current
            .session_file()
            .await
            .map(|p| p.display().to_string());
        // Derive the current target so the rebuild re-opens the SAME session (a persisted file is
        // resumed; an ephemeral session has nothing to re-open).
        let target = match current.session_file().await {
            Some(file) => SessionTarget::Resume(file),
            None => SessionTarget::New,
        };
        let cwd = current.services().cwd.clone();
        // pi `previousDefaultTools`, read before the settings reload (`agent-session.ts:3672`
        // @v1.1.0). The rebuilt session starts from its transcript's loadout (or, unpersisted, from
        // the setting itself), so the names the reloaded setting newly adds are activated on it
        // before `session_start{reload}`, as pi's `_buildRuntime` does with `addedDefaultTools`.
        let previous_default_tools = current.reload_default_tools();
        // SEAM-159 — and pi's `getActiveToolNames()` (`:3682-3684`), the live set: a tool switched
        // on or off since the last run is not in the transcript the rebuild resumes.
        let live_active_tools = current.active_tool_names();
        drop(current);
        let next = self
            .factory
            .build_for_reload(target, Some(cwd))
            .await?
            .into_shared();
        next.restore_live_tools(&live_active_tools).await;
        next.activate_added_default_tools(&previous_default_tools)
            .await;
        self.install_inner(next, "reload", previous, before_start)
            .await;
        Ok(())
    }

    /// Dispose the runtime (Pi `dispose`, agent-session-runtime.ts:390): `session_shutdown{quit}` +
    /// dispose the active session. The runtime is unusable afterward.
    ///
    /// Pi's `dispose` repeats `teardownCurrent`'s tail verbatim — `emitSessionShutdownEvent(…quit);
    /// this.beforeSessionInvalidate?.(); this.session.dispose();` (agent-session-runtime.ts:398-404)
    /// — so the registered hook fires on quit exactly as it does on a replacement.
    pub async fn dispose(&self) {
        let hook = self.before_invalidate_hook().await;
        // A plain quit is not a replacement, so pi passes no `targetSessionFile`
        // (`agent-session-runtime.ts:398-405` calls `emitSessionShutdownEvent` with `{type, reason:
        // "quit"}` and nothing else).
        self.session().await.dispose_with("quit", hook, None).await;
    }

    /// The factory's base cwd.
    pub fn cwd(&self) -> &Path {
        self.factory.cwd()
    }
}

/// The first of `<dir>/<file>`, `<dir>/<stem>-1<.ext>`, `<dir>/<stem>-2<.ext>`, … that does not
/// exist (SEAM-122; pi's `parse(destinationPath)` + `existsSync` loop,
/// `agent-session-runtime.ts:374-379` @v0.87.1). `file_stem`/`extension` split exactly as Node's
/// `path.parse` does for the names that matter here: `a.b.jsonl` → `a.b` + `.jsonl`, and a dotfile
/// or extensionless name keeps its whole name as the stem.
fn free_import_destination(dir: &Path, file: &Path) -> PathBuf {
    let mut candidate = dir.join(file);
    let stem = file.file_stem().unwrap_or(file.as_os_str());
    let ext = file.extension();
    let mut suffix: u64 = 1;
    while candidate.exists() {
        let mut name = stem.to_os_string();
        name.push(format!("-{suffix}"));
        if let Some(ext) = ext {
            name.push(".");
            name.push(ext);
        }
        candidate = dir.join(name);
        suffix += 1;
    }
    candidate
}

/// Copy `src` to a `dst` that must not exist yet — Node's `copyFileSync(src, dst, COPYFILE_EXCL)`.
fn copy_exclusive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut from = std::fs::File::open(src)?;
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    std::io::copy(&mut from, &mut to)?;
    to.sync_all()
}
