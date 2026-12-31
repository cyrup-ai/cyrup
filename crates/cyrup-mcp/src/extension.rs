//! The `NativeExtension` impl and the construction gate — `index.ts` (13a; MCP-001, MCP-008,
//! MCP-009, MCP-011, MCP-013, MCP-014).
//!
//! Upstream, `index.ts`'s `createMcpAdapter(options)` clones the programmatic config at factory
//! time and again per call, returns `mcpAdapter(pi)`, and `export default createMcpAdapter()` is
//! what pi's loader invokes; `package.json` declares
//! `"pi": {"extensions": ["./index.ts"], "skills": ["./skills"]}`. Here that is
//! [`mcp_extension_for_env`] plus `SessionFactory::with_native_extension` at the three session-build
//! arms of `crates/cyrup/src/main.rs`.
//!
//! # Why the state lives on the struct
//!
//! In pi, `lifecycleGeneration`, `currentOwner`, `currentOAuthRuntime`, `state`, `initPromise`,
//! `registeredDirectTools`, `fallbackDeactivatedTools`, `registeredPromptCommands`,
//! `proxyToolRegistered`, `proxyToolDescription` and `directToolsFrozen` are **closure variables of
//! a factory that runs once per process**. cyrup re-runs `init()` on the *same*
//! `Arc<dyn NativeExtension>` for every session build, so those variables become fields here and
//! survive re-`init` exactly as upstream's closure variables survive `session_start`.
//!
//! One consequence must be handled explicitly (MCP-014): because the *registry* is fresh on every
//! build but the fingerprint map is not, `init()` must register **every** tool while still updating
//! the fingerprints. The fingerprint diff (MCP-036) suppresses re-registration only *within* a
//! session, never across an `init()`.
//!
//! # The division of labour across the four entry points
//!
//! * **`init()` performs registration only** — read the config and the cache, register the tools,
//!   commands, renderers and the flag, subscribe, spawn the pre-warm task. **No teardown of a
//!   previous generation.**
//! * **`on_event(SessionShutdown)` is the only teardown point**, and it is where the metadata flush
//!   lives.
//! * **`on_event(SessionStart)` is the generation bump** and builds the new runtime.
//! * **`on_event(Input)` gates the turn** on one keep-alive convergence pass — `index.ts:489-511`,
//!   added upstream by `48799fa` after 13a was written. It owns no state and bumps nothing; it only
//!   spends time, so that the turn about to be built sees a current tool catalog.
//!
//! Putting teardown in `init()` would kill generation N's MCP children before N's own shutdown
//! flush ran — and if the build then failed, generation N would stay live with a torn-down MCP
//! runtime and no path back.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use cyrup_core::ExtensionId;
use cyrup_ext::native::{HostCtx, InitApi, NativeExtension};
use cyrup_ext::{ExtError, HookOutcome, HostEvent};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;

use crate::config::McpConfig;
use crate::dirs::McpDirs;
use crate::errors::McpError;
use crate::owner::McpRuntimeOwner;
use crate::registration::{RegisteredSurface, ToolDispatch};
use crate::state::McpState;

/// The literal, stable extension id every registration, log and diagnostic surface refers to.
pub const EXTENSION_ID: &str = "mcp";

/// The `initializeMcp` future of one build, memoised as a `Shared` so every joiner sees the same
/// outcome.
pub type InitTask = Shared<BoxFuture<'static, Result<Arc<McpState>, Arc<McpError>>>>;

/// One in-flight `initializeMcp`, memoised so a second `SessionStart` within the same generation
/// joins it rather than starting a rival build, together with the two signals its waits end on.
///
/// Held as `Arc<Build>` so `startInitialization`'s third staleness check — *"a second
/// initialization has superseded this one within the same generation"* — is an **identity**
/// comparison (`Arc::ptr_eq`), not a value comparison. Dropping that check silently permits a
/// double commit within one generation (MCP-011).
pub struct Build {
    /// The build itself, driven by the task [`McpExtension::start_initialization`] spawns.
    future: InitTask,
    /// What that driver did with the build once it resolved. A wait for the commit ends on this
    /// rather than on a timer it re-reads the slots under: it used to poll `proxy_ctx` for 200 ms
    /// in one place and the cleared memo for 5 s in another, two bounds that were about the commit
    /// tail and derived from nothing in it (MCP-631).
    settled: tokio::sync::watch::Sender<BuildState>,
    /// The startup pass, server by server — what the first prompt and a script wait on (MCP-629,
    /// MCP-628).
    startup: Arc<crate::startup::StartupPass>,
}

/// What became of one [`Build`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BuildState {
    /// Still building, or committing.
    Running,
    /// Committed: the state, the proxy context and the tools are installed.
    Committed,
    /// `initializeMcp` rejected, with this message.
    Failed(String),
    /// It resolved but was not committed — a newer build or generation superseded it.
    Superseded,
}

impl Build {
    fn new(future: InitTask, startup: Arc<crate::startup::StartupPass>) -> Self {
        Self {
            future,
            settled: tokio::sync::watch::Sender::new(BuildState::Running),
            startup,
        }
    }

    /// A build whose future is `future` and that nothing drives. A test sets its outcome itself.
    #[cfg(test)]
    pub(crate) fn detached(future: InitTask) -> Arc<Self> {
        Arc::new(Self::new(
            future,
            Arc::new(crate::startup::StartupPass::new()),
        ))
    }

    /// The startup pass this build reports to.
    #[must_use]
    pub fn startup(&self) -> &crate::startup::StartupPass {
        &self.startup
    }

    /// Record what became of the build. Only the first outcome counts. Its startup pass ends with
    /// it, so a wait for the build and a wait for its servers end together.
    pub(crate) fn settle(&self, outcome: BuildState) {
        self.settled.send_if_modified(|state| {
            let first = *state == BuildState::Running && outcome != BuildState::Running;
            if first {
                *state = outcome;
            }
            first
        });
        self.startup.finish();
    }

    /// Whether a newer build of the same session replaced this one before it committed (MCP-641).
    pub(crate) fn is_superseded(&self) -> bool {
        *self.settled.borrow() == BuildState::Superseded
    }

    /// Wait until the build has been committed, failed or been superseded.
    ///
    /// No bound: the build is bounded by its own stages (each server's connect by its
    /// `requestTimeoutMs`, a `!command` secret by its 10 s, a sign-in by its callback timeout). A
    /// caller that has a deadline or a cancel of its own races this future against it.
    pub(crate) async fn settled(&self) -> BuildState {
        let mut settled = self.settled.subscribe();
        // The sender lives in `self`, which this future borrows, so the channel cannot close.
        settled
            .wait_for(|state| *state != BuildState::Running)
            .await
            .map_or(BuildState::Superseded, |state| state.clone())
    }
}

/// Settles a build its driver did not: a commit tail that panicked, or a driver dropped by a
/// runtime shutting down. Without it a wait on the build would wait for an outcome nobody sends.
struct DriverGuard(Arc<Build>);

impl Drop for DriverGuard {
    fn drop(&mut self) {
        self.0.settle(BuildState::Failed(
            "MCP initialization ended without a result".to_string(),
        ));
    }
}

/// `startInitialization(..., "stale_session_start")` (`index.ts:405`) — the
/// [`crate::lifecycle::shutdown_state`] reason a build that lost its generation is torn down under.
///
/// A sibling of [`crate::lifecycle::SESSION_RESTART_STATE_REASON`] and
/// [`crate::lifecycle::SESSION_SHUTDOWN_STATE_REASON`], and it lives here rather than beside them
/// because it names a state this file — not `lifecycle.rs` — is the only producer of: a runtime that
/// was built and then never committed. `shutdown_state` takes `&'static str`, so the literal has to
/// be a const somewhere.
pub const STALE_SESSION_START_STATE_REASON: &str = "stale_session_start";

/// The MCP adapter as one native extension.
pub struct McpExtension {
    id: ExtensionId,
    /// `<agent_dir>` + the session cwd, resolved by the binary before construction. `init()`
    /// carries no `HostCtx`, so both must be threaded in explicitly — the same reason
    /// `cyrup_ext_subagents::extension::SubagentsExtension` captures its `cwd` at construction.
    dirs: McpDirs,
    /// `createMcpAdapter(options).config` — a caller-supplied configuration that replaces
    /// discovery. Cloned per use, so a caller cannot mutate a live runtime through it.
    programmatic_config: Option<McpConfig>,
    /// The live capability backend, stashed by [`NativeExtension::set_host_services`], which the
    /// builder calls **before** `init`. That ordering is what makes an `init`-spawned background
    /// task legitimate: it already holds the backend and observes the later manager / UI / inject
    /// attachments through the `Arc`'s interior mutability.
    host_services: Arc<cyrup_ext::host::HostServicesSlot>,
    /// `lifecycleGeneration`. Bumped on every `SessionStart` and every `SessionShutdown`; every
    /// asynchronous continuation re-checks it before writing anywhere.
    generation: AtomicU64,
    /// `currentOwner` — the live generation's ownership token.
    owner: Mutex<Option<Arc<McpRuntimeOwner>>>,
    /// `currentOAuthRuntime` — the live generation's OAuth flow registry.
    ///
    /// Held here, and not merely inside [`McpState`], because it must outlive a build that never
    /// commits: [`crate::oauth::create_oauth_runtime`] inserts the runtime's id into a
    /// **process-global** live-runtime set and only [`crate::oauth::shutdown_oauth`] removes it and
    /// drops the shared loopback listener. A generation whose `initializeMcp` rejected has no state
    /// to reach the runtime through, so without this slot every failed or superseded session start
    /// would leak one live-runtime id for the life of the process.
    ///
    /// It is also what makes [`crate::lifecycle::PreviousGeneration::oauth`] reachable from the two
    /// session handlers — the field that snapshot type has always been shaped for.
    oauth_runtime: Mutex<Option<Arc<crate::state::OAuthRuntime>>>,
    /// `state` — the committed runtime, or `None` between generations.
    state: Mutex<Option<Arc<McpState>>>,
    /// `initPromise` — the in-flight build, if any.
    init_task: Mutex<Option<Arc<Build>>>,
    /// `waitedForStartup` — whether the first prompt of this session has had its turn at waiting
    /// for the build. Reset by the session start.
    waited_for_startup: AtomicBool,
    /// How long a `codemode` or `tool_search` call waits for the build: [`TOOL_CALL_WAIT`], except in
    /// a test that cannot wait two minutes.
    tool_call_wait: std::time::Duration,
    /// [CYRUP-DELTA] The servers of one build that a `codemode` or `tool_search` call has already
    /// waited the whole [`TOOL_CALL_WAIT`] for without them settling. Later calls do not wait for
    /// them again: a server that did not answer in two minutes did not answer in the minute after,
    /// and every script would otherwise pay the two minutes again, for as long as the server stayed
    /// silent. Weak, so that a dead generation's build is not kept alive by the record of having
    /// waited for it.
    stalled_servers: Mutex<Option<(std::sync::Weak<Build>, std::collections::BTreeSet<String>)>>,
    /// The servers each `codemode` or `tool_search` call went ahead without, from its `tool_call`
    /// to its `tool_result` (MCP-628).
    still_connecting: Mutex<std::collections::HashMap<cyrup_core::ToolCallId, Vec<String>>>,
    /// `registeredDirectTools` — tool name to fingerprint, surviving re-`init` (MCP-036).
    registered_direct_tools: Mutex<IndexMap<String, String>>,
    /// `lazyDirectTools` and `deferredToolDefinitions` — the search-mode tools registered by the
    /// last pass, surviving re-`init`. `mcp({ search })` loads a match only when it is in here, and
    /// a tool that leaves it is registered again as `hidden`.
    lazy_direct_tools: Mutex<IndexMap<String, crate::registration::LazyToolRecord>>,
    /// `registeredPromptCommands` — the prompt-command dedup set, surviving re-`init`.
    registered_prompt_commands: Mutex<IndexMap<String, String>>,
    /// `fallbackDeactivatedTools` — tools removed through the `setActiveTools` fallback because
    /// cyrup, like upstream's own documented no-`unregisterTool` branch, cannot unregister.
    fallback_deactivated_tools: Mutex<Vec<String>>,
    /// `proxyToolDescription` — the last description the proxy tool was registered with, so an
    /// unchanged description does not re-register and invalidate the prompt cache.
    proxy_tool_description: Mutex<Option<String>>,
    /// `directToolsFrozen` — set once `settings.freezeDirectTools` has taken effect after the
    /// initial sync. Once frozen, reconnects never rebuild the system prompt.
    direct_tools_frozen: AtomicBool,
    /// The executor slot every tool registered by the CURRENT `init` pass reads
    /// ([`RegisteredSurface::dispatch`]). `init` mints a fresh [`ToolDispatch`] per pass, hands it
    /// to every `DirectTool` / `ProxyTool` it registers, and stashes the same `Arc` here — without
    /// which the runtime has no reachable handle to install [`crate::registration::McpToolDispatch`]
    /// into and every registered MCP tool would answer `MCP not initialized` forever (MCP-214).
    dispatch: Mutex<Option<Arc<ToolDispatch>>>,
    /// The post-`init` registration handle (HA-1 / MCP-037), stashed the same way
    /// [`Self::set_host_services`] stashes its backend. `None` on a host that never bound one
    /// (a test harness constructing the extension directly), which every caller treats as
    /// "the surface is whatever `init` registered" — the pre-HA-1 behaviour, degraded gracefully.
    late_registrar: Mutex<Option<Arc<dyn cyrup_ext::LateRegistrar>>>,
    /// A `Weak` to this extension, bound by [`Self::into_arc`] — which is construction itself, not
    /// a step a caller can forget. Every `Arc<McpExtension>` in the tree comes through it.
    ///
    /// The `onToolMetadataUpdated` listener lives in [`McpState`], which this extension owns, so
    /// the listener cannot hold a STRONG handle without cycling. It cannot take one from its
    /// caller either: every construction site coerces to `Arc<dyn NativeExtension>` in the same
    /// expression that builds the `Arc`, and every holder downstream — including
    /// `crates/cyrup/src/main.rs` — has only the trait object, which does not downcast back.
    /// Binding the `Weak` at construction is what makes [`Self::install_surface_sync`] callable.
    self_weak: OnceLock<std::sync::Weak<McpExtension>>,
    /// This generation's [`crate::proxy::ProxyCtx`], built over the one production
    /// [`crate::proxy::ProxyEnv`] by [`Self::install_runtime_env`] and read by the dispatcher
    /// (MCP-214). `None` until the commit tail installs it, because the env holds the committed
    /// state and so cannot exist before the commit.
    proxy_ctx: Mutex<Option<Arc<crate::proxy::ProxyCtx>>>,
    /// `resolveMcpToolRenderOptions(settings)`, resolved **once, at load**, from the same early
    /// config `init` registered the surface from (MCP-238).
    ///
    /// Upstream resolves it at `installMcpAdapter` time and closes over the result, so
    /// `toolResultRendering` and `collapsedResultLines` are frozen for the session: a transcript
    /// whose rows changed shape halfway through because the user edited `mcp.json` would be a
    /// port defect, not a feature. Re-resolved on each `init` — i.e. once per generation — which is
    /// exactly upstream's "once per adapter install".
    render_options: Mutex<crate::renderers::McpToolRenderOptions>,
    /// The home directory the six-source ladder's three tool-agnostic global rungs
    /// (`~/.config/mcp/mcp.json`, `~/.agents/mcp.json`, `~/.agents/mcp/mcp.json`) and all seven
    /// import families resolve against. `None` ⇒ [`crate::config::home_dir`], which is production.
    ///
    /// This is a *field* for the same reason [`crate::config::ConfigContext::home`] is: edition 2024
    /// made `std::env::set_var` `unsafe` and std's own conclusion is that a multithreaded program
    /// must not call it at all, so `CYRUP_HOME` is unusable from an in-process test. Without this
    /// seam, `MCP-001`'s cyrup-it proof would read the developer's real `~/.config/mcp/mcp.json`
    /// and its result would be a property of the machine rather than of the port.
    home: Option<PathBuf>,
    /// The credential vault each generation authenticates through, forwarded to
    /// [`crate::runtime::InitializeOptions::auth_store`]. `None` — production — lets
    /// `initialize_mcp` build the real one.
    ///
    /// A field for exactly the reason [`Self::home`] is: the backend selector is an environment
    /// switch and `std::env::set_var` is unusable in-process. See
    /// [`crate::runtime::InitializeOptions::auth_store`] for what is unprovable without it.
    auth_store: Option<crate::credentials::McpAuthStore>,
    /// The browser launcher `/mcp-auth`'s flow hands the authorization URL to, when something other
    /// than [`crate::oauth::OpenerLauncher`] is wanted. `None` means the production default.
    ///
    /// [`crate::oauth::NoopLauncher`] has existed since the flow was written, documented "for
    /// headless hosts and tests", and nothing could reach it: `AuthenticateOptions::launcher`
    /// defaults to `OpenerLauncher` and no caller ever set the field. This is the seam that was
    /// missing, not the launcher.
    browser_launcher: Option<Arc<dyn crate::oauth::BrowserLauncher>>,
    /// Named on the command line by `-e builtin:mcp` (EXT-094); see
    /// [`Self::loaded_explicitly`].
    explicit: bool,
}

/// The tools whose calls wait for the servers still starting (`isCodemodeTool` and
/// `isToolSearchTool` in `pi.on("tool_call")`, `extensions/mcp/index.ts` @v1.0.4). Matched by name:
/// `codemode` and `tool_search` are the names their built-in extensions register under.
const CODEMODE_TOOL: &str = "codemode";
const TOOL_SEARCH_TOOL: &str = "tool_search";

/// How long a `codemode` or `tool_search` call waits for the servers it needs to connect.
///
/// [CYRUP-DELTA] Upstream's `waitForServers` is unbounded: it ends when the `ready` promise of
/// every server the call needs settles, which each connection's own timeouts bound
/// (`extensions/mcp/index.ts:563-576` @v1.0.4). The wait here is on the same per-server signals
/// ([`crate::startup::StartupPass`]), and a server's connect is bounded too, but a project-server
/// trust dialog or an OAuth sign-in inside the build can outlast any connect timeout, so a script
/// is not held past two minutes for one. A script with a shorter `timeout_ms` waits at most that.
const TOOL_CALL_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// What is said when a wait for the servers ends before they have connected (`index.ts:1056`
/// @v1.0.4).
const STILL_CONNECTING_NOTICE: &str =
    "MCP servers are still connecting; their tools become available once connected.";

/// How long a `session_start` may spend shutting the previous session's servers down before it
/// starts the new session's build.
///
/// What the teardown waits on, in order. The previous generation's connects are aborted, and each
/// ends at its next look at its attempt's signal; every stage looks, the OAuth token lookup
/// included, which is raced against the attempt as upstream's OAuth fetches are
/// (`createAuthProvider`, `server-manager.ts`). A keyring read already under way finishes on its
/// blocking thread, but nothing waits for it. A connect the abort caught after its handshake closes
/// what it had built, and then the live connections close together: an HTTP session's `DELETE`
/// under rmcp's 5 s (`SESSION_CLEANUP_TIMEOUT`, `transport/streamable_http_client.rs:35`) and a
/// stdio child's exit under its 3 s before the kill ([`crate::stdio_child::MAX_WAIT_ON_DROP`],
/// rmcp's `MAX_WAIT_ON_DROP_SECS`). So the closing takes at most 10 s.
///
/// The 35 s is a ceiling over those 10 s, not a sum of bounds; the margin covers what nothing here
/// bounds, the metadata and trace flushes that write to disk. A teardown that outlives it costs the
/// new session its servers rather than holding its start without end.
const PREVIOUS_GENERATION_TEARDOWN: std::time::Duration = std::time::Duration::from_secs(35);

/// How many calls' still-connecting notes are kept at once (see `McpExtension::remember_note`).
const STILL_CONNECTING_NOTES: usize = 64;

/// How long the first prompt waits for the servers whose tools it declares and that are still
/// being discovered.
///
/// pi's built-in MCP extension holds the first prompt for those servers for at most
/// `startupWaitMs`, default 10 000 (`extensions/mcp/index.ts:93`, `:1040-1058` @v1.0.4), so that
/// their tools are in the first request; the adapter's own `input` handler waited 30 s
/// ([`crate::proxy::INIT_WAIT_TIMEOUT_MS`]) on the whole build. This is pi's: per server, and the
/// user is waiting at the prompt. A server slower than this is waited for by the script or search
/// that needs it ([`TOOL_CALL_WAIT`]).
const FIRST_PROMPT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The time a `codemode` script's MCP wait took out of its `timeout_ms` (MCP-628).
///
/// [CYRUP-DELTA, upward] The wait for the servers a script names runs before the script, in this
/// `tool_call` hook, and the script's own deadline is armed when it starts, so the two used to be
/// separate budgets and a script that asked for three seconds could take six. pi charges nothing
/// either, but its script has no deadline unless it asks for one
/// (`timeoutMs ?? Number.POSITIVE_INFINITY`, `extensions/codemode/execute.ts:427` @v1.0.4). Here `timeout_ms` is the whole budget: the wait is
/// bounded by it, and what the wait took is taken off the deadline the script starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptBudget {
    /// The script sets no `timeout_ms`. Its default limits are its own running time and 30 minutes
    /// in all; the wait is not charged to them, because writing a `timeout_ms` into a script that
    /// set none would replace both limits.
    Default,
    /// The script's `timeout_ms`.
    Limit(std::time::Duration),
}

impl ScriptBudget {
    /// The budget of `code`, or `None` when the source does not parse — the `codemode` tool
    /// refuses it at once, so there is nothing to wait for.
    fn of(code: &str) -> Option<Self> {
        let parsed = cyrup_codemode::source::parse_codemode_source(code).ok()?;
        Some(parsed.options.timeout_ms.map_or(Self::Default, |ms| {
            Self::Limit(std::time::Duration::from_millis(ms))
        }))
    }

    /// How long the wait may take: [`TOOL_CALL_WAIT`], or the script's own limit when shorter.
    fn wait_bound(self, bound: std::time::Duration) -> std::time::Duration {
        match self {
            Self::Default => bound,
            Self::Limit(limit) => bound.min(limit),
        }
    }
}

/// The `codemode` source after a wait of `waited`: the same script with `timeout_ms` set to what is
/// left of it, or `None` when nothing is charged. `Err` carries the limit the wait used up.
fn charge_script(
    code: &str,
    budget: ScriptBudget,
    waited: std::time::Duration,
) -> Result<Option<String>, std::time::Duration> {
    let ScriptBudget::Limit(limit) = budget else {
        return Ok(None);
    };
    // Whole milliseconds of the wait, rounded down: a wait that found every server ready took
    // microseconds, and charging it a millisecond would rewrite every script, and refuse one that
    // asked for a single millisecond, for a wait that did not happen. `timeout_ms` is whole
    // milliseconds, so `limit` is too.
    let waited_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
    if waited_ms == 0 {
        return Ok(None);
    }
    let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    let left_ms = limit_ms.saturating_sub(waited_ms);
    if left_ms == 0 {
        return Err(limit);
    }
    Ok(cyrup_codemode::source::with_timeout_ms(code, left_ms))
}

/// What a `codemode` or `tool_search` call is told about the servers it needed and did not get.
///
/// [CYRUP-DELTA, upward] pi says it with `ctx.ui.notify` only, which a `-p` run never shows and the
/// model never reads; here the call's own result says it, in every mode.
fn still_connecting_note(servers: &[String]) -> String {
    let named = servers
        .iter()
        .map(|server| format!("\"{server}\""))
        .collect::<Vec<_>>()
        .join(", ");
    match servers {
        [_] => format!(
            "MCP server {named} is still connecting; its tools were not available to this call."
        ),
        _ => format!(
            "MCP servers {named} are still connecting; their tools were not available to this call."
        ),
    }
}

/// `\bword\b` over `code`: `word` with no identifier character on either side.
fn contains_word(code: &str, word: &str) -> bool {
    let is_word_char = |c: char| c.is_ascii_alphanumeric() || c == '_';
    code.match_indices(word).any(|(at, _)| {
        let before = code.get(..at).and_then(|head| head.chars().next_back());
        let after = code
            .get(at + word.len()..)
            .and_then(|tail| tail.chars().next());
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

/// Whether a codemode script needs `server`: it names the server's namespace, or searches,
/// enumerates or describes tools or namespaces, which may name the server in other forms
/// (`scriptNeedsServer`, `extensions/mcp/index.ts` @v1.0.4).
///
/// [CYRUP-DELTA] A tool here is named by the configured `toolPrefix` (`fx_echo`), not only as
/// `mcp__<server>__<tool>`, so the formatted prefix counts as naming the server too, in the form a
/// script writes it: a script calls a tool by its codemode identifier, in which every character an
/// identifier cannot hold is `_` (`tools.my_docs_find` for server `my-docs`). With prefixes off a
/// tool name says nothing about its server, and the script is assumed to need it.
fn script_needs_server(code: &str, server: &str, prefix: crate::config::ToolPrefix) -> bool {
    const DISCOVERY: [&str; 4] = [
        "searchTools",
        "describeNamespace",
        "describeTool",
        "ALL_TOOLS",
    ];
    if DISCOVERY.iter().any(|word| contains_word(code, word)) {
        return true;
    }
    if code.contains(&format!("mcp__{}", server.replace('-', "_"))) {
        return true;
    }
    let prefix = crate::registration::server_prefix(server, prefix);
    if prefix.is_empty() {
        return true;
    }
    let identifier = cyrup_codemode::identifier::to_codemode_identifier(&prefix);
    code.contains(&prefix) || code.contains(identifier.as_str())
}

impl McpExtension {
    /// `syncToolSurface` (MCP-036 / MCP-043) — re-resolve the surface and register what CHANGED,
    /// from a live handler.
    ///
    /// Call after anything that can change the discovered surface: `/mcp reconnect`,
    /// `mcp({connect:"x"})`, a lazy first call that connects, a `tools/list_changed` notification.
    ///
    /// A no-op returning `false` when no registrar was bound (HA-1 absent, or a test harness), so
    /// every caller can call it unconditionally and get the pre-HA-1 behaviour rather than an
    /// error.
    ///
    /// Returns whether the DIRECT-TOOL set changed — `added + updated + deactivated`, which is
    /// upstream's own `changed` (`index.ts:257`). A pass that re-registered nothing but the proxy
    /// tool or a prompt command returns `false`: neither is a direct-tool change, and neither
    /// belongs in the notice. `false` is also the answer when no registrar was bound.
    ///
    /// The FINGERPRINT DIFF is the point, not an optimisation. Re-registering a tool with identical
    /// bytes still rewrites `Agent::set_tools` and the base system prompt, which invalidates the
    /// provider's prompt-cache prefix — so upstream compares `directToolFingerprint` and registers
    /// only on a difference, and `syncProxyTool` compares the description string for the same
    /// reason. Registering unconditionally here would be correct and expensive on every reconnect.
    pub fn sync_tool_surface(&self) -> bool {
        let Some(registrar) = self.late_registrar.lock().ok().and_then(|g| g.clone()) else {
            return false;
        };

        // `settings.freezeDirectTools`: once latched, a reconnect never rebuilds the surface and
        // only `mcp({connect})` rediscovers — upstream logs exactly that advice when it fires.
        if self.direct_tools_frozen() {
            return false;
        }

        // REUSE this generation's executor. `init` stashed it and whoever owns the generation
        // installs into it; a fresh one would be an empty `OnceLock` nothing can install, so every
        // tool this pass registers would answer `MCP not initialized` forever.
        //
        // `None` means `init` has not run this generation. Refuse rather than mint: minting IS the
        // defect, and a caller that sees `false` has lost nothing — the surface is still whatever
        // `init` will register when it runs.
        //
        // Checked HERE, with the other two cheap guards, and before the config load below: it is a
        // lock and a clone, while the load re-reads `mcp.json` and `mcp-cache.json` from disk.
        let Some(dispatch) = self.dispatch() else {
            tracing::debug!("MCP: no executor for this generation yet; surface sync skipped");
            return false;
        };

        // Re-read config AND cache from disk, exactly as `init` does: a reconnect that discovered
        // new tools wrote them to `mcp-cache.json`, and that file is the whole input to
        // `resolve_direct_tools`. Reusing the captured early config would resolve the surface the
        // session started with, which is the bug this method exists to fix.
        let config = self
            .programmatic_config
            .clone()
            .unwrap_or_else(|| self.load_time_config());

        // Seed the sink with what the model is CURRENTLY shown, so the pass registers only
        // differences. These three slots are the extension's memory of the last pass.
        let mut sink = crate::registration::LateSink {
            registrar,
            known_tools: self
                .registered_direct_tools
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            known_proxy: self
                .proxy_tool_description
                .lock()
                .ok()
                .and_then(|g| g.clone()),
            known_commands: self
                .registered_prompt_commands
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
        };
        let surface: RegisteredSurface =
            crate::registration::register_surface(&mut sink, &self.dirs, &config, dispatch);

        // `syncDirectTools`' `(previous ? updated : added)` (`index.ts:229`), computed against the
        // PREVIOUS map — still `sink.known_tools`, because `register_surface` never touches it.
        //
        // Iterating `surface.tool_names` rather than every resolved spec is the point: that list
        // already holds ONLY what registered (`register_surface` pushes at `registration.rs:2868`,
        // after the `should_register_tool` gate at `:2865`, and `LateSink::should_register_tool` IS
        // `previous != fingerprint`), so a tool whose fingerprint did not change is neither added
        // nor updated. `PROXY_TOOL_NAME` is pushed onto the same list (`registration.rs:2892`) and
        // is never in `known_tools`, so it must be excluded — otherwise every proxy-description
        // change would read as an added tool.
        let (mut added, mut updated) = (0usize, 0usize);
        for name in surface
            .tool_names
            .iter()
            .filter(|name| name.as_str() != crate::registration::PROXY_TOOL_NAME)
        {
            if sink.known_tools.contains_key(name) {
                updated += 1;
            } else {
                added += 1;
            }
            // `index.ts:223-228` — the re-activation arm, PER TOOL and gated on this tool actually
            // having been in the fallback set. A tool that comes back must leave that set AND be
            // put back into the active list, or it stays invisible for the rest of the session.
            self.reactivate_tool(name);
        }
        // `index.ts:233-237` — every previously-registered name absent from the NEW resolution.
        // `surface.direct_tool_fingerprints` records EVERY resolved spec, registered or not
        // (`registration.rs:2862-2864`), which is exactly upstream's `nextNames` (`index.ts:212`).
        // Upstream's `registeredDirectTools.delete(toolName)` half of that loop is the adoption
        // below: it replaces the map wholesale, so a name absent from the new fingerprints is gone.
        let deactivated: Vec<String> = sink
            .known_tools
            .keys()
            .filter(|name| !surface.direct_tool_fingerprints.contains_key(*name))
            .cloned()
            .collect();
        let previous_lazy: IndexMap<String, crate::registration::LazyToolRecord> = self
            .lazy_direct_tools
            .lock()
            .map(|slot| slot.clone())
            .unwrap_or_default();
        // `index.ts:641-648`: a tool that was eager and is now search-mode stays active across its
        // re-registration, so it is switched off once. The other direction needs nothing here: the
        // host activates a tool whose exposure changes to `direct` as it activates a new one.
        let newly_lazy: Vec<String> = surface
            .lazy_tools
            .keys()
            .filter(|name| {
                sink.known_tools.contains_key(*name) && !previous_lazy.contains_key(*name)
            })
            .cloned()
            .collect();
        self.hold_back(&newly_lazy);
        // `deactivateTools` (`index.ts:581-602`): the host cannot unregister a tool, and a
        // `deferred` one stays callable from codemode while inactive, so a search-mode tool that
        // went away is registered again as `hidden`.
        for name in &deactivated {
            if let Some(record) = previous_lazy.get(name) {
                self.hide_lazy_tool(record, &config);
            }
        }
        self.deactivate_tools(&deactivated);

        // ADOPT the new surface, exactly as `init` does: these slots ARE the diff's input next
        // time, so a pass that registers and forgets would re-register everything on every call.
        if let Ok(mut slot) = self.registered_direct_tools.lock() {
            *slot = surface.direct_tool_fingerprints.clone();
        }
        if let Ok(mut slot) = self.lazy_direct_tools.lock() {
            slot.clone_from(&surface.lazy_tools);
        }
        if let Ok(mut slot) = self.registered_prompt_commands.lock() {
            *slot = surface
                .prompt_commands
                .iter()
                .map(|spec| (spec.command_name.clone(), spec.server_name.clone()))
                .collect();
        }
        if let Ok(mut slot) = self.proxy_tool_description.lock() {
            slot.clone_from(&surface.proxy_description);
        }
        // `self.dispatch` is deliberately NOT touched. This pass reused the generation's
        // executor rather than minting one, so there is nothing new to adopt — and replacing the
        // handle would discard the installed instance, which MCP-214 calls the ONLY handle to the
        // `Arc<ToolDispatch>` that this generation's tools closed over.

        // `index.ts:257-263` — the sum of all three, and a UI notification. Prompt commands and
        // the proxy description are deliberately NOT counted: upstream's `changed` is
        // `added + updated + deactivated` out of `syncDirectTools` alone.
        let removed = deactivated.len();
        let changed = added + updated + removed;
        if changed > 0
            && let Some(services) = self.host_services()
        {
            services.notify(
                &format!("MCP: direct tools refreshed (+{added}, ~{updated}, -{removed})"),
                cyrup_ext::NotifyKind::Info,
            );
        }
        changed > 0
    }

    /// `activateSearchMatches(matches)` (`index.ts:539-557` @v5.0.0): load the search-mode tools a
    /// `mcp({ search })` matched, or the one a successful `mcp({ tool })` named, into the active set.
    ///
    /// Additive: nothing is ever deactivated here. A match counts only when it is a search-mode tool
    /// this extension registered for that server, and is not active yet. Returns the names that
    /// changed state, so the result reports only real additions.
    ///
    /// Upstream also records the names in `searchActivatedTools`, which only its pre-0.99 fallback
    /// (`holdLazyToolsInactive`) reads. A host with the exposure model registers these tools
    /// inactive on its own, so neither that set nor that fallback exists here.
    pub fn activate_search_matches(&self, matches: &[(String, String)]) -> Vec<String> {
        let Some(services) = self.host_services() else {
            return Vec::new();
        };
        let Some(active) = services.active_tools() else {
            return Vec::new();
        };
        let lazy = match self.lazy_direct_tools.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut added: Vec<String> = Vec::new();
        for (server, tool) in matches {
            let owned = lazy
                .get(tool)
                .is_some_and(|record| record.spec.server_name == *server);
            if !owned || active.contains(tool) || added.contains(tool) {
                continue;
            }
            added.push(tool.clone());
        }
        drop(lazy);
        if !added.is_empty() {
            let mut next = active;
            next.extend(added.iter().cloned());
            services.set_active_tools(&next);
        }
        added
    }

    /// Take `names` out of the active set (`index.ts:644-646`), when they are in it.
    fn hold_back(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        let Some(services) = self.host_services() else {
            return;
        };
        let Some(active) = services.active_tools() else {
            return;
        };
        let next: Vec<String> = active
            .iter()
            .filter(|name| !names.contains(name))
            .cloned()
            .collect();
        if next.len() != active.len() {
            services.set_active_tools(&next);
        }
    }

    /// Register a search-mode tool again as `hidden` (`index.ts:587-592`).
    fn hide_lazy_tool(&self, record: &crate::registration::LazyToolRecord, config: &McpConfig) {
        let Some(dispatch) = self.dispatch() else {
            return;
        };
        let Some(registrar) = self.late_registrar.lock().ok().and_then(|g| g.clone()) else {
            return;
        };
        let tool = crate::registration::DirectTool::new(
            record.spec.clone(),
            crate::registration::tool_render_kind(config.settings.as_ref()),
            dispatch,
            Some(record.deferred.clone()),
        )
        .into_hidden();
        if let Err(e) = registrar.register_tool(Arc::new(tool)) {
            tracing::warn!(error = %e, "MCP: hiding a removed search-mode tool failed");
        }
    }

    /// `index.ts:186-203` `deactivateTools(toolNames)` — the `setActiveTools` fallback, the ONLY
    /// branch cyrup has.
    ///
    /// `ExtensionRegistry` has no `unregisterTool`, which lands this on upstream's own
    /// `unregisterTool === undefined` branch — a supported upstream configuration, so `unregistered`
    /// is always empty and `fallbackNames` is always `toolNames`. A deactivated MCP tool stops being
    /// callable but its name stays in the registry for the session, exactly as upstream behaves
    /// against a host without `unregisterTool`.
    fn deactivate_tools(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        let Some(services) = self.host_services() else {
            return;
        };
        let remove: std::collections::HashSet<&str> = names.iter().map(String::as_str).collect();
        // `getActiveToolsIfReady()` returning undefined (`index.ts:176-184`, the "Action methods
        // cannot be called during extension loading" arm) is `active_tools() == None`, and
        // upstream treats an EMPTY active list the same way (`index.ts:193`).
        let Some(active) = services.active_tools().filter(|active| !active.is_empty()) else {
            if let Ok(mut slot) = self.fallback_deactivated_tools.lock() {
                slot.extend(names.iter().cloned());
            }
            return;
        };
        let next: Vec<String> = active
            .iter()
            .filter(|name| !remove.contains(name.as_str()))
            .cloned()
            .collect();
        // `if (nextActiveTools.length !== activeTools.length)` — the fallback set is recorded ONLY
        // on this branch too (`index.ts:198-201`).
        if next.len() != active.len() {
            if let Ok(mut slot) = self.fallback_deactivated_tools.lock() {
                slot.extend(names.iter().cloned());
            }
            services.set_active_tools(&next);
        }
    }

    /// `index.ts:223-228` — a tool re-registered after having been deactivated leaves the fallback
    /// set and is appended to the active list.
    ///
    /// The `delete` returning true is the gate: a tool that was never deactivated must not cause a
    /// `setActiveTools` write, because that call rewrites the agent's tool array and the base
    /// system prompt and so invalidates the provider's prompt-cache prefix.
    fn reactivate_tool(&self, name: &str) {
        let removed = self
            .fallback_deactivated_tools
            .lock()
            .map(|mut slot| {
                let before = slot.len();
                slot.retain(|entry| entry != name);
                slot.len() != before
            })
            .unwrap_or(false);
        if !removed {
            return;
        }
        let Some(services) = self.host_services() else {
            return;
        };
        let Some(active) = services.active_tools() else {
            return;
        };
        if !active.iter().any(|entry| entry == name) {
            let mut next = active;
            next.push(name.to_string());
            services.set_active_tools(&next);
        }
    }

    /// Construct the adapter for an already-resolved `<agent_dir>` and session `cwd`.
    #[must_use]
    pub fn new(dirs: McpDirs) -> Self {
        Self::with_config(dirs, None)
    }

    /// As [`Self::new`], with `createMcpAdapter({config})`'s programmatic configuration.
    #[must_use]
    pub fn with_config(dirs: McpDirs, programmatic_config: Option<McpConfig>) -> Self {
        Self {
            id: ExtensionId::from(EXTENSION_ID),
            dirs,
            programmatic_config,
            host_services: Arc::new(cyrup_ext::host::HostServicesSlot::new()),
            generation: AtomicU64::new(0),
            owner: Mutex::new(None),
            oauth_runtime: Mutex::new(None),
            state: Mutex::new(None),
            init_task: Mutex::new(None),
            waited_for_startup: AtomicBool::new(false),
            tool_call_wait: TOOL_CALL_WAIT,
            stalled_servers: Mutex::new(None),
            still_connecting: Mutex::new(std::collections::HashMap::new()),
            registered_direct_tools: Mutex::new(IndexMap::new()),
            lazy_direct_tools: Mutex::new(IndexMap::new()),
            registered_prompt_commands: Mutex::new(IndexMap::new()),
            fallback_deactivated_tools: Mutex::new(Vec::new()),
            proxy_tool_description: Mutex::new(None),
            direct_tools_frozen: AtomicBool::new(false),
            dispatch: Mutex::new(None),
            late_registrar: Mutex::new(None),
            self_weak: OnceLock::new(),
            proxy_ctx: Mutex::new(None),
            render_options: Mutex::new(crate::renderers::McpToolRenderOptions::default()),
            home: None,
            auth_store: None,
            browser_launcher: None,
            explicit: false,
        }
    }

    /// The adapter as `-e builtin:mcp` loads it (EXT-094): pi names its MCP support
    /// `builtin:mcp`, and an explicit `-e` path is kept under `--no-extensions`
    /// (`noExtensions ? cliEnabledExtensions : …`, `core/resource-loader.ts`), so it is not
    /// [ambient](NativeExtension::is_ambient).
    #[must_use]
    pub fn loaded_explicitly(mut self) -> Self {
        self.explicit = true;
        self
    }

    /// Wrap into the `Arc` an extension is used as, binding the self-handle in the same step.
    ///
    /// The ONLY supported way to build an `Arc<McpExtension>`. `self_weak` cannot be bound
    /// after the fact from outside this crate — it is private — and binding it is what makes
    /// [`Self::install_surface_sync`] able to install the `onToolMetadataUpdated` listener at all.
    ///
    /// Folding it into construction is deliberate rather than convenient. `mcp_extension_for_env`
    /// and the `cyrup-it` harness each built their own `Arc`, the harness's doc comment asserted
    /// the two were identical, and once the binding was added to one of them they silently were
    /// not — the harness kept compiling and its tests kept passing, on the unbound branch. A
    /// public setter would have fixed that instance and left the next constructor free to forget.
    /// One constructor cannot diverge.
    pub fn into_arc(self) -> Arc<Self> {
        let ext = Arc::new(self);
        // Infallible: `ext` was created on the line above, so nothing else holds the `OnceLock`.
        let _ = ext.self_weak.set(Arc::downgrade(&ext));
        ext
    }

    /// Pin the home directory the config ladder's home-anchored rungs resolve against (see
    /// the `home` field). Production never calls this; a test that must be hermetic always does.
    #[must_use]
    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home = Some(home);
        self
    }

    /// Shorten how long a `codemode` or `tool_search` call waits for the build. Production never
    /// calls this; a test of the wait cannot spend [`TOOL_CALL_WAIT`] on it.
    #[cfg(test)]
    #[must_use]
    fn with_tool_call_wait(mut self, wait: std::time::Duration) -> Self {
        self.tool_call_wait = wait;
        self
    }

    /// Pin the credential vault every generation this extension starts authenticates through (see
    /// the `auth_store` field). Production never calls this; a test that drives an OAuth HTTP
    /// server always does, because the host keychain is neither available nor writable in CI.
    #[must_use]
    pub fn with_auth_store(mut self, store: crate::credentials::McpAuthStore) -> Self {
        self.auth_store = Some(store);
        self
    }

    /// Pin the browser launcher `/mcp-auth` hands the authorization URL to (see the
    /// `browser_launcher` field). Production never calls this and keeps
    /// [`crate::oauth::OpenerLauncher`]; a test that drives a login always does, because a real
    /// `opener::open` against a fixture's `/authorize` opens a stray tab on whoever runs the suite.
    #[must_use]
    pub fn with_browser_launcher(
        mut self,
        launcher: Arc<dyn crate::oauth::BrowserLauncher>,
    ) -> Self {
        self.browser_launcher = Some(launcher);
        self
    }

    /// The resolved directory layout this extension reads and writes.
    #[must_use]
    pub fn dirs(&self) -> &McpDirs {
        &self.dirs
    }

    /// The live capability backend, once the builder has bound it. `None` in a default host, an SDK
    /// embedding or a headless build — every consumer degrades rather than failing.
    #[must_use]
    pub fn host_services(&self) -> Option<Arc<dyn cyrup_ext::host::HostServices>> {
        self.host_services.get()
    }

    /// The current lifecycle generation. Every asynchronous continuation compares against the value
    /// it captured before its first await.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The committed runtime, if this generation has one.
    #[must_use]
    pub fn state(&self) -> Option<Arc<McpState>> {
        self.state.lock().ok().and_then(|slot| slot.clone())
    }

    /// `--mcp-config`'s value: pi's `pi.getFlag("mcp-config")` (`init.ts:122`, `commands.ts:796`),
    /// read through [`cyrup_ext::host::HostServices::flag_value`] once the host has applied the CLI
    /// overrides, else from argv — which is what pi's `index.ts:367` does at init, before the
    /// override is visible (`apply_extension_flag_values` runs after every native `init`). An
    /// unbound host (SDK embedding, unit test) has only argv.
    ///
    /// Not memoised, for the same reason as [`Self::config_context`].
    #[must_use]
    pub(crate) fn config_flag_path(&self) -> Option<PathBuf> {
        self.host_services()
            .and_then(|services| services.flag_value(crate::registration::MCP_CONFIG_FLAG))
            .and_then(|value| value.as_str().map(PathBuf::from))
            .or_else(|| crate::config::config_path_from_argv(std::env::args()).map(PathBuf::from))
    }

    /// The config context this generation reads and writes through — `--mcp-config` from the flag
    /// store (argv before it is applied), the
    /// resolved [`crate::dirs::McpDirs`], and the pinned test home.
    ///
    /// Built per call rather than memoised because `config_path_from_argv` reads the process
    /// arguments and `load()` re-reads both files from disk, which is the property
    /// `install_surface_sync` depends on: a `/mcp disable` that rewrote the file must be visible to
    /// the next read without invalidating a cache.
    ///
    /// Returns the **context**, not the loaded config, because the two existing callers want
    /// `excludeProjectServersAtLoadTime(loadMcpConfig(earlyConfigPath))` (`index.ts:370`,
    /// `init.ts:149`) — the config for a pass that runs **before any session exists** (MCP-591).
    ///
    /// `4ed656e` (#714). Registration and surface-sync both happen outside `session_start`, so
    /// there is no `cwd`-scoped approval to consult and no UI to prompt with; a project server's
    /// tools must not be put in front of the model there. They reappear at `session_start`, where
    /// [`crate::project_server_trust::apply_project_server_trust`] either admits them or blocks
    /// them with a reason.
    fn load_time_config(&self) -> crate::config::McpConfig {
        let loaded = self.config_context().load();
        crate::project_server_trust::exclude_project_servers_at_load_time(
            &loaded.config,
            &loaded.project_servers,
        )
    }

    /// `.load().config` while `/mcp disable` and `cyrup mcp init` want the context's own writers.
    #[must_use]
    pub(crate) fn config_context(&self) -> crate::config::ConfigContext {
        let explicit = self.config_flag_path();
        let mut ctx = crate::config::ConfigContext::new(self.dirs.clone(), explicit.as_deref());
        if let Some(home) = self.home.clone() {
            ctx = ctx.with_home(home);
        }
        ctx
    }

    /// `$HOME` as this extension resolved it, for a helper that rebuilds the config ladder from
    /// owned inputs rather than borrowing the extension (see `crate::panel_host::SetupCallbacks`).
    #[must_use]
    pub(crate) fn home(&self) -> Option<&PathBuf> {
        self.home.as_ref()
    }

    /// A `Weak` handle to this extension, for a callback object that must outlive the call that
    /// built it.
    ///
    /// `None` when the extension was not built through [`Self::into_arc`] — the in-crate unit tests
    /// hold the value directly rather than through an `Arc`, and with no self handle a callback
    /// could not call back. Every panel entry point degrades to its no-overlay branch on `None`
    /// rather than opening a half-wired panel.
    ///
    /// **Weak, never strong.** The callbacks are handed to a panel that the extension's own command
    /// arm is blocked on; a strong handle would make the extension keep itself alive for as long as
    /// any callback object survived. This is the same reason [`Self::install_surface_sync`] takes a
    /// `Weak`.
    #[must_use]
    pub(crate) fn self_handle(&self) -> Option<std::sync::Weak<McpExtension>> {
        self.self_weak.get().cloned()
    }

    /// The live generation's owner, if there is one.
    #[must_use]
    pub fn owner(&self) -> Option<Arc<McpRuntimeOwner>> {
        self.owner.lock().ok().and_then(|slot| slot.clone())
    }

    /// `initPromise` — the in-flight build, if one has not yet settled.
    ///
    /// The join point for anything that must wait on a runtime that is still coming up: a wait on
    /// the commit ends on [`Build`]'s settled signal, a wait for servers on its startup pass (see
    /// [`Self::on_input`]). Joining is not the same as owning — the returned handle carries no
    /// authority to commit, and the commit tail's identity check ([`Self::init_task_is`]) is what
    /// keeps a joiner from being mistaken for the builder.
    #[must_use]
    pub fn init_task(&self) -> Option<Arc<Build>> {
        self.init_task.lock().ok().and_then(|slot| slot.clone())
    }

    /// `initPromise === promise` — `startInitialization`'s **third** staleness check.
    ///
    /// An `Arc::ptr_eq` and never a value comparison: a [`Build`]'s future is a `Shared`, which has
    /// no equality and no stable id of its own, and the whole point of the check is identity. Two
    /// `SessionStart`s inside one generation each memoise their own build; without this the second
    /// build's commit and the first build's commit would both pass the other two checks and both
    /// write `state`.
    fn init_task_is(&self, task: &Arc<Build>) -> bool {
        self.init_task()
            .is_some_and(|current| Arc::ptr_eq(&current, task))
    }

    /// MCP-015's snapshot: every context-derived value `initializeMcp` can need, read
    /// **synchronously** from the dispatch ctx before this generation's first await.
    ///
    /// `cwd` deliberately comes from [`Self::dirs`] and **not** from `ctx.cwd`. The same directory
    /// reaches the extension twice — `mcp_extension_for_env` builds [`McpDirs`] from it at
    /// construction, and the session builder independently builds the `HostCtx` from its own copy —
    /// and the two are consumed by different halves of one system: `snapshot.cwd` becomes the MCP
    /// child processes' working directory, while `self.dirs` resolves the config ladder and the
    /// metadata cache. If they ever diverge, servers spawn in one directory while the config and
    /// cache that describe them are read from another. One source; if a future host makes the ctx
    /// authoritative, the fix is to rebuild [`McpDirs`] from it, not to mix the two.
    ///
    /// `initial_signal` is `None` **by construction, permanently**: [`NativeExtension::on_event`]
    /// receives no cancellation token — the dispatcher races the handler against the session token
    /// rather than handing it in — so there is no producer to read one from. `crate::abort::combine`
    /// degrades that to a clone of the owner's own token with no forwarder task, which is the
    /// documented and correct degradation.
    fn context_snapshot(&self, ctx: &HostCtx) -> crate::runtime::ContextSnapshot {
        crate::runtime::ContextSnapshot {
            // The same expression `init` and `sync_tool_surface` resolve the config from. Read
            // unconditionally: `initialize_mcp` consults it only on the arm where no programmatic
            // config replaced discovery, so gating it would change nothing but the reading.
            config_path: self.config_flag_path(),
            cwd: self.dirs.cwd().to_path_buf(),
            has_ui: ctx.has_ui,
            mode: mode_str(ctx.mode).to_string(),
            initial_signal: None,
            services: self.host_services(),
        }
    }

    /// The frozen-at-load tool-result render options (MCP-238). A poisoned slot degrades to the
    /// compact default rather than refusing to draw a row.
    #[must_use]
    pub fn render_options(&self) -> crate::renderers::McpToolRenderOptions {
        self.render_options
            .lock()
            .map(|slot| *slot)
            .unwrap_or_default()
    }

    /// Whether `settings.freezeDirectTools` has taken effect (MCP-036).
    #[must_use]
    pub fn direct_tools_frozen(&self) -> bool {
        self.direct_tools_frozen.load(Ordering::Acquire)
    }

    /// Latch `directToolsFrozen`. Once set, a reconnect never rebuilds the system prompt and only
    /// `mcp({ connect: "server" })` rediscovers — upstream logs exactly that advice when it fires.
    pub fn freeze_direct_tools(&self) {
        self.direct_tools_frozen.store(true, Ordering::Release);
    }

    /// `registeredDirectTools` — tool name to fingerprint. Exposed as the lock itself because the
    /// diff (MCP-036) reads and writes it as one critical section: comparing a fingerprint and then
    /// re-registering under a different lock acquisition would let two syncs interleave.
    ///
    /// **The field is production-live; this accessor is not.** The sync pass reads
    /// `self.registered_direct_tools` directly (seeded into `LateSink::known_tools` by
    /// [`Self::sync_tool_surface`] at `extension.rs:259`, written back at `:314` and `:1947`), so
    /// nothing in the shipped path needs a getter. It stays `pub` because it is the only way an
    /// out-of-crate observer can see the map at all — `cyrup-it`'s MCP suite asserts on it
    /// (`crates/cyrup-it/tests/mcp/live_tool_call.rs:945`), and that crate cannot touch the field.
    #[must_use]
    pub fn registered_direct_tools(&self) -> &Mutex<IndexMap<String, String>> {
        &self.registered_direct_tools
    }

    /// `registeredPromptCommands` — the prompt-command dedup set (MCP-039), same locking rationale.
    ///
    /// **The field is production-live; this accessor is not.** The sync pass reads and writes
    /// `self.registered_prompt_commands` directly (`extension.rs:265`, `:317`, `:1950`); this getter
    /// exists for the crate's tests.
    #[must_use]
    pub fn registered_prompt_commands(&self) -> &Mutex<IndexMap<String, String>> {
        &self.registered_prompt_commands
    }

    /// `fallbackDeactivatedTools` — the tools removed through the `setActiveTools` fallback,
    /// retained so a tool that reappears after being deactivated is put back into the active set
    /// (MCP-038).
    ///
    /// **The field is production-live; this accessor is not.** The `setActiveTools` fallback reads
    /// and rewrites `self.fallback_deactivated_tools` directly (`extension.rs:366`, `:376`); this
    /// getter exists for the crate's tests.
    #[must_use]
    pub fn fallback_deactivated_tools(&self) -> &Mutex<Vec<String>> {
        &self.fallback_deactivated_tools
    }

    /// `proxyToolDescription` — the description the proxy tool was last registered with. An
    /// unchanged description must not re-register: identical system-prompt bytes are what keep the
    /// provider's prompt cache valid (MCP-043).
    ///
    /// **The field is production-live; this accessor is not.** The re-registration guard runs off
    /// `self.proxy_tool_description` directly — read into `LateSink::known_proxy` at
    /// `extension.rs:263`, written back at `:324` and `:1957` — never off the registered
    /// [`crate::proxy::McpTool`]. This getter exists for the crate's tests.
    #[must_use]
    pub fn proxy_tool_description(&self) -> &Mutex<Option<String>> {
        &self.proxy_tool_description
    }

    /// The current generation's executor slot, or `None` before the first `init`.
    ///
    /// The install point for MCP-214's dispatcher: [`Self::start_initialization`] calls
    /// `ToolDispatch::install(...)` on this as the generation's build starts, and every tool
    /// registered by the same `init` pass goes live at that instant — a call then joins the build
    /// rather than finding an empty slot. Cloned out rather than borrowed because a pass replaces
    /// the slot wholesale.
    ///
    /// It cannot be `crate::runtime::initialize_mcp`'s job, tempting as the position is: that
    /// function's inputs are the owner, the dirs, the snapshot and the options — it holds no handle
    /// to this extension and so has nothing to install into.
    #[must_use]
    pub fn dispatch(&self) -> Option<Arc<ToolDispatch>> {
        self.dispatch.lock().ok().and_then(|slot| slot.clone())
    }

    /// Wire `onToolMetadataUpdated` -> `syncToolSurface` (HA-1's production caller).
    ///
    /// This is `startInitialization`'s `nextState.onToolMetadataUpdated = …` — installed by the
    /// commit tail ([`Self::commit_initialization`]) after the state commits, so a hook firing
    /// mid-build cannot observe a half-installed surface.
    ///
    /// **The two guards upstream's closure has and this one does not**, named rather than left for
    /// the next reader to find: `if (state !== nextState || !owner.isActive()) return;`. Both are
    /// safe to omit *here* and only here, because [`Self::sync_tool_surface`] re-reads `mcp.json`
    /// and `mcp-cache.json` from disk and diffs against the **extension's** current fingerprint
    /// maps rather than against anything the notifying state holds. A late notification from
    /// generation N arriving during N+1 therefore re-syncs N+1's surface — correctly — instead of
    /// republishing N's. The `Weak` upgrade covers the process-teardown case the owner check would.
    ///
    /// Upstream's chain is `manager.setMetadataListChangedListener(...)` ->
    /// `onToolMetadataUpdated` -> `syncToolSurface` -> `pi.registerTool`. Every link now exists on
    /// the cyrup side; this call is the one that closes it. `execute_connect` already fires the
    /// notification (`proxy.rs:2881`, `notify_tool_metadata_updated(server, "proxy-connect")`), so
    /// once this listener is installed a mid-session connect surfaces its tools at the next turn
    /// boundary without a restart.
    ///
    /// Weak on the extension so the listener — owned by the state, which the extension owns —
    /// cannot form a cycle that keeps either alive.
    pub fn install_surface_sync(&self, state: &Arc<McpState>) {
        let Some(weak) = self.self_weak.get().cloned() else {
            // Built without `into_arc` — the in-crate unit tests hold the value directly rather
            // than as an `Arc`. Nothing to install: with no self handle the listener could not
            // call back.
            tracing::debug!("MCP: no self handle bound; surface sync listener not installed");
            return;
        };
        state.set_tool_metadata_listener(Some(Arc::new(move |server: &str, reason: &str| {
            let Some(ext) = weak.upgrade() else { return };
            if ext.sync_tool_surface() {
                tracing::debug!(
                    server,
                    reason,
                    "MCP: tool surface re-synced after metadata update"
                );
            }
        })));
    }

    /// Build this generation's [`crate::proxy::ProxyCtx`] over the one production
    /// [`crate::proxy::ProxyEnv`] and stash it where the dispatcher (MCP-214) can find it.
    ///
    /// Called from the commit tail, exactly where [`Self::install_surface_sync`] is, and for the
    /// same reason: the env holds the committed state, so it cannot exist before the commit.
    /// Wave 2's MCP-011 commit tail calls the two together.
    pub fn install_runtime_env(&self, state: &Arc<McpState>) {
        let Some(ctx) = self.runtime_ctx(state) else {
            // Built without `into_arc` — the in-crate unit tests hold the value directly. With no
            // self handle the env's `sync_tool_surface` could not call back, so install nothing
            // rather than a half-wired context.
            tracing::debug!("MCP: no self handle bound; runtime env not installed");
            return;
        };
        if let Ok(mut slot) = self.proxy_ctx.lock() {
            *slot = Some(ctx);
        }
    }

    /// A [`crate::proxy::ProxyCtx`] over `state` and the one production
    /// [`crate::proxy::ProxyEnv`] — what [`Self::install_runtime_env`] installs at the commit, and
    /// what a direct call to a server that has settled uses before it (MCP-635). `None` without a
    /// self handle.
    fn runtime_ctx(&self, state: &Arc<McpState>) -> Option<Arc<crate::proxy::ProxyCtx>> {
        let weak = self.self_weak.get().cloned()?;
        let env = Arc::new(crate::live::RuntimeEnv::new(
            Arc::clone(state),
            self.dirs.clone(),
            weak,
        ));
        Some(Arc::new(crate::proxy::ProxyCtx::new(
            Arc::clone(state),
            env as Arc<dyn crate::proxy::ProxyEnv>,
        )))
    }

    /// The commit's steps 2b and 2c, which bind a generation's state to its dispatch: the context
    /// a consent dialog takes its P-3 guard from (MCP-471), and the OAuth runtime the keep-alive
    /// checks ask whether a sign-in is pending (MCP-334). Run when the build creates the state, so
    /// a call that goes through it before the commit (MCP-635) has both, and again at the commit.
    fn bind_generation(state: &Arc<McpState>, dispatch_ctx: &HostCtx) {
        state.set_human_wait_ctx(dispatch_ctx);
        let runtime = Arc::clone(&state.oauth_runtime);
        state
            .lifecycle
            .set_pending_auth_check(Arc::new(move |server: &str| {
                crate::oauth::has_pending_auth_sync(&runtime, server, None)
            }));
    }

    /// This generation's proxy context, for the dispatcher (MCP-214).
    #[must_use]
    pub fn proxy_ctx(&self) -> Option<Arc<crate::proxy::ProxyCtx>> {
        self.proxy_ctx.lock().ok().and_then(|slot| slot.clone())
    }

    /// `startInitialization(ctx, owner, oauthRuntime, generation, staleReason)` (`index.ts:292`) —
    /// build this generation's runtime, memoise the build, and drive its commit (MCP-011).
    ///
    /// **It spawns; it must never await the build inline, and that is structural rather than a
    /// preference.** `cyrup_ext::dispatch`'s `DEFAULT_INVOKE_BUDGET` wraps every native `on_event`
    /// in a 5-second `tokio::time::timeout` and, on expiry, **drops the handler future** and lets
    /// the action proceed; the native path additionally drops it the moment the session cancel
    /// token fires. [`crate::runtime::initialize_mcp`] connects subprocesses and performs their
    /// `initialize` / `tools/list` handshakes, which on a cold start routinely outlives that budget.
    /// An awaiting `on_session_start` would therefore have its handshakes cancelled mid-flight,
    /// intermittently and per machine, with the session continuing as if nothing happened and every
    /// MCP tool answering `MCP not initialized` for the rest of it. Upstream spawns for the same
    /// reason: `const initialization = startInitialization(...)` is not awaited on the ordinary
    /// path (`index.ts:405`).
    ///
    /// The returned handle is the memo, not the result: it is what [`Self::on_input`] and the
    /// dispatcher's init gate join so that a caller arriving mid-build waits for *this* build
    /// instead of starting a rival one.
    ///
    /// Returns `None` — having spawned nothing — when this extension was built without
    /// [`Self::into_arc`], the same degradation [`Self::install_surface_sync`] takes: with no self
    /// handle there is nothing to commit the build *into*.
    fn start_initialization(
        &self,
        owner: Arc<McpRuntimeOwner>,
        oauth_runtime: Arc<crate::state::OAuthRuntime>,
        snapshot: crate::runtime::ContextSnapshot,
        dispatch_ctx: HostCtx,
        generation: u64,
        stale_reason: &'static str,
    ) -> Option<Arc<Build>> {
        let Some(strong) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            tracing::debug!("MCP: no self handle bound; session initialization not started");
            return None;
        };

        // `owner.addCleanup(() => cleanupMaterializedBinaryResources(owner.signal))`
        // (`index.ts:293`). Registered FIRST so it runs LAST under `begin_stop`'s LIFO drain, which
        // is the order `runtime.rs`'s cleanup list documents: the graceful shutdown and the OAuth
        // teardown that `initialize_mcp` registers must both have run before the materialized
        // resource directories are removed out from under them.
        owner.add_cleanup(Box::new(|| {
            Box::pin(async {
                if let Err(error) = crate::renderers::MaterializedResources::global().cleanup() {
                    tracing::debug!("MCP: materialized-resource cleanup failed: {error}");
                }
                Ok(())
            })
        }));

        // `const promise = initializeMcp(...); initPromise = promise;` (`index.ts:294-302`).
        //
        // `oauth_runtime: Some(...)` is deliberate and is upstream's own shape: it makes
        // `owns_oauth_runtime` false, so `initialize_mcp` does NOT register the `shutdown_oauth`
        // cleanup and the three explicit teardown sites — `on_session_start`,
        // `on_session_shutdown` and the failure tail below — own it instead. That is what lets a
        // build which never commits still have its runtime shut down.
        // MCP-629 — the startup pass the build reports to, server by server. Its publisher is this
        // generation's surface sync, so a server whose tools are declared reaches the model the
        // moment it settles. Weak, because the build the pass belongs to is held by this extension.
        let startup = Arc::new(crate::startup::StartupPass::new());
        {
            let weak = Arc::downgrade(&strong);
            let owner = Arc::clone(&owner);
            startup.set_publisher(move || {
                if let Some(ext) = weak.upgrade()
                    && owner.is_active()
                    && ext.generation() == generation
                {
                    ext.sync_tool_surface();
                }
            });
        }
        // MCP-635 — the route a direct call takes to its own server before the commit. Built when
        // the build has created its state, under the same staleness guards as the publisher.
        {
            let weak = Arc::downgrade(&strong);
            let owner = Arc::clone(&owner);
            let dispatch_ctx = dispatch_ctx.clone();
            startup.set_contextualizer(move |state| {
                let ext = weak.upgrade()?;
                if !owner.is_active() || ext.generation() != generation {
                    return None;
                }
                Self::bind_generation(state, &dispatch_ctx);
                ext.runtime_ctx(state)
            });
        }
        let task: InitTask = {
            let owner = Arc::clone(&owner);
            let dirs = self.dirs.clone();
            let options = crate::runtime::InitializeOptions {
                programmatic_config: self.programmatic_config.clone(),
                oauth_runtime: Some(Arc::clone(&oauth_runtime)),
                auth_store: self.auth_store.clone(),
                startup: Some(Arc::clone(&startup)),
            };
            async move {
                crate::runtime::initialize_mcp(owner, dirs, snapshot, options)
                    .await
                    // `Shared` requires a `Clone` output and `McpError` is not; the `Arc` is what
                    // lets a second joiner see the same failure rather than a poisoned memo.
                    .map_err(Arc::new)
            }
            .boxed()
            .shared()
        };
        let handle = Arc::new(Build::new(task, startup));
        if let Ok(mut slot) = self.init_task.lock() {
            *slot = Some(Arc::clone(&handle));
        }

        // MCP-214's executor goes in NOW, with the memo it will join, not after the build resolves.
        // A call that lands while the build runs is the ordinary first call — a cold `npx` / `uvx` /
        // `docker` server takes seconds, and the model's first reply takes less — and the tools are
        // registered from the disk caches before any server is contacted. With the slot empty they
        // answered `MCP not initialized` for the whole build, a dead end the model reads as "MCP is
        // broken". Upstream's executors wait when `!state && initPromise`: the gateway at most
        // `INIT_WAIT_TIMEOUT_MS` (`awaitWithTimeout(initPromise, INIT_WAIT_TIMEOUT_MS)`, `index.ts:2174`
        // @v5.2.0), a direct tool for the build itself (`await initPromise`, `direct-tools.ts:143-146`).
        // [`crate::dispatch::McpDispatch`] keeps both: the gateway's 30 s, and a direct call's wait for
        // the build or its own cancel (MCP-631). It reads `proxy_ctx`
        // and `init_task` live and holds only a `Weak`, so installing it before either is filled is
        // safe, and the generation's slots were cleared by `on_session_start` before this point.
        Self::install_dispatch(&strong);

        // The `.then` / `.catch` chain. A `Shared` makes no progress unless something polls it, so
        // this task is not an optimisation — it is the only driver. Removing it and relying on
        // `on_input` to poll would mean the runtime starts building when the user first types.
        let driver = Arc::clone(&handle);
        tokio::spawn(async move {
            // Settles the build however this task ends, including a commit tail that panics.
            let _guard = DriverGuard(Arc::clone(&driver));
            match driver.future.clone().await {
                Ok(next_state) => {
                    Self::commit_initialization(
                        strong,
                        next_state,
                        &owner,
                        &dispatch_ctx,
                        generation,
                        &driver,
                        stale_reason,
                    )
                    .await;
                }
                Err(error) => {
                    strong
                        .fail_initialization(&error, &owner, &oauth_runtime, generation, &driver)
                        .await;
                }
            }
        });

        Some(handle)
    }

    /// Install MCP-214's executor into the slot every tool this generation's `init` registered
    /// closed over. Without it `DirectTool::execute` and `ProxyTool::execute` both take their
    /// `None` arm and answer `MCP not initialized`.
    ///
    /// `install` is a `OnceLock::set` and a second call is a no-op, which needs no special-casing
    /// precisely because [`crate::dispatch::McpDispatch`] holds a `Weak` and re-reads `proxy_ctx()`
    /// and `init_task()` at call time: an instance installed by one generation serves the next one
    /// correctly. An instance that had captured a `ProxyCtx` would route the next generation's
    /// calls into the previous generation's dead state.
    fn install_dispatch(ext: &Arc<Self>) {
        if let Some(slot) = ext.dispatch() {
            slot.install(Arc::new(crate::dispatch::McpDispatch::new(Arc::downgrade(
                ext,
            ))));
        }
    }

    /// `startInitialization`'s `.then` tail (`index.ts:304-330`) — the commit.
    ///
    /// Everything the deliverable needs happens here: this is where the built runtime becomes *the*
    /// runtime, where the surface listener and the proxy context are installed, and where the model
    /// is shown the tools the servers reported.
    ///
    /// An associated function rather than a method because `self: &Arc<Self>` is not a stable
    /// receiver and the dispatcher install needs a `Weak` derived from the very `Arc` being
    /// committed into.
    async fn commit_initialization(
        ext: Arc<Self>,
        next_state: Arc<McpState>,
        owner: &Arc<McpRuntimeOwner>,
        dispatch_ctx: &HostCtx,
        generation: u64,
        task: &Arc<Build>,
        stale_reason: &'static str,
    ) {
        // 1 — the TRIPLE staleness check (`index.ts:305`), all three `||`-joined and checked before
        // any write. Each catches a different way this build can have been superseded while it ran:
        // the owner was stopped; a newer generation started; a second build inside this same
        // generation replaced the memo. On any of them the new state is **shut down instead of
        // committed** — leaking it would leave a live server manager, its children and its
        // lifecycle timers running with nothing able to reach them.
        if !owner.is_active() || ext.generation() != generation || !ext.init_task_is(task) {
            // Before the teardown: a call waiting on this build is answered now, not after it.
            task.settle(BuildState::Superseded);
            // MCP-641 — superseded by a second build inside this same generation. The owner is
            // the generation's, shared with the build that replaced this one, so stopping it (as
            // `shutdown_state` does) would end the winner too: its connects abort, its commit
            // finds the owner stopped, and the session is left with no MCP at all. Only this
            // build's own servers are closed; a direct call that was using them goes again
            // through the winner ([`crate::dispatch`]).
            if owner.is_active() && ext.generation() == generation {
                crate::lifecycle::shutdown_superseded_state(
                    &next_state,
                    stale_reason,
                    &crate::live::metadata_flush(ext.dirs.clone()),
                )
                .await;
                return;
            }
            if let Err(error) = crate::lifecycle::shutdown_state(
                Some(next_state),
                stale_reason,
                crate::live::metadata_flush(ext.dirs.clone()),
            )
            .await
            {
                tracing::error!("MCP: failed to clean stale initialization state: {error}");
            }
            return;
        }

        // 2 — `state = nextState`.
        if let Ok(mut slot) = ext.state.lock() {
            *slot = Some(Arc::clone(&next_state));
        }

        // 2b — MCP-471's producer, and it has to be here rather than only in `on_event`'s tail.
        // That tail records the ctx `if let Some(state) = self.state()`, which on the FIRST
        // `SessionStart` is `None`: the build is spawned, so the handler has long returned by the
        // time the state exists. Without this line the generation's first consent dialog would run
        // with `with_human_wait(None)` and forfeit its P-3 budget forgiveness.
        //
        // 2c — MCP-334: bind `hasPendingAuth` to THIS generation's OAuth runtime.
        //
        // `initialize_mcp` step 7 builds the lifecycle manager before the state exists, so it can
        // only pass a placeholder — and the placeholder answers `false` for every server, which
        // leaves `lifecycle.ts:177` and `:229`'s two "skip the reconnect while OAuth is pending"
        // gates permanently open. The 30-second keep-alive check would then connect a server whose
        // login is still in flight: the window is the one journey B sits in longest — between
        // `execute_auth_complete` closing the connection so the new token is used and the retry
        // connecting — and a tick landing there races that retry, spends another 401 and files a
        // connect failure that puts the server into the 60-second backoff.
        //
        // `None` for the base directory is upstream's own argument
        // (`new McpLifecycleManager(manager, name => hasPendingAuth(name, undefined, oauthRuntime))`,
        // `init.ts:143`): the scan is by server name, which is what the lifecycle manager knows.
        //
        // Installed from the state itself, rather than at the lifecycle manager's construction,
        // because `state.oauth_runtime` is the runtime this generation actually authenticates
        // through — a predicate bound earlier could only have captured a runtime that a replacement
        // might have superseded.
        //
        // Both are bound already, when the build created the state (MCP-635); binding them again
        // here keeps the commit whole for a build that had no startup pass to do it.
        Self::bind_generation(&next_state, dispatch_ctx);

        // 3 — the proxy context, BEFORE the dispatcher is installed. Reversed, a tool call landing
        // in the window between the two would find an installed dispatcher whose `proxy_ctx()` is
        // still `None` and answer `not_initialized` once, non-deterministically.
        ext.install_runtime_env(&next_state);

        // 4 — MCP-214's executor, into the slot every tool this generation's `init` registered
        // closed over. `start_initialization` installed it when the build began, so this is the
        // backstop for a slot that was minted after that point; a second `install` is a no-op.
        Self::install_dispatch(&ext);

        // 5 — `nextState.onToolMetadataUpdated = …` (`index.ts:307-316`): the listener that turns a
        // later `tools/list_changed`, reconnect or `mcp({connect})` into a re-registered surface.
        ext.install_surface_sync(&next_state);

        // 6 — `syncPromptCommands(); syncToolSurface(ctx)` (`index.ts:316-317`). One call covers
        // both: `register_surface` registers prompt commands and tools through the same sink.
        //
        // THIS is the step that puts the connected servers' tools in front of the model. Landing
        // step 2 without it commits a runtime nobody can see.
        ext.sync_tool_surface();

        // 7 — `updateStatusBar(nextState)` (`index.ts:318`).
        crate::live::update_status_bar(&next_state);

        // 8 — `initPromise = null` (`index.ts:319`), and AFTER the sync rather than before: a
        // caller arriving during the sync window should join a settled build, not be told there is
        // no build to join.
        if let Ok(mut slot) = ext.init_task.lock() {
            *slot = None;
        }
        // …and every wait on the commit ends: the context, the dispatcher and the tools are in.
        task.settle(BuildState::Committed);

        // 9 — `freezeDirectTools` (`index.ts:320-323`). Read from the config the runtime was
        // actually built from, which is the same document `init` registered the early surface from.
        if next_state
            .config
            .settings
            .as_ref()
            .is_some_and(crate::config::McpSettings::freeze_direct_tools)
        {
            ext.freeze_direct_tools();
            tracing::info!(
                "MCP: direct tools frozen after initial sync — reconnects won't rebuild the \
                 system prompt; use mcp({{ connect: \"server\" }}) to rediscover"
            );
        }
    }

    /// `startInitialization`'s `.catch` tail (`index.ts:331-349`) — a build that rejected.
    ///
    /// The guards are upstream's, in upstream's order, and the two differences from the commit
    /// tail's triple check are both deliberate:
    ///
    /// * it is a **two**-clause generation check, not three — a build whose memo was replaced but
    ///   whose generation is still live has still failed and still deserves the log line;
    /// * the memo check admits the `initPromise === null` case, which is how a build that committed
    ///   and then cleared the slot can still report a *later* failure.
    async fn fail_initialization(
        &self,
        error: &Arc<McpError>,
        owner: &Arc<McpRuntimeOwner>,
        oauth_runtime: &Arc<crate::state::OAuthRuntime>,
        generation: u64,
        task: &Arc<Build>,
    ) {
        // A call waiting on this build gets the rejection however this generation fares — unless a
        // second build of this generation replaced it, which is the build such a call then waits
        // on (MCP-641): this build's failure is not the generation's answer.
        let replaced_within = owner.is_active()
            && self.generation() == generation
            && self
                .init_task()
                .is_some_and(|current| !Arc::ptr_eq(&current, task));
        task.settle(if replaced_within {
            BuildState::Superseded
        } else {
            BuildState::Failed(error.to_string())
        });
        // `if (!owner.isActive() || generation !== lifecycleGeneration) return;`
        if !owner.is_active() || self.generation() != generation {
            return;
        }
        // `if (initPromise !== promise && initPromise !== null) return;`
        if !self.init_task_is(task) && self.init_task().is_some() {
            return;
        }

        tracing::error!("MCP initialization failed: {error}");
        if let Ok(mut slot) = self.init_task.lock() {
            *slot = None;
        }

        // `if (state) return;` — a live prior state means the session is still usable and must not
        // be torn down because a *replacement* build failed.
        if self.state().is_some() {
            return;
        }

        // `await Promise.all([owner.stop(...), shutdownOAuth(oauthRuntime)])`. `begin_stop` rather
        // than a collapsed `stop().await` so the cancel is observable at call time, and the OAuth
        // runtime is torn down here because `start_initialization` handed `initialize_mcp` a
        // runtime it does not own — nothing else will remove its id from the process-global live
        // set.
        let stop = owner.begin_stop(Some("MCP initialization failed"));
        let oauth = crate::oauth::shutdown_oauth(oauth_runtime);
        let (stop, ()) = futures::future::join(stop, oauth).await;
        if let Err(error) = stop {
            tracing::error!("MCP: failed to clean rejected initialization: {error}");
        }
    }

    /// `session_start`'s generation protocol, abort-before-await, then the build (MCP-008/MCP-011).
    ///
    /// The ordering, and every step of it is load-bearing:
    ///
    /// 1. bump the generation, and snapshot the previous state / owner / OAuth runtime out of their
    ///    slots in the same breath;
    /// 2. publish the NEW owner and OAuth runtime **before** the drain await, so a call arriving
    ///    mid-drain fences against the generation that is starting rather than the one that is
    ///    ending;
    /// 3. take MCP-015's context snapshot — synchronously, before the first await;
    /// 4. cancel the previous generation synchronously and then join its drain
    ///    ([`crate::lifecycle::shutdown_previous_generation`], which is `begin_stop` +
    ///    `shutdown_state` + `shutdown_oauth`; the cancel happens at call time, not at first poll,
    ///    which is why that function is a plain `fn`);
    /// 5. re-check the generation and the owner after the join, and **return** if superseded;
    /// 6. `startInitialization`, which spawns.
    ///
    /// **Ordering note:** under cyrup's replacement tail the previous generation's
    /// `SessionShutdown` has *already* run when this fires (MCP-014), so the snapshots are normally
    /// `None`. The snapshot-and-stop arm is the defence for the paths where they are not — a
    /// `SessionStart` with no preceding shutdown, or a build that skipped the install tail.
    async fn on_session_start(&self, reason: &str, ctx: &HostCtx) {
        let my_generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        // `waitedForStartup = false` (`index.ts:1003`).
        self.waited_for_startup.store(false, Ordering::Release);

        let previous = crate::lifecycle::PreviousGeneration {
            state: self.state.lock().ok().and_then(|mut slot| slot.take()),
            owner: self.owner.lock().ok().and_then(|mut slot| slot.take()),
            oauth: self
                .oauth_runtime
                .lock()
                .ok()
                .and_then(|mut slot| slot.take()),
        };
        if let Ok(mut slot) = self.init_task.lock() {
            *slot = None;
        }
        // The env holds a STRONG `Arc<McpState>`; leaving it set would keep the dead generation's
        // manager, lifecycle and child processes reachable from the dispatcher.
        if let Ok(mut slot) = self.proxy_ctx.lock() {
            *slot = None;
        }

        let owner = Arc::new(McpRuntimeOwner::new());
        let oauth_runtime = crate::oauth::create_oauth_runtime(Some(&owner.token()));
        if let Ok(mut slot) = self.owner.lock() {
            *slot = Some(Arc::clone(&owner));
        }
        if let Ok(mut slot) = self.oauth_runtime.lock() {
            *slot = Some(Arc::clone(&oauth_runtime));
        }

        // MCP-015 — everything ctx-derived is captured HERE, before the first await, and the one
        // owned clone is what crosses into the spawned build.
        let snapshot = self.context_snapshot(ctx);
        let dispatch_ctx = ctx.clone();

        // Declared, so the dispatcher's 5 s budget does not cut it: a cut drops this handler before
        // `start_initialization` below, and the new session gets no MCP at all. The teardown is
        // bounded by what it waits on ([`PREVIOUS_GENERATION_TEARDOWN`]).
        let teardown = ctx.begin_sanctioned_wait(
            cyrup_ext::native::SanctionedWaitKind::ServerShutdown,
            PREVIOUS_GENERATION_TEARDOWN + cyrup_ext::dispatch::DEFAULT_INVOKE_BUDGET,
        );
        crate::lifecycle::shutdown_previous_generation(
            previous,
            crate::lifecycle::SESSION_RESTART_STOP_REASON,
            crate::lifecycle::SESSION_RESTART_STATE_REASON,
            "MCP: failed to shut down previous session state",
            crate::live::metadata_flush(self.dirs.clone()),
        )
        .await;
        drop(teardown);

        // The post-await re-check. A newer generation superseded this one while the previous owner
        // drained, so this continuation must not become the live runtime.
        if self.generation() != my_generation || !owner.is_active() {
            tracing::debug!(
                "MCP: session start ({reason}) for generation {my_generation} superseded before \
                 initialization"
            );
            return;
        }

        let _ = self.start_initialization(
            owner,
            oauth_runtime,
            snapshot,
            dispatch_ctx,
            my_generation,
            STALE_SESSION_START_STATE_REASON,
        );
    }

    /// `pi.on("input", …)` (`index.ts:489-511`) — converge the keep-alive servers **before** the
    /// submission becomes a turn.
    ///
    /// Upstream `48799fa` (#374, "converge stale keep-alive tool catalogs"). The 30-second health
    /// check already reconnects a dead keep-alive server and re-lists a drifted one, but a user who
    /// submits 200 ms after a remote server rotated its session gets a turn built on the *previous*
    /// catalog — the model is offered tools that no longer exist and misses ones that now do. This
    /// handler closes that window by making the submission itself await one convergence pass.
    ///
    /// Four properties are the port, and none is decoration:
    ///
    /// 1. **The owner is captured once, before the first await** (`const inputOwner = currentOwner`,
    ///    `index.ts:490`) and re-checked after (`:503`). A session replacement mid-pass must not let
    ///    a dead generation's convergence gate the live generation's turn.
    /// 2. **The servers whose tools the first request declares are waited for, bounded** by
    ///    [`FIRST_PROMPT_WAIT`] — pi's `waitForDirectServers` (`extensions/mcp/index.ts:1040-1058`
    ///    @v1.0.4), on each such server that the build is still discovering, not on the build
    ///    (MCP-629). A timeout `return`s rather than failing: an input must never be swallowed
    ///    because MCP was slow to start.
    /// 3. **`ensureConverged` is awaited, not spawned** (`:506`). Fire-and-forget would reintroduce
    ///    the very race the commit fixes, and the single-flight slot inside
    ///    [`McpLifecycleManager::ensure_converged`][crate::lifecycle::McpLifecycleManager::ensure_converged]
    ///    is what keeps a burst of submissions from launching rival passes.
    /// 4. **Every failure is swallowed at `debug`** (`:507-511`), and an abort is not even logged.
    ///    A keep-alive server that cannot come back must degrade the turn, never block it.
    ///
    /// cyrup dispatches `Input` as an awaited emission before the turn is built
    /// (`cyrup-session-svc`'s `emit_input_event`), so awaiting here has upstream's exact effect.
    ///
    /// **One host difference, compensated for by declaring both waits.** `cyrup_ext::dispatch`'s
    /// `DEFAULT_INVOKE_BUDGET` caps every native handler at 5 s and, on expiry, skips it, logs a
    /// fault and shows `Extension error (mcp): extension timed out (epoch deadline)`; upstream's
    /// `await` has no such budget. A server that needs longer than 5 s to start (a cold `npx`
    /// download) therefore ended the wait with an error line, and the prompt had been held for
    /// nothing. The server wait is declared ([`cyrup_ext::native::SanctionedWaitKind::ServerConnect`])
    /// and ends at its own bound, so the handler returns quietly before the budget could cut it.
    ///
    /// The convergence pass after it is declared too (MCP-636): upstream awaits it with no bound of
    /// its own, its reconnects bounded by their connect budgets (`lifecycle.ts:127-137` @v5.2.0),
    /// so a keep-alive server that died since the last tick is back before the request is built.
    /// Its ceiling is derived from the same bounds
    /// ([`crate::lifecycle::McpLifecycleManager::convergence_bound`]: 123 s for one stdio server at
    /// the 60 s default, a reconnect being its handshake and its discovery plus the close of a
    /// failed one), plus the dispatcher's 5 s for the handler's remainder. A pass that outlives it —
    /// one held by a keyring read or an `auth.provider` token, which nothing here bounds — is cut
    /// as before, and goes on detached
    /// ([`crate::lifecycle::McpLifecycleManager::ensure_converged`]), so the next submission joins
    /// it rather than a memo of one that never finished.
    async fn on_input(&self, ctx: &HostCtx) {
        // `const inputOwner = currentOwner; if (!inputOwner?.isActive()) return;`
        let Some(owner) = self.owner().filter(|owner| owner.is_active()) else {
            return;
        };

        // `if (!state && initPromise) { ... }`, narrowed to pi's `waitForDirectServers`.
        if self.state().is_none()
            && let Some(build) = self.init_task()
            && let Some(wanted) = self.first_prompt_servers()
        {
            // Upstream's bare `catch { return }` covers BOTH arms: the timeout and a rejected
            // build. Neither is this handler's to report — `startInitialization` already did —
            // except that the first prompt is going on without the tools it waited for, which
            // `waitForDirectServers` says.
            if let crate::startup::Waited::GaveUp(_) = self
                .wait_for_servers(
                    &build,
                    &wanted,
                    &std::collections::BTreeSet::new(),
                    FIRST_PROMPT_WAIT,
                    ctx,
                )
                .await
            {
                self.notify_still_connecting();
                return;
            }
        }

        // `const inputState = state; if (!inputState || !inputOwner.isActive()) return;` — the
        // post-await re-read, and the owner re-check that goes with it.
        let Some(state) = self.state() else { return };
        if !owner.is_active() {
            return;
        }

        // Declared (MCP-636), so the dispatcher's 5 s budget does not cut the pass: upstream awaits
        // it, and the bound is the pass's own — what its reconnects can take, added up from their
        // request timeouts ([`crate::lifecycle::McpLifecycleManager::convergence_bound`]).
        let global_ms = state
            .config
            .settings
            .as_ref()
            .and_then(|settings| settings.request_timeout_ms);
        let bound = state.lifecycle.convergence_bound(|definition| {
            crate::runtime::resolve_request_timeout(Some(definition), global_ms)
        });
        let _wait = ctx.begin_sanctioned_wait(
            cyrup_ext::native::SanctionedWaitKind::ServerConnect,
            bound + cyrup_ext::dispatch::DEFAULT_INVOKE_BUDGET,
        );
        if let Err(error) = state.lifecycle.ensure_converged(owner.token()).await {
            // `if (!isAbortError(error, inputOwner.signal))` — a cancelled pass is the expected
            // shape of a session ending mid-submission, not a fault worth a line.
            if !crate::abort::is_abort_error(&error, Some(&owner.token())) {
                tracing::debug!("MCP: keep-alive convergence failed before input: {error}");
            }
        }
    }

    /// `waitForDirectServers`' guards (`index.ts:1040-1046` @v1.0.4): only the first prompt of a
    /// session waits (`waitedForStartup`), and only for the servers that declare tools to the model
    /// in its request (`hasDirectTools` — `directTools: true` or a list, not `"search"`). `None`
    /// when this prompt is not the first.
    fn first_prompt_servers(&self) -> Option<std::collections::BTreeSet<String>> {
        if self.waited_for_startup.swap(true, Ordering::AcqRel) {
            return None;
        }
        let config = self.current_config();
        let env_raw = std::env::var(crate::registration::DIRECT_TOOLS_ENV_VAR).ok();
        let env_override = crate::runtime::direct_tools_override(env_raw.as_deref());
        Some(
            crate::registration::direct_tool_servers(&config, env_override.as_deref())
                .into_iter()
                .filter(|(_, declaration)| {
                    *declaration == crate::registration::DirectDeclaration::Eager
                })
                .map(|(server, _)| server)
                .collect(),
        )
    }

    /// The configuration the next build would run under: the programmatic one, else what the files say.
    fn current_config(&self) -> McpConfig {
        self.programmatic_config
            .clone()
            .unwrap_or_else(|| self.load_time_config())
    }

    /// What `waitForDirectServers` and the `tool_call` handler say when a wait ends at its bound,
    /// with a `ui.notify`, so a session that has a UI is told why the tools are not there yet.
    fn notify_still_connecting(&self) {
        if let Some(services) = self.host_services() {
            services.notify(STILL_CONNECTING_NOTICE, cyrup_ext::NotifyKind::Info);
        }
    }

    /// The servers of `build` a `codemode` or `tool_search` call has already waited
    /// [`TOOL_CALL_WAIT`] for.
    fn stalled_in(&self, build: &Arc<Build>) -> std::collections::BTreeSet<String> {
        self.stalled_servers
            .lock()
            .ok()
            .and_then(|slot| {
                slot.as_ref().and_then(|(stalled, servers)| {
                    stalled
                        .upgrade()
                        .filter(|stalled| Arc::ptr_eq(stalled, build))
                        .map(|_| servers.clone())
                })
            })
            .unwrap_or_default()
    }

    fn remember_stalled(&self, build: &Arc<Build>, servers: &[String]) {
        if let Ok(mut slot) = self.stalled_servers.lock() {
            let mut known = match slot.take() {
                Some((stalled, known))
                    if stalled
                        .upgrade()
                        .is_some_and(|stalled| Arc::ptr_eq(&stalled, build)) =>
                {
                    known
                }
                _ => std::collections::BTreeSet::new(),
            };
            known.extend(servers.iter().cloned());
            *slot = Some((Arc::downgrade(build), known));
        }
    }

    /// Wait until none of `wanted` is still being discovered by `build`, for at most `wait`.
    ///
    /// The wait is a declared [`cyrup_ext::native::SanctionedWaitKind::ServerConnect`] one: the
    /// dispatcher's budget forgives it up to its own ceiling (`wait` and the dispatcher's 5 s check
    /// interval), so the handler has always returned before the budget could cut it. A server whose
    /// tools are declared is published before it leaves the set, so a settled wait has nothing left
    /// to wait for: the commit that publishes the rest is not this wait's business.
    async fn wait_for_servers(
        &self,
        build: &Arc<Build>,
        servers: &std::collections::BTreeSet<String>,
        through_build: &std::collections::BTreeSet<String>,
        wait: std::time::Duration,
        ctx: &HostCtx,
    ) -> crate::startup::Waited {
        if build.startup.is_ready(servers, through_build) {
            return crate::startup::Waited::Settled;
        }
        let _wait = ctx.begin_sanctioned_wait(
            cyrup_ext::native::SanctionedWaitKind::ServerConnect,
            wait + cyrup_ext::dispatch::DEFAULT_INVOKE_BUDGET,
        );
        build.startup.wait_for(servers, through_build, wait).await
    }

    /// `pi.on("tool_call")` (`extensions/mcp/index.ts:1073-1089` @v1.0.4) — hold a `codemode`
    /// script or a `tool_search` until the servers it needs have connected, so their tools are
    /// registered when the script lists or calls them.
    ///
    /// Without it a `-p` run starts its first script while a cold server is still starting:
    /// `tools.<server>_<tool>` does not exist, `searchTools()` and `ALL_TOOLS` lack the server, and
    /// the model's only recourse is to retry. [`Self::on_input`] cannot close this: the dispatcher
    /// cuts it at its 5 s budget, and a first connect (`npx` downloading a package) takes longer.
    ///
    /// A script waits only for the servers it names ([`script_needs_server`]), and `tool_search` for
    /// the servers that declare tools. Of those, a server that declares tools is waited for only
    /// while the build is still discovering it, each on its own ([`crate::startup::StartupPass`],
    /// MCP-629): a server whose tools the cache holds is registered already. A named server reached
    /// only through the `mcp` gateway waits for the build to end, because the gateway reads the
    /// committed catalogue; a wait for it that gives up names what holds the build.
    ///
    /// [CYRUP-DELTA, upward] pi's `tool_search` waits for every server still starting
    /// (`waiting = pendingServers`, `extensions/mcp/index.ts:1085-1086` @v1.0.4). `tool_search` finds
    /// only declared tools, and a server reached through the gateway declares none, so here it does
    /// not wait for one: what it can find is the same, sooner.
    ///
    /// A script's wait is charged to its `timeout_ms` ([`ScriptBudget`], MCP-628): the script starts
    /// with what is left, and one whose whole limit went on the wait is not started. A call whose
    /// servers were still connecting when the wait ended is told so in its own result
    /// ([`still_connecting_note`]).
    ///
    /// **This handler must never fail.** `tool_call` fails closed (`EventKind::fails_closed`): an
    /// error or a timeout here would BLOCK the call. The wait is declared
    /// ([`cyrup_ext::native::SanctionedWaitKind::ServerConnect`]) so the 5 s budget does not cut it,
    /// bounded by [`TOOL_CALL_WAIT`] inside the declared ceiling, and the dispatcher races it
    /// against the turn's abort, as pi's `waitForServers(waiting, ctx.signal)` is.
    async fn on_tool_call(
        &self,
        call_id: &cyrup_core::ToolCallId,
        name: &str,
        input: &serde_json::Value,
        ctx: &HostCtx,
    ) -> HookOutcome {
        self.forget_note(call_id);
        let is_codemode = name == CODEMODE_TOOL;
        if !is_codemode && name != TOOL_SEARCH_TOOL {
            return HookOutcome::Noop;
        }
        let Some(_owner) = self.owner().filter(|owner| owner.is_active()) else {
            return HookOutcome::Noop;
        };
        let Some(build) = self.init_task() else {
            return HookOutcome::Noop;
        };
        let config = self.current_config();
        let code = input
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let budget = if is_codemode {
            // A source the `codemode` tool refuses is refused at once; waiting would only delay it.
            let Some(budget) = ScriptBudget::of(code) else {
                return HookOutcome::Noop;
            };
            budget
        } else {
            ScriptBudget::Default
        };
        let prefix = config.tool_prefix();
        let env_raw = std::env::var(crate::registration::DIRECT_TOOLS_ENV_VAR).ok();
        let env_override = crate::runtime::direct_tools_override(env_raw.as_deref());
        let declaring = crate::registration::direct_tool_servers(&config, env_override.as_deref());
        // A script reaches a server it names through the server's own tools when the server
        // declares them, and through the `mcp` gateway when it does not; `tool_search` finds only
        // declared tools, so it needs only the servers that declare them.
        let named: std::collections::BTreeSet<String> = config
            .enabled_servers()
            .map(|(server, _)| server)
            .filter(|server| {
                if is_codemode {
                    script_needs_server(code, server, prefix)
                } else {
                    declaring.contains_key(server.as_str())
                }
            })
            .cloned()
            .collect();
        // [CYRUP-DELTA] A server already waited the whole bound for is not waited for again.
        let waited_out = self.stalled_in(&build);
        let (stalled, wanted): (
            std::collections::BTreeSet<String>,
            std::collections::BTreeSet<String>,
        ) = named
            .into_iter()
            .partition(|server| waited_out.contains(server));
        let (servers, through_build): (
            std::collections::BTreeSet<String>,
            std::collections::BTreeSet<String>,
        ) = wanted
            .into_iter()
            .partition(|server| declaring.contains_key(server.as_str()));
        let wait = budget.wait_bound(self.tool_call_wait);

        let started = tokio::time::Instant::now();
        let waited = self
            .wait_for_servers(&build, &servers, &through_build, wait, ctx)
            .await;
        let elapsed = started.elapsed();

        // Still missing: the ones the wait gave up on, and the stalled ones it did not wait for.
        let mut missing: Vec<String> = match waited {
            crate::startup::Waited::Settled => Vec::new(),
            crate::startup::Waited::GaveUp(pending) => {
                if wait >= self.tool_call_wait {
                    // Not waited for again in this build: the servers still connecting, and a server
                    // reached through the gateway, whose wait is the build's whoever holds it.
                    let mut waited_out = pending.clone();
                    waited_out.extend(through_build.iter().cloned());
                    self.remember_stalled(&build, &waited_out);
                }
                self.notify_still_connecting();
                pending
            }
        };
        let (stalled_direct, stalled_through_build): (
            std::collections::BTreeSet<String>,
            std::collections::BTreeSet<String>,
        ) = stalled
            .into_iter()
            .partition(|server| declaring.contains_key(server.as_str()));
        missing.extend(
            build
                .startup
                .progress()
                .waiting_on(&stalled_direct, &stalled_through_build),
        );
        missing.sort();
        missing.dedup();

        if !is_codemode {
            self.remember_note(call_id, &missing);
            return HookOutcome::Noop;
        }
        match charge_script(code, budget, elapsed) {
            // The wait took the whole limit: the script would start out of time. Say why instead.
            Err(limit) => {
                let mut reason = format!(
                    "The script was not run: its timeout_ms of {} ms went on waiting for MCP \
                     servers to connect.",
                    limit.as_millis()
                );
                if !missing.is_empty() {
                    reason.push(' ');
                    reason.push_str(&still_connecting_note(&missing));
                }
                HookOutcome::Block {
                    reason: Some(reason),
                    terminate: cyrup_core::TerminateHint::Unspecified,
                }
            }
            Ok(charged) => {
                self.remember_note(call_id, &missing);
                match charged {
                    Some(code) => {
                        let mut input = input.clone();
                        if let Some(slot) = input.get_mut("code") {
                            *slot = serde_json::Value::String(code);
                        }
                        HookOutcome::Mutate(cyrup_ext::EventPatch::ToolInput(input))
                    }
                    None => HookOutcome::Noop,
                }
            }
        }
    }

    /// The servers a `codemode` or `tool_search` call went ahead without, kept until its result.
    fn remember_note(&self, call_id: &cyrup_core::ToolCallId, missing: &[String]) {
        if missing.is_empty() {
            return;
        }
        if let Ok(mut notes) = self.still_connecting.lock() {
            // One entry per call between its `tool_call` and its `tool_result`; a call that never
            // reaches its result (another extension blocked it) leaves one behind, so the map is
            // bounded rather than trusted to drain.
            if notes.len() >= STILL_CONNECTING_NOTES {
                notes.clear();
            }
            notes.insert(call_id.clone(), missing.to_vec());
        }
    }

    fn forget_note(&self, call_id: &cyrup_core::ToolCallId) {
        if let Ok(mut notes) = self.still_connecting.lock() {
            notes.remove(call_id);
        }
    }

    /// The `tool_result` half of [`Self::on_tool_call`]: the call's result says which servers it
    /// went ahead without.
    fn take_note(&self, call_id: &cyrup_core::ToolCallId) -> Option<Vec<String>> {
        self.still_connecting
            .lock()
            .ok()
            .and_then(|mut notes| notes.remove(call_id))
    }

    /// `session_shutdown` — the **only** teardown point (MCP-009, MCP-010).
    ///
    /// The ordering it reproduces: bump the generation; snapshot and null `state` / `currentOwner`
    /// / `currentOAuthRuntime` / `initPromise` (and this generation's proxy context, which holds a
    /// strong handle to the state); `owner.begin_stop("MCP extension session shutdown")`
    /// **synchronously, before** the join; then join the owner stop, `shutdown_state` — whose
    /// metadata-flush error must win over a concurrent shutdown failure — and `shutdown_oauth`
    /// together. [`crate::lifecycle::shutdown_previous_generation`] is all of that.
    ///
    /// **This is where the metadata flush the crate docs promise actually happens.** The flush is
    /// `shutdown_state`'s synchronous prefix, and reaching it requires handing that function the
    /// generation's state and a real [`crate::live::metadata_flush`] — which is why the handler
    /// routes through the joined teardown rather than stopping the owner alone.
    ///
    /// cyrup dispatches this as an **awaited** notify *before* the session cancel token fires, so
    /// the handler gets to finish — **provided the dispatcher's budget does not cut it** (MCP-640).
    /// Every native handler runs under `cyrup_ext::dispatch::DEFAULT_INVOKE_BUDGET` (5 s), and the
    /// teardown waits on the servers: an HTTP session's `DELETE` takes up to its 5 s and a stdio
    /// child up to its 3 s before the kill, together at most 10 s (see
    /// [`PREVIOUS_GENERATION_TEARDOWN`]). Cut at 5 s, the future that holds the remaining closes
    /// was dropped: a stdio child was killed without its grace and an HTTP session was never
    /// ended. So the wait is declared, as `on_session_start`'s identical teardown declares it, with
    /// the same ceiling — it is the same [`crate::lifecycle::shutdown_previous_generation`] over
    /// the same stages, so a different number would be a fourth one for one bound. Upstream awaits
    /// it with no ceiling (`pi.on("session_shutdown")`, `index.ts:1463-1488` @v5.2.0).
    async fn on_session_shutdown(&self, reason: &str, ctx: &HostCtx) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let previous = crate::lifecycle::PreviousGeneration {
            state: self.state.lock().ok().and_then(|mut slot| slot.take()),
            owner: self.owner.lock().ok().and_then(|mut slot| slot.take()),
            oauth: self
                .oauth_runtime
                .lock()
                .ok()
                .and_then(|mut slot| slot.take()),
        };
        if let Ok(mut slot) = self.init_task.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.proxy_ctx.lock() {
            *slot = None;
        }
        tracing::debug!("MCP: session shutdown ({reason})");
        let _teardown = ctx.begin_sanctioned_wait(
            cyrup_ext::native::SanctionedWaitKind::ServerShutdown,
            PREVIOUS_GENERATION_TEARDOWN + cyrup_ext::dispatch::DEFAULT_INVOKE_BUDGET,
        );
        crate::lifecycle::shutdown_previous_generation(
            previous,
            crate::lifecycle::SESSION_SHUTDOWN_STOP_REASON,
            crate::lifecycle::SESSION_SHUTDOWN_STATE_REASON,
            "MCP: session shutdown cleanup failed",
            crate::live::metadata_flush(self.dirs.clone()),
        )
        .await;
    }

    // =============================================================================================
    // MCP-334 — `/mcp-auth`, the interactive first login
    //
    // `index.ts:622-670` (the command handler) over `commands.ts:245-333` (`authenticateServer`),
    // with `reconnectServer` (`commands.ts:150-215`) supplied by the already-ported
    // [`crate::proxy::execute_connect`].
    //
    // # Why this is journey B's missing link rather than a convenience
    //
    // A first connect against an OAuth HTTP server ends at `needs-auth`, and
    // `crate::runtime::initialize_mcp`'s startup pass records the byte-exact line
    // `"OAuth authentication required. Run /mcp-auth {name}."`. Until this handler existed,
    // `NativeExtension::execute_command` was left on its default arm, which answers
    // `Err(ExtError::Component("native extension has no handler for command `mcp-auth`"))` — so the
    // one instruction the runtime gives a user with no stored credential was an error message. The
    // credential store therefore had no *human* route into it at all: the only working first login
    // was the model issuing `mcp({action:"auth-start"})` and `mcp({action:"auth-complete"})` on the
    // user's behalf.
    // =============================================================================================

    /// `pi.registerCommand("mcp-auth", { handler })` (`index.ts:623-669`).
    ///
    /// The ordering is upstream's and each step is a distinct refusal:
    ///
    /// 1. capture the owner and build the **fenced** services handle
    ///    (`createOwnedUi(ctx.ui, commandOwner)`), so a session replacement mid-flow cannot paint
    ///    into the session that replaced it;
    /// 2. `if (!serverName && !commandCtx.hasUI) return;` — a bare `/mcp-auth` in a headless session
    ///    has no server to act on and no way to ask for one;
    /// 3. join the in-flight build (`await initPromise`) — a user who types `/mcp-auth linear`
    ///    during startup must not be told "MCP not initialized";
    /// 4. a bare `/mcp-auth` picks a server (see [`Self::pick_oauth_server`]);
    /// 5. [`Self::authenticate_server`];
    /// 6. on success only, reconnect so the stored token is actually used
    ///    ([`Self::reconnect_after_auth`]).
    ///
    /// # The two output channels, and why the level decides which one is used
    ///
    /// [`NativeExtension::execute_command`]'s `Ok(Some(text))` return is surfaced by the session as
    /// an **Info** notification and nothing else; it cannot carry a level. Every refusal below has
    /// a level upstream (`error` for a missing server, `warning` for a disabled one), so when a UI
    /// is attached this handler notifies at that level itself and answers `Ok(None)` — the
    /// convention `NativeExtension::execute_command`'s own documentation prescribes. With no UI the
    /// message rides the return channel instead, which is strictly more than upstream does (it
    /// drops the text when `ctx.ui` is undefined) and cannot double-print, because the two arms are
    /// exclusive.
    async fn on_mcp_auth_command(
        &self,
        args: &str,
        ctx: &HostCtx,
    ) -> Result<Option<String>, ExtError> {
        // 1 — `const commandOwner = currentOwner;` and `createOwnedUi(ctx.ui, commandOwner)`.
        // Captured ONCE, before the first await, for the reason `on_input` documents: a handler
        // that re-reads the slot after an await fences against the generation that replaced it.
        let owner = self.owner();
        let ui = self.command_services(ctx, owner.as_ref());

        let server_name = args.trim();
        // 2 — `if (!serverName && !commandCtx.hasUI) return;`
        if server_name.is_empty() && ui.is_none() {
            return Ok(None);
        }

        // 3 — `if (!state && initPromise) { … } if (!state) { notify("MCP not initialized") }`.
        let state = match self.await_committed_state().await {
            Ok(state) => state,
            Err(message) => return surface(ui.as_ref(), message, cyrup_ext::NotifyKind::Error),
        };
        // `commandOwner?.throwIfInactive()` after the await — a build that finished under a
        // superseded generation must not be acted on.
        if owner.as_ref().is_some_and(|owner| !owner.is_active()) {
            return Ok(None);
        }

        // 4 — the bare form, which RETURNS rather than falling through to step 5. The panel it
        // opens has already authenticated and reconnected through its own callbacks; steps 5 and 6
        // below are the named form's, and running them after the panel would start a second flow
        // against a server that just finished one.
        if server_name.is_empty() {
            return match self.pick_oauth_server(&state, ctx, ui.as_ref()).await {
                Picked::Refused(outcome) => surface(ui.as_ref(), outcome.message, outcome.kind),
                Picked::Handled => Ok(None),
            };
        }
        let target = server_name.to_string();

        // 5 — `authenticateServer(serverName, state.config, commandCtx, commandCtx.signal, …)`.
        let authenticated = self.authenticate_server(&state, &target, ctx).await;
        if !authenticated.ok {
            return surface(ui.as_ref(), authenticated.message, authenticated.kind);
        }

        // 6 — `if (result.ok) { commandOwner?.throwIfInactive(); await reconnectServer(...) }`.
        //
        // The success line is surfaced BEFORE the reconnect, as upstream surfaces it (it notifies
        // inside `authenticateServer`, `commands.ts:317-319`). The ordering is worth keeping: the
        // reconnect re-runs the handshake and `tools/list`, so a user shown nothing until that
        // finishes cannot tell a slow server from a wedged command.
        if let Some(services) = ui.as_ref() {
            notify(services, &authenticated.message, authenticated.kind);
        }
        if owner.as_ref().is_some_and(|owner| !owner.is_active()) {
            // The credential IS stored; only the retry is skipped, and by the session replacement
            // that will connect the server on its own startup pass.
            return Ok(ui.is_none().then_some(authenticated.message));
        }
        let reconnected = self.reconnect_after_auth(&target).await;
        match ui.as_ref() {
            Some(services) => {
                notify(services, &reconnected.message, reconnected.kind);
                Ok(None)
            }
            // No UI: both lines ride the one return channel rather than being dropped.
            None => Ok(Some(join_lines(
                &authenticated.message,
                &reconnected.message,
            ))),
        }
    }

    /// `createOwnedUi(ctx.ui, commandOwner)` (`index.ts:629-631`) — the command's own fenced
    /// services handle.
    ///
    /// `None` is upstream's `commandHasUI ? … : undefined`: with no renderer attached there is
    /// nothing to notify through, and every caller then routes its text to the command's return
    /// channel instead.
    ///
    /// This deliberately does NOT read [`McpState::ui`]: that handle is built by
    /// `crate::runtime::initialize_mcp` and so does not exist before the build commits, while this
    /// handler must be able to report `MCP initialization failed` — a message that exists precisely
    /// because there is no state. With no owner (a session that has not started a generation) the
    /// raw backend is used unfenced, which is the same degradation `McpState::dialog` takes.
    pub(crate) fn command_services(
        &self,
        ctx: &HostCtx,
        owner: Option<&Arc<McpRuntimeOwner>>,
    ) -> Option<Arc<dyn cyrup_ext::host::HostServices>> {
        if !ctx.has_ui {
            return None;
        }
        let services = self.host_services()?;
        match owner {
            Some(owner) => Some(Arc::new(crate::owner::OwnedServices::new(
                services,
                Arc::clone(owner),
            ))),
            None => Some(services),
        }
    }

    /// `if (!state && initPromise) { state = await initPromise } if (!state) …` (`index.ts:640-655`).
    ///
    /// Awaited **unbounded**, unlike [`Self::on_input`]'s bounded join, and the asymmetry is the
    /// port: `cyrup_ext::dispatch`'s invocation budget wraps `on_event` only —
    /// `cyrup_ext::facade::execute_native_command` races the handler against the session cancel
    /// token and nothing else — so a command may legitimately outlive a cold start. It must: an
    /// OAuth round trip waits on a human in a browser, which is orders of magnitude longer than any
    /// budget this crate could pick.
    pub(crate) async fn await_committed_state(&self) -> Result<Arc<McpState>, String> {
        if let Some(state) = self.state() {
            return Ok(state);
        }
        let Some(task) = self.init_task() else {
            return Err("MCP not initialized".to_string());
        };
        match task.future.clone().await {
            Ok(state) => Ok(state),
            Err(error) => Err(format!("MCP initialization failed: {error}")),
        }
    }

    /// `openMcpAuthPanel(state, pi, commandCtx, earlyConfigPath)` (`commands.ts:605-652`) — the
    /// bare `/mcp-auth`'s server choice.
    ///
    /// The three refusals are upstream's, byte for byte and in upstream's order: the programmatic
    /// config hint (`index.ts:659`), the empty-candidate warning (`commands.ts:627`), and the
    /// no-terminal-overlay notice ([`crate::ui::auth_panel_unavailable_message`],
    /// `commands.ts:613`).
    ///
    /// # The `canRenderPanel` probe is made twice, on purpose
    ///
    /// Upstream gates on `hasUI && mode === "tui"` and then calls `ctx.ui.custom`. Here the mode
    /// test and the host's own capability answer are separate facts: [`ExtMode`](cyrup_ext::native::ExtMode) says what kind of
    /// session this is, and `HostServices::open_overlay` says whether anything took the overlay.
    /// A host can report [`ExtMode::Tui`](cyrup_ext::native::ExtMode::Tui) and still decline — nothing guarantees a renderer is
    /// attached — so both are checked and both raise the same refusal. Checking only the second
    /// would work but would open, and immediately tear down, a panel in a mode upstream never
    /// offers it in.
    ///
    /// # There is deliberately no `!has_ui` guard here
    ///
    /// The headless case never reaches this function: [`Self::command_services`] answers `None` when
    /// `!ctx.has_ui`, and the only caller bails on `server_name.is_empty() && ui.is_none()` before
    /// the pick. So a guard here would be unreachable — it was added once, on the belief that a
    /// headless `/mcp-auth` was emitting a notice upstream swallows, and removed again when the
    /// call path showed the caller had always returned silently.
    ///
    /// # The panel authenticates; this function does not hand a name back
    ///
    /// Under [`crate::ui::PanelOptions::auth_only`] the panel runs the flow itself through
    /// [`crate::ui::McpPanelCallbacks::authenticate`] — the same `authenticate_server` the named
    /// form calls. So both the authenticated and the dismissed outcome map to
    /// [`Picked::Handled`]: by the time the overlay closes the work is done, and handing a picked
    /// server back (a variant this enum deliberately lacks) would make the caller run a second
    /// flow against a server that just finished one. `openMcpAuthPanel` returns `{ configChanged: false }` unconditionally for the
    /// same reason.
    async fn pick_oauth_server(
        &self,
        state: &Arc<McpState>,
        ctx: &HostCtx,
        ui: Option<&Arc<dyn cyrup_ext::host::HostServices>>,
    ) -> Picked {
        if self.programmatic_config.is_some() {
            return Picked::Refused(AuthCommandOutcome::failed(
                PROGRAMMATIC_CONFIG_AUTH_HINT.to_string(),
                cyrup_ext::NotifyKind::Info,
            ));
        }
        // `Object.entries(config.mcpServers).filter(([, d]) => !isServerDisabled(d) && supportsOAuth(d))`
        let candidates: Vec<String> = state
            .config
            .mcp_servers
            .iter()
            .filter(|(_, definition)| {
                !definition.is_disabled() && crate::oauth::supports_oauth(definition)
            })
            .map(|(name, _)| name.clone())
            .collect();
        if candidates.is_empty() {
            return Picked::Refused(AuthCommandOutcome::failed(
                NO_OAUTH_CAPABLE_SERVERS.to_string(),
                cyrup_ext::NotifyKind::Warning,
            ));
        }
        // `!canRenderPanel(ctx)` — `hasUI && mode === "tui"`. A UI that exists but cannot paint a
        // terminal overlay gets the refusal that names the form needing none.
        let refused = || {
            Picked::Refused(AuthCommandOutcome::failed(
                crate::ui::auth_panel_unavailable_message(mode_str(ctx.mode)),
                cyrup_ext::NotifyKind::Info,
            ))
        };
        if ctx.mode != cyrup_ext::native::ExtMode::Tui {
            return refused();
        }
        // The caller's handle, NOT a fresh `command_services(ctx, self.owner())`. Rebuilding it
        // here would re-read the owner slot *after* the `await_committed_state` the caller already
        // went through, fencing the panel against whatever generation is current now instead of
        // the one this command started under — the bug `on_input` documents and the reason
        // `on_mcp_auth_command` captures `ui` before its first await.
        let (Some(ui), Some(weak)) = (ui, self.self_handle()) else {
            return refused();
        };

        let mut diagnostics = Vec::new();
        let provenance = self.config_context().server_provenance(&mut diagnostics);
        let cache = crate::dirs::load_metadata_cache(&self.dirs.metadata_cache());
        let callbacks: Arc<dyn crate::ui::McpPanelCallbacks> =
            Arc::new(crate::panel_host::PanelCallbacks::new(
                weak,
                Arc::clone(state),
                ctx.clone(),
                self.dirs.clone(),
            ));
        let model = crate::ui::McpPanelModel::new(
            &state.config,
            cache,
            &provenance,
            Arc::clone(&callbacks),
            crate::ui::PanelOptions {
                // The panel's OWN notice, which names the keystrokes the panel actually has. The
                // select dialog's question does not carry over — it promised no keybindings.
                notice_lines: vec![crate::ui::AUTH_PANEL_NOTICE.to_string()],
                auth_only: true,
                keys: crate::ui::PanelKeys::from_agent_dir(self.dirs.agent_dir()),
                server_hash: None,
            },
        );
        if crate::ui::open_mcp_panel(
            ui.as_ref(),
            model,
            callbacks,
            tokio::runtime::Handle::current(),
        )
        .is_none()
        {
            // No host took the overlay. Same situation as the mode guard above, same refusal.
            return refused();
        }
        // Authenticated or dismissed, the panel has already done whatever was going to happen.
        Picked::Handled
    }

    /// `authenticateServer(serverName, config, ctx, signal, runtime)` (`commands.ts:245-333`).
    ///
    /// Every guard, message and level below is upstream's, in upstream's order. The one addition is
    /// the abort arm: `commands.ts:328` rethrows an abort out of the `catch`, which here would only
    /// become a `command:mcp-auth: …` error notice for a cancellation the user asked for, so it
    /// answers a silent outcome instead.
    ///
    /// # What makes the URL reach the user
    ///
    /// `options.on_authorization_url` (see [`Self::authorization_url_hook`]). Without it
    /// `crate::oauth::authenticate` falls back to `tracing::info!`, which in a TUI session is
    /// invisible — so the command would open a browser (or fail to) and then sit there with nothing
    /// on screen. That fallback is right for the model-facing
    /// `mcp({action:"auth-start"})` route, which returns the URL in the tool result; it is wrong
    /// for a human at a prompt, and installing the hook is the difference.
    ///
    /// # What is deliberately NOT installed: `on_authorization_input`
    ///
    /// Upstream also passes `onAuthorizationInput`, a confirm-then-input prompt that lets a user on
    /// a remote machine paste the callback URL back. **One** thing is missing for it here, and it is
    /// outside this unit: `cyrup_ext::HostServices::input` is a blocking round trip whose only
    /// cancellation lever is `DialogOptions::signal_id`, a guest-side registry id a native caller
    /// cannot mint — and [`crate::owner::McpDialog::input`] passes
    /// `DialogOptions::default()`, so the token is never set. The hook's
    /// contract is that its [`cyrup_core::CancelToken`] dismisses the prompt the moment the loopback
    /// callback wins the race, and a prompt that cannot be dismissed would be left on screen after
    /// the flow had already completed. Installing it therefore needs
    /// [`crate::owner::McpDialog::input`] to take a `CancelToken` first.
    ///
    /// The second blocker this note used to carry — that `McpDialog` had no `input` verb at all — is
    /// **gone**: MCP-471's dialog arms added it. Only the cancellation lever remains.
    ///
    /// Leaving the hook `None` is the documented behaviour — the
    /// flow simply awaits the loopback callback — and the notice this handler prints names the
    /// reachable manual route (`mcp({action:"auth-complete"})`, `crate::proxy::execute_auth_complete`)
    /// for the remote case.
    pub(crate) async fn authenticate_server(
        &self,
        state: &Arc<McpState>,
        server_name: &str,
        ctx: &HostCtx,
    ) -> AuthCommandOutcome {
        // `const ui = ctx.hasUI ? ctx.ui : undefined; if (!ui) return { ok: false, … }`. The state's
        // handle is the fenced one the flow will notify through, so its absence is the same refusal.
        let Some(ui) = ctx.has_ui.then(|| state.ui.clone()).flatten() else {
            return AuthCommandOutcome::failed(
                AUTH_REQUIRES_INTERACTIVE.to_string(),
                cyrup_ext::NotifyKind::Error,
            );
        };
        let Some(definition) = state.config.mcp_servers.get(server_name).cloned() else {
            return AuthCommandOutcome::failed(
                format!("Server \"{server_name}\" not found in config"),
                cyrup_ext::NotifyKind::Error,
            );
        };
        if definition.is_disabled() {
            return AuthCommandOutcome::failed(
                format!(
                    "Server \"{server_name}\" is disabled. Run /mcp enable {server_name}, then /reload."
                ),
                cyrup_ext::NotifyKind::Warning,
            );
        }
        if !crate::oauth::supports_oauth(&definition) {
            // CYRUP-DELTA: upstream keeps TWO strings here — `msg_not_oauth` returns one line and
            // the notify shows two (`commands.ts:268-274`). cyrup carries the two-line form for
            // both. The returned message reaches the caller only to be notified or surfaced in an
            // outcome, so the one-line variant had no reader; a second literal that nothing
            // distinguishes is the parallel-vocabulary defect `#91` swept. Recorded rather than
            // silently collapsed: if a surface ever needs the short form, this is where it splits.
            return AuthCommandOutcome::failed(
                format!(
                    "Server \"{server_name}\" does not use OAuth authentication.\nSet \"auth\": \"oauth\" or omit auth for auto-detection."
                ),
                cyrup_ext::NotifyKind::Error,
            );
        }

        // `resolveServerUrl(definition)` is INSIDE upstream's `try`, so a missing `${VAR}` lands in
        // the catch as `Failed to authenticate …` rather than as the no-URL message.
        let server_url = match crate::credentials::resolve_server_url(
            &definition,
            &crate::credentials::process_env(),
        ) {
            Err(error) => {
                return AuthCommandOutcome::failed(
                    failed_to_authenticate(server_name, &error.to_string()),
                    cyrup_ext::NotifyKind::Error,
                );
            }
            Ok(url) => url.filter(|url| !url.is_empty()),
        };
        let Some(server_url) = server_url else {
            return AuthCommandOutcome::failed(
                format!(
                    "Server \"{server_name}\" has no URL configured (OAuth requires HTTP transport)"
                ),
                cyrup_ext::NotifyKind::Error,
            );
        };

        // `signal ??= ctx.signal` — the owner's token is the command's abort, and it is what
        // `shutdown_oauth` cancels on a session replacement.
        let cancel = self
            .owner()
            .map_or_else(cyrup_core::CancelToken::new, |owner| owner.token());

        // `ui.setStatus("mcp-auth", `Authenticating ${serverName}...`)`.
        cyrup_ext::host::HostServices::set_status(
            &*ui,
            AUTH_STATUS_KEY,
            Some(&format!("Authenticating {server_name}...")),
        );

        let mut options = state.auth_options(&self.dirs, &cancel);
        options.on_authorization_url =
            Some(Self::authorization_url_hook(server_name, Arc::clone(&ui)));
        // Production leaves this alone and keeps `OpenerLauncher`. The URL is surfaced by the hook
        // above BEFORE the handoff either way, so a launcher that does nothing loses nothing.
        if let Some(launcher) = &self.browser_launcher {
            options.launcher = Arc::clone(launcher);
        }
        let result =
            crate::oauth::authenticate(server_name, &server_url, Some(&definition), &options).await;

        // `finally { if (!signal?.aborted) ui.setStatus("mcp-auth", undefined); }` — an aborted
        // command leaves the status alone because the generation that owns the status bar is gone.
        if !cancel.is_cancelled() {
            cyrup_ext::host::HostServices::set_status(&*ui, AUTH_STATUS_KEY, None);
        }

        match result {
            Ok(crate::oauth::AuthStatus::Authenticated) => AuthCommandOutcome::ok(format!(
                "OAuth authentication successful for \"{server_name}\"."
            )),
            Ok(_) => AuthCommandOutcome::failed(
                format!("OAuth authentication failed for \"{server_name}\"."),
                cyrup_ext::NotifyKind::Error,
            ),
            Err(error) if crate::abort::is_abort_error(&error, Some(&cancel)) => {
                AuthCommandOutcome::silent()
            }
            Err(error) => AuthCommandOutcome::failed(
                failed_to_authenticate(server_name, &error.to_string()),
                cyrup_ext::NotifyKind::Error,
            ),
        }
    }

    /// `options.onAuthorizationUrl` (`commands.ts:290-297`) — surface the authorization URL
    /// **before** the browser is opened.
    ///
    /// The flow calls this and only then hands the URL to the launcher
    /// (`crate::oauth::authenticate_inner`, "always surface the URL first"), so a user whose
    /// machine has no browser — or whose browser cannot reach the loopback listener — is never
    /// stranded looking at a blank screen.
    ///
    /// The handle is [`McpState::ui`], the generation's **fenced** services handle: once the owner
    /// stops, `notify` is inert, so a URL produced by a superseded generation's flow cannot paint
    /// into the session that replaced it.
    ///
    /// Nothing secret crosses here. An authorization URL is designed to be read aloud — it carries
    /// the client id, the PKCE **challenge** (never the verifier) and the CSRF state, and the code
    /// it eventually returns arrives on the loopback listener, not through this text.
    fn authorization_url_hook(
        server_name: &str,
        ui: Arc<crate::owner::OwnedServices>,
    ) -> crate::oauth::AuthorizationUrlHook {
        let server_name = server_name.to_string();
        Arc::new(move |authorization_url: String| {
            let server_name = server_name.clone();
            let ui = Arc::clone(&ui);
            Box::pin(async move {
                cyrup_ext::host::HostServices::notify(
                    &*ui,
                    &authorization_url_notice(&server_name, &authorization_url),
                    cyrup_ext::NotifyKind::Info,
                );
                Ok(())
            })
        })
    }

    /// `reconnectServer(state, ctx, name)` (`commands.ts:150-215`) — close, connect, and commit the
    /// metadata, so the credential the flow just stored is the one the connection uses.
    ///
    /// **Delegated, not re-derived.** [`crate::proxy::execute_connect`] is that function's ported
    /// body: it closes a live connection, connects, and runs the eight-step metadata commit in
    /// upstream's order — store metadata, prompts iff discovery succeeded, instructions
    /// set-or-**delete**, cache write, `notifyToolMetadataUpdated`, keep-alive mark, clear failure,
    /// status bar. That notification is what drives `install_surface_sync` ->
    /// [`Self::sync_tool_surface`], so the newly authorized server's tools reach the model without
    /// a restart — the last step of journey B. A second hand-written reconnect here would fork that
    /// commit order.
    ///
    /// A `needs-auth` result after a successful authentication is not a contradiction and is
    /// reported as upstream reports it (`commands.ts:178`): the token was stored but the server
    /// still refused it, which is the one outcome that must not be silently rendered as success.
    async fn reconnect_after_auth(&self, server_name: &str) -> AuthCommandOutcome {
        let Some(ctx) = self.proxy_ctx() else {
            return AuthCommandOutcome::failed(
                format!(
                    "OAuth credentials were stored for \"{server_name}\", but MCP is not initialized; the connection was not retried."
                ),
                cyrup_ext::NotifyKind::Warning,
            );
        };
        self.reconnect_one(&ctx, server_name).await
    }

    /// One connect-and-report step — `reconnectServer`'s try/catch (`commands.ts:169-221`) without
    /// its caller-specific "not initialized" refusal.
    ///
    /// Extracted from [`Self::reconnect_after_auth`] so `/mcp reconnect`
    /// ([`McpExtension::arm_reconnect`](crate::McpExtension)) reuses it instead of standing up a
    /// second copy of the eight-step commit. The two callers differ only in the message they give
    /// when there is no [`crate::proxy::ProxyCtx`] — the auth path names the credential it just
    /// stored, the command path does not — so that guard stays with each caller and this function
    /// takes the context already in hand.
    pub(crate) async fn reconnect_one(
        &self,
        ctx: &Arc<crate::proxy::ProxyCtx>,
        server_name: &str,
    ) -> AuthCommandOutcome {
        let cancel = self
            .owner()
            .map_or_else(cyrup_core::CancelToken::new, |owner| owner.token());
        let connected = crate::proxy::execute_connect(ctx, server_name, &cancel).await;
        let result = match connected {
            Ok(result) => result,
            Err(error) => {
                return AuthCommandOutcome::failed(
                    format!("Failed to connect to \"{server_name}\": {error}"),
                    cyrup_ext::NotifyKind::Error,
                );
            }
        };
        match ctx.env.get_connection(server_name) {
            Some(crate::proxy::ConnectionStatus::Connected) => {
                let tools = ctx
                    .state
                    .tool_metadata
                    .lock()
                    .map_or(0, |metadata| metadata.get(server_name).map_or(0, Vec::len));
                let resources = ctx
                    .state
                    .resource_counts
                    .lock()
                    .map_or(0, |counts| counts.get(server_name).copied().unwrap_or(0));
                AuthCommandOutcome::ok(format!(
                    "MCP: Reconnected to {server_name} ({tools} tools, {resources} resources)"
                ))
            }
            Some(crate::proxy::ConnectionStatus::NeedsAuth) => AuthCommandOutcome::failed(
                format!("MCP: {server_name} requires OAuth. Run /mcp-auth {server_name} first."),
                cyrup_ext::NotifyKind::Warning,
            ),
            _ => AuthCommandOutcome::failed(
                connect_failure_message(&result)
                    .unwrap_or_else(|| format!("Failed to connect to \"{server_name}\".")),
                cyrup_ext::NotifyKind::Warning,
            ),
        }
    }
}

// =================================================================================================
// MCP-334 — the `/mcp-auth` handler's vocabulary
// =================================================================================================

/// `ui.setStatus("mcp-auth", …)`'s key (`commands.ts:286`, `:332`). The key is what pairs the
/// `Some(text)` that raises the status line with the `None` that clears it.
const AUTH_STATUS_KEY: &str = "mcp-auth";

/// `commands.ts:254` — `/mcp-auth` in a session with no renderer.
///
/// The authorization-code grant needs a browser and a human; `settings.autoAuth` plus a
/// `client_credentials` grant is the headless route, and it runs from the tool layer
/// (`crate::proxy::attempt_auto_auth`), not from a slash command.
const AUTH_REQUIRES_INTERACTIVE: &str = "OAuth authentication requires an interactive session.";

/// `index.ts:659` — a bare `/mcp-auth` against a programmatic (in-memory SDK) config.
///
/// The picker resolves servers from the on-disk configuration; a caller who supplied the config
/// object has no such document, so the only workable form is the one that names its target.
const PROGRAMMATIC_CONFIG_AUTH_HINT: &str =
    "Use /mcp-auth <server> to authenticate a server from the in-memory SDK config.";

/// `commands.ts:627` — the bare `/mcp-auth` with nothing to offer.
const NO_OAUTH_CAPABLE_SERVERS: &str = "No OAuth-capable MCP servers are configured.";

/// One `/mcp-auth` step's result — upstream's `McpAuthResult` (`commands.ts:243`) plus the
/// notification level, which upstream carries implicitly by calling `ui.notify` at the site.
///
/// The level cannot be recovered from `ok` alone: a disabled server and a missing one are both
/// failures but upstream reports the first at `warning` and the second at `error`, and a handler
/// that flattened them would either shout about a routine misconfiguration or whisper a real fault.
pub(crate) struct AuthCommandOutcome {
    /// `result.ok` — whether the step succeeded. The `/mcp-auth` handler reconnects on `true` only.
    pub(crate) ok: bool,
    /// The user-facing text. **Empty means say nothing** — the abort arm, where the user cancelled
    /// and a notice would be noise.
    pub(crate) message: String,
    /// The level [`notify`] uses when a UI is attached.
    pub(crate) kind: cyrup_ext::NotifyKind,
}

impl AuthCommandOutcome {
    /// A success, reported at `info`.
    fn ok(message: String) -> Self {
        Self {
            ok: true,
            message,
            kind: cyrup_ext::NotifyKind::Info,
        }
    }

    /// A failure at the level upstream reports it.
    fn failed(message: String, kind: cyrup_ext::NotifyKind) -> Self {
        Self {
            ok: false,
            message,
            kind,
        }
    }

    /// A failure with nothing to say — the user's own cancellation.
    fn silent() -> Self {
        Self {
            ok: false,
            message: String::new(),
            kind: cyrup_ext::NotifyKind::Info,
        }
    }
}

/// What the bare `/mcp-auth` resolved to.
///
/// **There is no `Server(String)` variant, and its absence is the point.** The bare form opens the
/// `auth_only` panel, which runs the OAuth flow *and* the post-auth reconnect itself through
/// [`crate::ui::McpPanelCallbacks`] — the same `authenticate_server` and `reconnect_one` the named
/// form calls, reached from inside the overlay. So the bare form never hands a server name back for
/// the caller to act on: by the time the overlay closes there is nothing left to do.
/// `openMcpAuthPanel` likewise returns `{ configChanged: false }` and no name.
enum Picked {
    /// One of `openMcpAuthPanel`'s three early returns, already phrased.
    Refused(AuthCommandOutcome),
    /// The panel ran. Whether the user authenticated or dismissed it, the work is finished and the
    /// panel has already said whatever there was to say on screen.
    Handled,
}

/// `commands.ts:325` — the `catch` arm's wording, with the message sanitized.
///
/// The interpolated text can come from a remote authorization server (an error body, a metadata
/// document) and lands in a terminal, so it goes through [`crate::ui::sanitize_terminal_text`]
/// exactly as `logoutServer` sanitizes its own (`commands.ts:355`). An escape sequence smuggled
/// through an OAuth error would otherwise repaint the user's screen.
fn failed_to_authenticate(server_name: &str, message: &str) -> String {
    format!(
        "Failed to authenticate \"{server_name}\": {}",
        crate::ui::sanitize_terminal_text(message)
    )
}
/// `terminalHyperlink(label, url)` (`commands.ts:27-29`) — OSC 8 with both halves sanitized FIRST.
///
/// The order is load-bearing and cannot be reversed: [`crate::ui::sanitize_terminal_text`] opens
/// with `strip_osc_sequences`, so sanitizing the finished sequence would erase the link entirely.
/// Sanitize the parts, then build the escape.
fn terminal_hyperlink(label: &str, url: &str) -> String {
    format!(
        "\u{1b}]8;;{}\u{1b}\\{}\u{1b}]8;;\u{1b}\\",
        crate::ui::sanitize_terminal_text(url),
        crate::ui::sanitize_terminal_text(label),
    )
}

/// `options.onAuthorizationUrl`'s notice (`commands.ts:291-296`).
///
/// # The one adapted sentence, and why
///
/// Upstream's second paragraph ends *"copy the full localhost URL from the browser address bar and
/// paste it into Pi"*, which is an instruction about upstream's `onAuthorizationInput` prompt.
/// `McpExtension::authenticate_server` documents why that prompt is not installed here, so
/// promising it would send a remote user looking for a dialog that never opens. The sentence
/// instead names the route that **is** wired end to end — `mcp({action:"auth-complete"})`, whose
/// own instructions (`crate::proxy::format_manual_auth_instructions`) use this same call shape —
/// so the two texts tell a user the same thing.
///
/// The URL is sanitized for the same reason [`failed_to_authenticate`]'s message is: it is built
/// from a remote authorization server's metadata and is about to be printed to a terminal. That
/// sanitization happens INSIDE [`terminal_hyperlink`] — see its doc for why the order cannot be
/// reversed.
///
/// Upstream wraps the URL as `terminalHyperlink(authorizationUrl, authorizationUrl)`
/// (`commands.ts:292`) — label and target both the URL — so a terminal that understands OSC 8 makes
/// it clickable and one that does not renders the label, which is the same URL. The plain-text
/// reading is identical either way.
fn authorization_url_notice(server_name: &str, authorization_url: &str) -> String {
    let url = terminal_hyperlink(authorization_url, authorization_url);
    format!(
        "Open this URL to authenticate {server_name}:\n\n{url}\n\nAfter approving, authentication \
         completes automatically if the browser can reach its localhost callback. On a remote \
         machine, copy the full redirected localhost URL from the address bar and send it back \
         with:\nmcp({{ action: \"auth-complete\", server: \"{server_name}\", args: {{ redirectUrl: \
         \"PASTE_REDIRECT_URL_HERE\" }} }})"
    )
}

/// The `message` [`crate::proxy::execute_connect`] puts in `details` on every failure arm
/// (`proxy/auth.rs`'s `auth_required`, `aborted` and `connect_failed` branches all insert it).
///
/// Read from `details` rather than from `content` because the details map is the structured half —
/// the text block is a rendered sentence that already wraps the same string.
fn connect_failure_message(result: &cyrup_core::ToolResult) -> Option<String> {
    result
        .details
        .as_ref()?
        .get("message")?
        .as_str()
        .map(str::to_string)
}

/// Notify through a services handle at `kind`, skipping an empty message.
///
/// The skip is [`AuthCommandOutcome::silent`]'s contract: a blank notification is a visible empty
/// row in the transcript, which is worse than the silence the abort arm asked for.
fn notify(
    services: &Arc<dyn cyrup_ext::host::HostServices>,
    message: &str,
    kind: cyrup_ext::NotifyKind,
) {
    if message.is_empty() {
        return;
    }
    services.notify(message, kind);
}

/// Deliver one `/mcp-auth` message on whichever channel the session has.
///
/// With a services handle the message is notified **at its own level** and the command answers
/// `Ok(None)`; with none it rides `execute_command`'s return channel, which the session surfaces as
/// `Info`. The two are exclusive, so nothing is ever printed twice. See
/// [`McpExtension::on_mcp_auth_command`] for why the level is what decides.
fn surface(
    services: Option<&Arc<dyn cyrup_ext::host::HostServices>>,
    message: String,
    kind: cyrup_ext::NotifyKind,
) -> Result<Option<String>, ExtError> {
    match services {
        Some(services) => {
            notify(services, &message, kind);
            Ok(None)
        }
        None if message.is_empty() => Ok(None),
        None => Ok(Some(message)),
    }
}

/// Join two `/mcp-auth` lines for the no-UI return channel, dropping an empty half.
fn join_lines(first: &str, second: &str) -> String {
    match (first.is_empty(), second.is_empty()) {
        (true, _) => second.to_string(),
        (_, true) => first.to_string(),
        _ => format!("{first}\n{second}"),
    }
}

/// [`cyrup_ext::native::ExtMode`] as `ctx.mode`'s string, for
/// [`crate::runtime::ContextSnapshot::mode`].
///
/// Only `"tui"` is load-bearing: [`crate::runtime::ContextSnapshot::is_tui_mode`] is
/// `has_ui && mode == "tui"`, and that is what gates URL elicitation. The other three exist so a
/// diagnostic reading the snapshot sees the mode the session is actually in.
pub(crate) const fn mode_str(mode: cyrup_ext::native::ExtMode) -> &'static str {
    match mode {
        cyrup_ext::native::ExtMode::Tui => "tui",
        cyrup_ext::native::ExtMode::Rpc => "rpc",
        cyrup_ext::native::ExtMode::Json => "json",
        cyrup_ext::native::ExtMode::Print => "print",
    }
}

impl std::fmt::Debug for McpExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpExtension")
            .field("id", &self.id)
            .field("generation", &self.generation())
            .field("agent_dir", &self.dirs.agent_dir())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl NativeExtension for McpExtension {
    fn id(&self) -> ExtensionId {
        self.id.clone()
    }

    /// **Ambient — `true`, and it is load-bearing.**
    ///
    /// `pi-mcp-adapter` is an *installed package* upstream, living in the PATH tier that
    /// `noExtensions` collapses (`resource-loader.ts:451-452`: `const extensionPaths =
    /// this.noExtensions ? cliEnabledExtensions : this.mergePaths(...)`). cyrup compiles in what pi
    /// installs, and `native_survives_no_extensions` consults exactly this method to implement
    /// `--no-extensions`. Returning `false` — the default, meaning "the embedder named me
    /// explicitly", which is pi's INLINE factory tier — would make `--no-extensions` mean something
    /// different in the two products. The one exception is an adapter `-e builtin:mcp` named
    /// ([`Self::loaded_explicitly`]): that path is in `cliEnabledExtensions`, which the flag keeps.
    fn is_ambient(&self) -> bool {
        !self.explicit
    }

    /// Hidden from the startup `[Extensions]` listing, explicit or not (EXT-092): cyrup attaches
    /// this adapter only as `builtin:mcp` (`session_launch::BuiltinSelection`, EXT-094), and pi
    /// sets `extension.hidden = true` on every extension its `builtin:<name>` branch loads,
    /// default and `-e builtin:mcp` alike (`loadExtensionPaths`, `core/resource-loader.ts:741`
    /// @f1b2e77f5; `mcp` is a `builtin: true` entry, `extensions/index.ts`).
    fn is_hidden(&self) -> bool {
        true
    }

    // `decides_project_trust` is deliberately NOT overridden, and the default `false` is the whole
    // point (MCP-001). A native that opts into the pre-trust bootstrap pass has its `init` run
    // **twice on the very same object** — cyrup has no re-instantiation for a native, unlike pi,
    // whose module cache holds factories and builds a fresh `Extension` per pass. This `init` is not
    // idempotent in that sense: it spawns the eager/keep-alive pre-warm task, so a second pass would
    // start a second pre-warm against the same servers. The adapter has no `project_trust` vote to
    // cast, so it has nothing to gain from the pass either.

    /// The registration window — and **it must never return `Err`**.
    ///
    /// A native extension's failing `init()` is marked a fatal startup diagnostic by the session
    /// builder, and every mode arm turns that into `dispose(); exit 1`. Upstream's
    /// `installMcpAdapter` cannot fail: every disk read it performs is defensive. So a malformed
    /// `mcp.json` or `mcp-cache.json` degrades to an empty surface here, never to an `Err`
    /// (MCP-003).
    async fn init(&self, api: &mut InitApi) -> Result<(), ExtError> {
        let config = self
            .programmatic_config
            .clone()
            .unwrap_or_else(|| self.load_time_config());

        // A NEW generation gets a NEW executor: this pass mints fresh tool objects, and the
        // dispatch they read is installed once this generation's `McpState` exists.
        let surface: RegisteredSurface = crate::registration::register_surface(
            api,
            &self.dirs,
            &config,
            Arc::new(crate::registration::ToolDispatch::default()),
        );
        tracing::debug!(
            "MCP: registered {} tool(s) and {} command(s) from disk",
            surface.tool_names.len(),
            surface.command_names.len()
        );

        // ADOPT the surface. A pass that registers tools and then drops what it registered is not
        // idempotent in cyrup's sense: `init` re-runs on the SAME object for every session
        // generation (the crate docs' ordering inversion, MCP-014), so these three slots are the
        // extension's memory of what the model was last shown. `registeredDirectTools` is what
        // MCP-036's diff compares a fingerprint against, `proxyToolDescription` is what MCP-043
        // compares to avoid re-registering identical bytes — the check that keeps the provider's
        // prompt-cache prefix valid across a reconnect — and `registeredPromptCommands` is
        // MCP-039's dedup set. Replaced wholesale rather than merged: a pass re-reads the config and
        // the cache from disk, so its surface is the whole truth for this generation.
        //
        // `dispatch` is the load-bearing one. It is the ONLY handle to the `Arc<ToolDispatch>` that
        // this pass's tools closed over; letting it fall out of scope here would strand every tool
        // registered above on the `MCP not initialized` arm with no way to ever bind them.
        if let Ok(mut slot) = self.registered_direct_tools.lock() {
            *slot = surface.direct_tool_fingerprints.clone();
        }
        if let Ok(mut slot) = self.lazy_direct_tools.lock() {
            slot.clone_from(&surface.lazy_tools);
        }
        if let Ok(mut slot) = self.registered_prompt_commands.lock() {
            *slot = surface
                .prompt_commands
                .iter()
                .map(|spec| (spec.command_name.clone(), spec.server_name.clone()))
                .collect();
        }
        if let Ok(mut slot) = self.proxy_tool_description.lock() {
            slot.clone_from(&surface.proxy_description);
        }
        if let Ok(mut slot) = self.dispatch.lock() {
            *slot = Some(Arc::clone(&surface.dispatch));
        }
        // MCP-238 — resolved from the SAME early config the surface was registered from, and never
        // re-read after this point.
        if let Ok(mut slot) = self.render_options.lock() {
            *slot = config.settings.as_ref().map_or_else(
                crate::renderers::McpToolRenderOptions::default,
                crate::renderers::resolve_mcp_tool_render_options,
            );
        }

        // Renderers are DECLARED inside `register_surface`, beside each registration (MCP-036).
        // They used to be declared here, in a second loop over `surface.tool_names` — which worked
        // only because `init` was the sole caller. HA-1 gave the same pass a second, late caller
        // with no such loop, so a declaration that lives outside the pass exists on one path and
        // not the other.

        // `startLoadTimeInitialization` (MCP-012): pre-warm ONLY when some enabled server declares
        // `lifecycle: "eager" | "keep-alive"`. Everything else connects lazily on first call, which
        // is what keeps a cold start from paying for N subprocess handshakes.
        if crate::runtime::needs_load_time_initialization(&config) {
            tracing::debug!("MCP: eager/keep-alive servers configured — pre-warm pending");
        }

        Ok(())
    }

    /// The four subscribed seams (see [`crate::registration::SUBSCRIBED_EVENTS`]).
    ///
    /// `ToolResult` is `error-signal.ts`'s `toolErrorOverride`: a returned MCP failure is re-flagged
    /// as an error with `HookOutcome::Mutate(EventPatch::ToolResult { is_error: Some(true), .. })`,
    /// whose `apply_patch` leaves `content` and `details` untouched when `None` (MCP-045).
    ///
    /// `Input` is [`Self::on_input`] — `index.ts:489-511`'s pre-turn convergence. It returns
    /// [`HookOutcome::Noop`] because upstream's handler returns nothing: it gates the turn by
    /// *taking time*, and never transforms the submission's text or images.
    async fn on_event(&self, ev: &HostEvent, ctx: &HostCtx) -> HookOutcome {
        let outcome = match ev {
            HostEvent::SessionStart { reason, .. } => {
                self.on_session_start(reason, ctx).await;
                HookOutcome::Noop
            }
            HostEvent::Input { .. } => {
                self.on_input(ctx).await;
                HookOutcome::Noop
            }
            HostEvent::ToolCall {
                call_id,
                name,
                input,
            } => self.on_tool_call(call_id, name, input, ctx).await,
            // MCP-628 — a `codemode` or `tool_search` call that went ahead without servers still
            // connecting says so in its own result, which is the one place a `-p` run's model
            // reads. The content is appended, so the structured content is handed back with it.
            HostEvent::ToolResult {
                call_id,
                name,
                content,
                structured_content,
                ..
            } if (name == CODEMODE_TOOL || name == TOOL_SEARCH_TOOL)
                && let Some(missing) = self.take_note(call_id) =>
            {
                let mut content = content.clone();
                content.push(cyrup_core::Content::text(still_connecting_note(&missing)));
                HookOutcome::Mutate(cyrup_ext::EventPatch::ToolResult {
                    content: Some(content),
                    details: None,
                    structured_content: structured_content.clone().map(Box::new),
                    is_error: None,
                    usage: None,
                    terminate: None,
                })
            }
            HostEvent::SessionShutdown { reason, .. } => {
                self.on_session_shutdown(reason, ctx).await;
                HookOutcome::Noop
            }
            // `error-signal.ts:13-21` `toolErrorOverride` — re-flag EXACTLY two `details.error`
            // codes (MCP-045). A failed MCP tool call is RETURNED, not thrown, so without this the
            // agent records it as a success (`error-signal.ts:4-6`).
            //
            // `auth_required` is deliberately NOT one of them (`error-signal.ts:10-11`): it is a
            // prompt to run `/mcp-auth`, not a tool failure, and flagging it would make the model
            // retry instead of authenticate.
            //
            // The `is_error: false` guard is cyrup-only and observably identical to upstream:
            // `toolErrorOverride` returns `{isError: true}` for an already-flagged result too, and
            // `apply_patch` would then write `true` over `true`.
            //
            // The two-code list itself lives in ONE place — `McpErrorCode::is_tool_error_override`
            // (`proxy/error_vocab.rs`), reached here through `tool_error_override`, which is the
            // direct port of `toolErrorOverride(details)`. Inlining the `matches!` here forked the
            // vocabulary: `error_vocab`'s copy is the one the code-table test pins, so a divergence
            // would have been invisible to it.
            HostEvent::ToolResult {
                details: Some(details),
                is_error: false,
                ..
            } if crate::proxy::error_vocab::tool_error_override(Some(details)) == Some(true) => {
                // `content` / `details` / `usage` stay `None` so `apply_patch`
                // (`contract.rs:96-113`) leaves them untouched — that is the whole reason the patch
                // is four `Option`s rather than a replacement.
                HookOutcome::Mutate(cyrup_ext::EventPatch::ToolResult {
                    content: None,
                    details: None,
                    structured_content: None,
                    is_error: Some(true),
                    usage: None,
                    terminate: None,
                })
            }
            _ => HookOutcome::Noop,
        };
        // MCP-471 — record the dispatch context so a consent dialog opened LATER, from a path that
        // carries no `HostCtx` of its own (`Tool::execute` for the gateway and the direct tools,
        // `ClientHandler::create_message` for sampling), can still take the `#[must_use]`
        // `begin_human_wait` guard. `HumanWaitGate::begin` is private to `cyrup-ext` and reachable
        // only through a ctx, so this is the only producer there can be.
        //
        // AFTER the match, and it covers every dispatch EXCEPT the first `SessionStart` — which is
        // exactly why `commit_initialization` records the ctx itself. `on_session_start` spawns the
        // build rather than awaiting it (the 5-second dispatch budget drops a handler that outlives
        // it), so on that first event there is no committed state here to record onto and this
        // block is a no-op. Every later dispatch refreshes the slot through this line. See
        // `McpState::human_wait_ctx` for why storing a ctx past its own dispatch is sound (the gate
        // is one shared `Arc` per native handle, and the fields that go stale are never read
        // through this slot).
        if let Some(state) = self.state() {
            state.set_human_wait_ctx(ctx);
        }
        outcome
    }

    /// Service the slash commands this extension registers.
    ///
    /// `/mcp-auth` (MCP-334) and `/mcp` (`crate::commands`) are both routed. The per-server prompt
    /// commands keep the trait's default answer — `native extension has no handler for command …` —
    /// because their dispatcher is MCP-039 and is not ported; reproducing that error verbatim here
    /// is what keeps overriding this method from changing their behaviour.
    ///
    /// **The name is matched on its base.** `cyrup_ext`'s facade disambiguates two extensions
    /// registering the same command into `mcp-auth:1` / `mcp-auth:2` (SEAM-048, pi's
    /// `resolveRegisteredCommands`) and dispatches with the REGISTERED name, so an exact comparison
    /// against the constant would leave this extension unable to service its own command whenever
    /// something else registered the name first.
    async fn execute_command(
        &self,
        name: &str,
        args: &str,
        ctx: &HostCtx,
    ) -> Result<Option<String>, ExtError> {
        let base = name.split(':').next().unwrap_or(name);
        if base == crate::registration::MCP_AUTH_COMMAND {
            return self.on_mcp_auth_command(args, ctx).await;
        }
        if base == crate::registration::MCP_COMMAND {
            return self.on_mcp_command(args, ctx).await;
        }
        Err(ExtError::Component(format!(
            "native extension has no handler for command `{name}`"
        )))
    }

    async fn request(
        &self,
        method: &str,
        params: &serde_json::Value,
        ctx: &HostCtx,
    ) -> Option<Result<serde_json::Value, ExtError>> {
        crate::host_requests::answer(self, method, params, ctx).await
    }

    /// `renderCall` for every name [`crate::registration::register_surface`] declared a renderer
    /// for — the gateway tool and each direct tool (MCP-237, MCP-241, MCP-243).
    ///
    /// [`crate::renderers::render_call`] splits on
    /// [`crate::registration::PROXY_TOOL_NAME`]: the gateway gets
    /// `formatMcpProxyToolCallLines`' seven branches, everything else gets
    /// `formatMcpDirectToolCallLines`.
    /// MCP-041 — `/mcp`'s dynamic argument completions.
    ///
    /// This is the seam the TUI already drives: `App::refresh_extension_completions` calls
    /// `ExtensionHost::command_completions`, which routes the native tier **first** and lands here.
    /// Opting in with `InitApi::add_autocomplete` (done at registration) is what puts `/mcp` in the
    /// front-end's table; without it this method is never asked.
    async fn argument_completions(
        &self,
        name: &str,
        prefix: &str,
    ) -> Result<Vec<String>, ExtError> {
        Ok(crate::commands::argument_completions(self, name, prefix))
    }

    fn render_call(&self, key: &str, call: &serde_json::Value) -> Option<serde_json::Value> {
        crate::renderers::render_call(key, call, self.render_options())
    }

    /// `renderResult` (MCP-239, MCP-240, MCP-242).
    ///
    /// `toolsExpanded` is read from [`cyrup_ext::host::HostServices`] here rather than inside the
    /// renderer, which is what keeps [`crate::renderers::render_result`] a pure, synchronous
    /// projection — the host calls it on the UI's event path and an `async` renderer would stall
    /// the frame. A headless build has no services and collapses, which is the correct default.
    fn render_result(&self, key: &str, result: &serde_json::Value) -> Option<serde_json::Value> {
        crate::renderers::render_result(
            key,
            result,
            self.render_options(),
            self.host_services()
                .is_some_and(|services| services.tools_expanded()),
        )
    }

    /// Bind the live capability backend. Called **before** [`Self::init`], which is what makes an
    /// `init`-spawned background task legitimate.
    fn set_host_services(&self, services: Arc<dyn cyrup_ext::host::HostServices>) {
        // The last bind wins: a session replacement runs this again on the same extension with the
        // replacement's backend, ahead of its `init` (see the module docs' ordering inversion).
        self.host_services.bind(services);
    }

    /// Bind the post-`init` registration handle (HA-1 / MCP-037). Also called before
    /// [`Self::init`], and for the same reason: `init` may pre-warm an eager server, and the
    /// connection that completes must be able to surface the tools it discovered.
    fn set_late_registrar(&self, registrar: Arc<dyn cyrup_ext::LateRegistrar>) {
        if let Ok(mut slot) = self.late_registrar.lock() {
            *slot = Some(registrar);
        }
    }
}

/// The directories of a session, with [`cyrup_config::env::NO_MCP_FILES_VAR`] and
/// [`cyrup_config::env::MCP_DIRECT_ONLY_VAR`] taken into account.
#[must_use]
pub fn dirs_for_env(agent_dir: &Path, cwd: PathBuf) -> McpDirs {
    let mut dirs = McpDirs::new(agent_dir.to_path_buf(), cwd);
    if cyrup_config::env::mcp_files_disabled() {
        dirs = dirs.without_files();
    }
    if cyrup_config::env::mcp_direct_only() {
        dirs = dirs.direct_only();
    }
    dirs
}

/// The construction gate — `cyrup_mcp::mcp_extension_for_env(...)`, mirroring
/// `cyrup_ext_subagents::extension::subagent_extension_for_env`.
///
/// **This gate does not gate.** It returns `Some` unconditionally, and that is the port, not an
/// oversight: upstream `pi-mcp-adapter` is an installed package present in **every session of every
/// mode**, and switching it off is `--no-extensions`' job — which reaches it through
/// [`NativeExtension::is_ambient`], not through this function. The `Option` return exists so the
/// call sites in `crates/cyrup/src/main.rs` read identically to their three siblings, and so a
/// future gate (an opt-out env var, a child-mode carve-out) has somewhere to live that the callers
/// already handle.
///
/// Note in particular that this does **not** return `None` inside a subagent child. A child re-execs
/// `cyrup` in Print/Json mode and resolves its `mcp:` tool selectors against the *parent's*
/// `mcp-cache.json`; `MCP_DIRECT_TOOLS` then pins which servers it needs, and MCP-013's blocking
/// wait at `SessionStart` is what makes them present on the child's very first turn.
#[must_use]
pub fn mcp_extension_for_env(
    agent_dir: &Path,
    config: Option<McpConfig>,
    cwd: PathBuf,
) -> Option<Arc<dyn NativeExtension>> {
    let dirs = dirs_for_env(agent_dir, cwd);
    // `into_arc` — never a bare `Arc::new` — because it is what binds the self-handle the metadata
    // listener needs, and this coercion to `Arc<dyn NativeExtension>` is one-way.
    Some(McpExtension::with_config(dirs, config).into_arc() as Arc<dyn NativeExtension>)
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

    fn extension() -> McpExtension {
        McpExtension::new(McpDirs::new(
            PathBuf::from("/nonexistent/agent"),
            PathBuf::from("/w"),
        ))
    }

    #[tokio::test]
    async fn init_never_fails_and_registers_the_flag_and_commands() {
        let ext = extension();
        let mut api = InitApi::new();
        assert!(ext.init(&mut api).await.is_ok());
    }

    /// The renderer seam: `init` must *declare* a renderer for every tool it registers AND the
    /// extension must actually *serve* one, or every MCP row falls back to the host's own framing.
    /// Cut 2 landed `renderers.rs`; this pins that it is reachable through the trait.
    #[tokio::test]
    async fn the_registered_renderers_are_served_not_just_declared() {
        use serde_json::json;

        let ext = extension();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();

        // The gateway tool's call row — `formatMcpProxyToolCallLines`' `tool @ server` head.
        let proxy = ext
            .render_call(
                crate::registration::PROXY_TOOL_NAME,
                &json!({ "tool": "list_issues", "server": "linear", "args": {} }),
            )
            .expect("the gateway tool must render its own call row");
        assert!(
            proxy.to_string().contains("mcp call list_issues @ linear"),
            "{proxy}"
        );

        // Any other name takes the direct-tool formatter, which leads with the prefixed name.
        let direct = ext
            .render_call("linear_list_issues", &json!({ "state": "open" }))
            .expect("a direct tool must render its own call row");
        assert!(
            direct.to_string().contains("linear_list_issues"),
            "{direct}"
        );

        // The result side renders for both, and a headless build (no `HostServices`) collapses.
        assert!(
            ext.render_result(
                crate::registration::PROXY_TOOL_NAME,
                &json!({ "content": [{ "type": "text", "text": "ok" }] })
            )
            .is_some()
        );

        // MCP-238: the options are resolved once at `init`, from that generation's config.
        assert_eq!(
            ext.render_options().result_rendering,
            crate::config::ToolResultRendering::Compact,
            "no `mcp.json` on disk means the compact default"
        );
    }

    #[tokio::test]
    async fn init_survives_a_malformed_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mcp.json"), "{{{").unwrap();
        let ext = McpExtension::new(McpDirs::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
        ));
        let mut api = InitApi::new();
        assert!(
            ext.init(&mut api).await.is_ok(),
            "a stray `{{{{{{` must not crash cyrup"
        );
    }

    /// `init` must ADOPT what it registered, not drop it. `dispatch` is the one that would be an
    /// unrecoverable loss: it is the only handle to the `Arc<ToolDispatch>` every tool registered by
    /// this pass closed over, so without it MCP-214 has nowhere to install and every MCP tool call
    /// answers `MCP not initialized` for the life of the generation.
    #[tokio::test]
    async fn init_adopts_the_surface_it_registered() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("mcp.json"),
            r#"{"mcpServers":{"adopted":{"command":"/nonexistent/never","disabled":true}}}"#,
        )
        .unwrap();
        let ext = McpExtension::new(McpDirs::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
        ))
        .with_home(dir.path().to_path_buf());

        assert!(
            ext.dispatch().is_none(),
            "nothing is adopted before the first pass"
        );

        let mut api = InitApi::new();
        assert!(ext.init(&mut api).await.is_ok());

        let dispatch = ext
            .dispatch()
            .expect("the pass's executor slot survives `init`");
        assert!(
            !dispatch.is_installed(),
            "…un-installed, which is MCP-214's job"
        );
        // The cold-cache surface is proxy-only, so the description slot is seeded and the
        // direct-tool fingerprint map is empty — both are what the next pass diffs against.
        let description = ext
            .proxy_tool_description()
            .lock()
            .unwrap()
            .clone()
            .expect("MCP-043's identity check needs the bytes it last registered");
        assert!(
            description.contains("adopted"),
            "the seeded description is the one built from THIS config: {description}"
        );
        assert!(ext.registered_direct_tools().lock().unwrap().is_empty());
        assert!(ext.registered_prompt_commands().lock().unwrap().is_empty());

        // A second pass replaces the slots wholesale rather than accumulating — `init` re-reads
        // config and cache from disk, so its surface is the whole truth for that generation.
        let mut api = InitApi::new();
        assert!(ext.init(&mut api).await.is_ok());
        assert!(ext.dispatch().is_some());
        assert!(ext.registered_direct_tools().lock().unwrap().is_empty());
    }

    #[test]
    fn the_adapter_is_ambient_and_does_not_decide_project_trust() {
        let ext = extension();
        assert!(
            ext.is_ambient(),
            "--no-extensions must switch the adapter off"
        );
        assert!(
            !ext.decides_project_trust(),
            "opting in would run this non-idempotent init twice on the same object"
        );
    }

    #[test]
    fn the_gate_attaches_in_every_session() {
        assert!(
            mcp_extension_for_env(Path::new("/a"), None, PathBuf::from("/w")).is_some(),
            "upstream is an installed package present in every session of every mode"
        );
    }

    #[tokio::test]
    async fn session_shutdown_bumps_the_generation_and_clears_the_slots() {
        let ext = extension();
        assert_eq!(ext.generation(), 0);
        ext.on_session_shutdown("quit", &event_ctx()).await;
        assert_eq!(ext.generation(), 1);
        assert!(ext.state().is_none() && ext.owner().is_none());
    }

    // ── `pi.on("input")` — pre-turn keep-alive convergence (`index.ts:489-511`, `48799fa`) ────

    /// A submission with a state and a live owner must actually drive one convergence pass.
    ///
    /// The observation point is the **reconnect-failure callback**: with the manager seam still
    /// unbound (`ManagerSupervisor`'s MCP-100 bodies), a keep-alive server has no connection and
    /// `connect` fails, so `reportConnectionFailure` fires exactly once per pass. That the callback
    /// ran at all is the proof the handler reached `ensureConverged` — which is the whole of the
    /// fix, and the half that a missing [`crate::registration::SUBSCRIBED_EVENTS`] entry or a
    /// spawned-instead-of-awaited call would silently drop.
    #[tokio::test]
    async fn an_input_converges_the_keep_alive_servers_before_the_turn() {
        let owner = Arc::new(McpRuntimeOwner::new());
        let state = input_state(Arc::clone(&owner));
        state.lifecycle.register_server(
            "linear",
            crate::config::ServerEntry {
                lifecycle: Some(crate::config::ServerLifecycle::KeepAlive),
                url: Some("https://mcp.linear.app/sse".to_string()),
                ..Default::default()
            },
            None,
        );
        state.lifecycle.mark_keep_alive("linear");

        let converged = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&converged);
        state
            .lifecycle
            .set_reconnect_failure_callback(Arc::new(move |name, _error| {
                assert_eq!(name, "linear");
                flag.store(true, Ordering::Release);
            }));

        let ext = extension();
        *ext.owner.lock().unwrap() = Some(Arc::clone(&owner));
        *ext.state.lock().unwrap() = Some(Arc::clone(&state));

        assert!(matches!(
            ext.on_event(&input_event(), &event_ctx()).await,
            HookOutcome::Noop
        ));
        assert!(
            converged.load(Ordering::Acquire),
            "the submission must await one convergence pass, not merely schedule one"
        );
    }

    /// MCP-636 — a keep-alive server that takes 8 s to reconnect is back before the submission goes
    /// on, through the real dispatcher and its 5 s budget. Upstream awaits `ensureConverged` on
    /// `input` (`lifecycle.ts:127-137` @v5.2.0); here the pass was undeclared, so the budget cut the
    /// handler at 5 s with the reconnect still running and the turn went on without the server.
    /// Red at `83daabf4`: the dispatch returned at 5 s with `connected:slow` not yet logged.
    #[tokio::test(start_paused = true)]
    async fn a_keep_alive_server_that_takes_eight_seconds_to_reconnect_is_back_before_the_turn() {
        use cyrup_ext::{Dispatcher, NativeHandle, Subscriptions};

        let supervisor = crate::lifecycle::tests::FakeSupervisor::arc();
        *supervisor.connect_delay.lock().unwrap() = std::time::Duration::from_secs(8);
        let owner = Arc::new(McpRuntimeOwner::new());
        let manager = Arc::new(crate::state::McpServerManager::default());
        let lifecycle = Arc::new(crate::lifecycle::McpLifecycleManager::with_supervisor(
            Arc::clone(&manager),
            Arc::new(|_| false),
            Arc::clone(&supervisor) as Arc<dyn crate::lifecycle::ConnectionSupervisor>,
        ));
        let state = state_over(Arc::clone(&owner), manager, lifecycle);
        state.lifecycle.register_server(
            "slow",
            crate::config::ServerEntry {
                lifecycle: Some(crate::config::ServerLifecycle::KeepAlive),
                command: Some("slow-server".to_string()),
                ..Default::default()
            },
            None,
        );
        state.lifecycle.mark_keep_alive("slow");

        let ext = extension().into_arc();
        *ext.owner.lock().unwrap() = Some(Arc::clone(&owner));
        *ext.state.lock().unwrap() = Some(Arc::clone(&state));

        let handle = Arc::new(NativeHandle::new(
            Arc::clone(&ext) as Arc<dyn NativeExtension>,
            Subscriptions::empty().with(cyrup_ext::EventKind::Input),
            event_ctx(),
        ));
        let dispatcher = Dispatcher::new();
        dispatcher.add(handle).unwrap();

        let started = tokio::time::Instant::now();
        dispatcher
            .dispatch_notify(&input_event(), &cyrup_core::CancelToken::new())
            .await;

        assert_eq!(
            supervisor.log(),
            ["connect:slow", "connected:slow"],
            "the submission went on before the keep-alive server was back"
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(8));
    }

    /// The two guards that make the handler safe on a dead or unbuilt generation
    /// (`index.ts:490-491`, `:502`). Neither may panic, and neither may converge.
    #[tokio::test]
    async fn an_input_with_no_owner_or_a_stopped_owner_converges_nothing() {
        let ext = extension();
        // `if (!inputOwner?.isActive()) return` with `currentOwner === undefined`.
        assert!(matches!(
            ext.on_event(&input_event(), &event_ctx()).await,
            HookOutcome::Noop
        ));

        let owner = Arc::new(McpRuntimeOwner::new());
        let state = input_state(Arc::clone(&owner));
        state.lifecycle.register_server(
            "linear",
            crate::config::ServerEntry {
                lifecycle: Some(crate::config::ServerLifecycle::KeepAlive),
                ..Default::default()
            },
            None,
        );
        state.lifecycle.mark_keep_alive("linear");
        let converged = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&converged);
        state
            .lifecycle
            .set_reconnect_failure_callback(Arc::new(move |_name, _error| {
                flag.store(true, Ordering::Release);
            }));

        *ext.owner.lock().unwrap() = Some(Arc::clone(&owner));
        *ext.state.lock().unwrap() = Some(state);
        owner.begin_stop(Some("session replaced")).await.unwrap();

        let _ = ext.on_event(&input_event(), &event_ctx()).await;
        assert!(
            !converged.load(Ordering::Acquire),
            "a replaced generation must not gate the live session's turn"
        );
    }

    /// MCP-471's producer half: every dispatch records its ctx on the committed state, so a consent
    /// dialog opened later from a ctx-less path (`Tool::execute`, `ClientHandler::create_message`)
    /// can still take the P-3 budget-forgiveness guard.
    ///
    /// Recorded **after** the handler runs, because on a `SessionStart` there is no state to record
    /// onto until the build has returned — hence the "no state, no record, no panic" arm first.
    #[tokio::test]
    async fn every_dispatch_records_its_ctx_for_a_later_consent_dialog() {
        let ext = extension();
        // No committed state yet: the record is skipped, and the dispatch is unaffected.
        assert!(matches!(
            ext.on_event(&input_event(), &event_ctx()).await,
            HookOutcome::Noop
        ));

        let owner = Arc::new(McpRuntimeOwner::new());
        let state = input_state(Arc::clone(&owner));
        *ext.owner.lock().unwrap() = Some(Arc::clone(&owner));
        *ext.state.lock().unwrap() = Some(Arc::clone(&state));
        assert!(
            state.human_wait_ctx.lock().unwrap().is_none(),
            "nothing recorded before the first dispatch"
        );

        let ctx = event_ctx();
        let _ = ext.on_event(&input_event(), &ctx).await;

        let recorded = state
            .human_wait_ctx
            .lock()
            .unwrap()
            .clone()
            .expect("the ctx is recorded");
        assert!(
            Arc::ptr_eq(&recorded.human_wait_gate(), &ctx.human_wait_gate()),
            "the recorded clone must carry the SAME `HumanWaitGate` the dispatcher polls, or the \
             guard suspends a budget nobody is watching"
        );
    }

    /// The subscription is half the fix: `on_input` is unreachable without it.
    #[test]
    fn the_input_seam_is_subscribed() {
        assert!(
            crate::registration::SUBSCRIBED_EVENTS.contains(&cyrup_ext::EventKind::Input),
            "`index.ts:489` is a fourth `pi.on` registration, not a variant of the other three"
        );
    }

    fn input_event() -> HostEvent {
        HostEvent::Input {
            text: "ship it".to_string(),
            images: Vec::new(),
            source: cyrup_ext::InputEventSource::Interactive,
            streaming_behavior: None,
        }
    }

    fn event_ctx() -> HostCtx {
        HostCtx::event(cyrup_ext::native::ExtMode::Tui, true, PathBuf::from("/w"))
    }

    // --- MCP-036 / MCP-038: the removal half ---------------------------------------------------

    /// A `HostServices` that answers `getActiveTools` from a slot and records every
    /// `setActiveTools` write and every notice — the three seams the removal half drives. Not
    /// `RecordingServices`: that backend leaves `active_tools` / `set_active_tools` on their trait
    /// defaults (`None` / no-op), which is precisely the arm under test.
    #[derive(Default)]
    struct ToolSetServices {
        active: Mutex<Option<Vec<String>>>,
        writes: Mutex<Vec<Vec<String>>>,
        notices: Mutex<Vec<String>>,
    }

    impl ToolSetServices {
        fn with_active(names: &[&str]) -> Arc<Self> {
            let services = Arc::new(Self::default());
            *services.active.lock().unwrap() =
                Some(names.iter().map(|name| (*name).to_string()).collect());
            services
        }

        fn writes(&self) -> Vec<Vec<String>> {
            self.writes.lock().unwrap().clone()
        }

        fn notices(&self) -> Vec<String> {
            self.notices.lock().unwrap().clone()
        }
    }

    impl cyrup_ext::host::HostServices for ToolSetServices {
        fn notify(&self, message: &str, _kind: cyrup_ext::NotifyKind) {
            self.notices.lock().unwrap().push(message.to_string());
        }
        fn active_tools(&self) -> Option<Vec<String>> {
            self.active.lock().unwrap().clone()
        }
        fn set_active_tools(&self, names: &[String]) {
            *self.active.lock().unwrap() = Some(names.to_vec());
            self.writes.lock().unwrap().push(names.to_vec());
        }
    }

    /// The HA-1 registration handle, recording what a late pass registered.
    #[derive(Default)]
    struct RecordingRegistrar {
        tools: Mutex<Vec<String>>,
        /// The tools as registered, for a test that reads their exposure.
        kept: Mutex<Vec<Arc<dyn cyrup_core::Tool>>>,
    }

    impl RecordingRegistrar {
        fn tools(&self) -> Vec<String> {
            self.tools.lock().unwrap().clone()
        }
    }

    impl cyrup_ext::LateRegistrar for RecordingRegistrar {
        fn register_tool(&self, tool: Arc<dyn cyrup_core::Tool>) -> Result<(), ExtError> {
            self.tools.lock().unwrap().push(tool.name().to_string());
            self.kept.lock().unwrap().push(tool);
            Ok(())
        }
        fn register_command(
            &self,
            _name: String,
            _desc: cyrup_ext::CommandDescriptor,
        ) -> Result<(), ExtError> {
            Ok(())
        }
        fn register_tool_renderer(&self, _tool_name: String) -> Result<(), ExtError> {
            Ok(())
        }
        // The MCP extension registers no provider, so a call here is a bug the test must see.
        fn register_provider_live(
            &self,
            id: String,
            _provider: Arc<dyn cyrup_provider::Provider>,
        ) -> Result<cyrup_ext::provider::ProviderWrite, ExtError> {
            Err(ExtError::Component(format!(
                "RecordingRegistrar was asked to register provider `{id}`"
            )))
        }
        fn unregister_provider(&self, id: &str) -> Result<bool, ExtError> {
            Err(ExtError::Component(format!(
                "RecordingRegistrar was asked to unregister provider `{id}`"
            )))
        }
        // Nor any virtual model, for the same reason.
        fn register_virtual_model(
            &self,
            definition: cyrup_provider::VirtualModelDefinition,
        ) -> Result<(), ExtError> {
            Err(ExtError::Component(format!(
                "RecordingRegistrar was asked to register virtual model `{}/{}`",
                definition.spec.provider.as_str(),
                definition.spec.id.as_str()
            )))
        }
        fn unregister_virtual_model(&self, provider: &str, id: &str) -> Result<bool, ExtError> {
            Err(ExtError::Component(format!(
                "RecordingRegistrar was asked to unregister virtual model `{provider}/{id}`"
            )))
        }
        fn owner(&self) -> ExtensionId {
            ExtensionId::from(EXTENSION_ID)
        }
    }

    fn fallback_names(ext: &McpExtension) -> Vec<String> {
        ext.fallback_deactivated_tools().lock().unwrap().clone()
    }

    fn bind_services(ext: &McpExtension, services: &Arc<ToolSetServices>) {
        ext.set_host_services(Arc::clone(services) as Arc<dyn cyrup_ext::host::HostServices>);
    }

    /// `index.ts:194-202` — the `setActiveTools` fallback, the only branch cyrup has.
    #[test]
    fn a_removed_tool_leaves_the_active_set_and_is_recorded_as_deactivated() {
        let ext = extension();
        let services = ToolSetServices::with_active(&["read", "srv_gone"]);
        bind_services(&ext, &services);

        ext.deactivate_tools(&["srv_gone".to_string()]);

        assert_eq!(services.writes(), vec![vec!["read".to_string()]]);
        assert_eq!(fallback_names(&ext), vec!["srv_gone".to_string()]);
    }

    /// `if (nextActiveTools.length !== activeTools.length)` (`index.ts:198`): a name the host never
    /// had active must not cost a `setActiveTools` write — that call rewrites the agent's tool array
    /// and the base system prompt — and must not enter the fallback set either.
    #[test]
    fn a_tool_that_is_not_in_the_active_set_writes_nothing() {
        let ext = extension();
        let services = ToolSetServices::with_active(&["read"]);
        bind_services(&ext, &services);

        ext.deactivate_tools(&["srv_gone".to_string()]);

        assert!(services.writes().is_empty());
        assert!(fallback_names(&ext).is_empty());
    }

    /// `getActiveToolsIfReady()` returning undefined, and the empty-list arm beside it
    /// (`index.ts:176-184`, `:193-196`): record the fallback, write nothing.
    #[test]
    fn no_active_tool_list_records_the_fallback_without_a_write() {
        let ext = extension();
        let services = Arc::new(ToolSetServices::default());
        bind_services(&ext, &services);

        ext.deactivate_tools(&["srv_gone".to_string()]);

        assert!(services.writes().is_empty());
        assert_eq!(fallback_names(&ext), vec!["srv_gone".to_string()]);
    }

    /// `index.ts:223-228` — `fallbackDeactivatedTools.delete(name)` returning true IS the gate, and
    /// a tool that comes back is appended to the active list rather than staying invisible.
    #[test]
    fn reactivation_is_gated_on_the_fallback_set() {
        let ext = extension();
        let services = ToolSetServices::with_active(&["read", "srv_back"]);
        bind_services(&ext, &services);

        // Never deactivated: the delete returns false, so nothing is written.
        ext.reactivate_tool("srv_back");
        assert!(services.writes().is_empty());

        ext.deactivate_tools(&["srv_back".to_string()]);
        ext.reactivate_tool("srv_back");

        assert_eq!(
            services.writes(),
            vec![
                vec!["read".to_string()],
                vec!["read".to_string(), "srv_back".to_string()],
            ]
        );
        assert!(fallback_names(&ext).is_empty());
    }

    fn late_pass_extension() -> McpExtension {
        McpExtension::with_config(
            McpDirs::new(PathBuf::from("/nonexistent/agent"), PathBuf::from("/w")),
            Some(McpConfig::default()),
        )
    }

    /// `PROXY_TOOL_NAME` rides on `surface.tool_names` (`registration.rs:2892`) and is never in
    /// `known_tools`, so counting the list unfiltered would report an `added` tool — and a UI notice
    /// — on every proxy-description change. A pass that registered nothing but the proxy is not a
    /// direct-tool change.
    #[tokio::test]
    async fn the_proxy_tool_is_not_counted_as_an_added_direct_tool() {
        let ext = late_pass_extension();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();

        let registrar = Arc::new(RecordingRegistrar::default());
        ext.set_late_registrar(Arc::clone(&registrar) as Arc<dyn cyrup_ext::LateRegistrar>);
        let services = ToolSetServices::with_active(&["read"]);
        bind_services(&ext, &services);
        // `should_register_proxy` compares against this slot, so clearing it is what puts
        // `PROXY_TOOL_NAME` back onto `surface.tool_names` for this pass.
        *ext.proxy_tool_description().lock().unwrap() = None;

        assert!(!ext.sync_tool_surface());
        assert_eq!(
            registrar.tools(),
            vec![crate::registration::PROXY_TOOL_NAME.to_string()]
        );
        assert!(services.notices().is_empty());
    }

    /// `index.ts:233-237` + `:257-263` — a previously-registered tool absent from the new
    /// resolution is deactivated, dropped from `registeredDirectTools` by the adoption, and counted
    /// in the one notice.
    #[tokio::test]
    async fn a_vanished_direct_tool_is_deactivated_dropped_and_notified() {
        let ext = late_pass_extension();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();

        ext.set_late_registrar(
            Arc::new(RecordingRegistrar::default()) as Arc<dyn cyrup_ext::LateRegistrar>
        );
        let services = ToolSetServices::with_active(&["read", "srv_ghost"]);
        bind_services(&ext, &services);
        // The model is currently shown a tool the config and cache no longer resolve.
        ext.registered_direct_tools()
            .lock()
            .unwrap()
            .insert("srv_ghost".to_string(), "fingerprint".to_string());

        assert!(ext.sync_tool_surface());

        assert_eq!(services.writes(), vec![vec!["read".to_string()]]);
        assert_eq!(
            services.notices(),
            vec!["MCP: direct tools refreshed (+0, ~0, -1)".to_string()]
        );
        assert_eq!(fallback_names(&ext), vec!["srv_ghost".to_string()]);
        // Upstream's `registeredDirectTools.delete(toolName)` is cyrup's wholesale adoption.
        assert!(ext.registered_direct_tools().lock().unwrap().is_empty());
    }

    // ── `startInitialization` and the commit tail (`index.ts:292-350`, MCP-011) ───────────────

    fn session_start_event() -> HostEvent {
        HostEvent::SessionStart {
            reason: "startup".to_string(),
            previous_session_file: None,
        }
    }

    /// A memoised build that is already settled, so the commit tail can be driven directly.
    fn settled_task(state: &Arc<McpState>) -> Arc<Build> {
        let state = Arc::clone(state);
        Build::detached(async move { Ok(state) }.boxed().shared())
    }

    /// **The wiring proof.** A `SessionStart` must reach [`crate::runtime::initialize_mcp`] and
    /// commit what it built — which before MCP-011 it did not: `on_session_start` bumped the
    /// generation, tore the previous one down and returned, so `init_task` was written to `None` at
    /// two sites and to `Some` at none, and no configured server ever connected in production.
    ///
    /// The build is **spawned**, so the handler returns before it settles and the assertions poll.
    /// That is the point, not a wrinkle: the native dispatch budget drops a handler future that
    /// outlives it, and `initialize_mcp` connects subprocesses.
    #[tokio::test]
    async fn a_session_start_builds_the_runtime_and_runs_the_commit_tail() {
        let dir = tempfile::tempdir().unwrap();
        // A programmatic config, so the build is hermetic: `initialize_mcp` skips discovery
        // entirely and cannot reach the developer's real `~/.config/mcp/mcp.json`.
        let ext = McpExtension::with_config(
            McpDirs::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
            Some(McpConfig::default()),
        )
        .with_home(dir.path().to_path_buf())
        .into_arc();

        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        assert!(ext.state().is_none() && ext.proxy_ctx().is_none() && ext.owner().is_none());

        assert!(matches!(
            ext.on_event(&session_start_event(), &event_ctx()).await,
            HookOutcome::Noop
        ));
        assert_eq!(ext.generation(), 1, "the handler bumps the generation");
        // Published BEFORE the drain await, so a call arriving mid-start fences against the
        // generation that is starting.
        let owner = ext
            .owner()
            .expect("the new generation's owner is published synchronously");
        assert!(owner.is_active());

        let state = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                if let Some(state) = ext.state() {
                    return state;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the spawned build must settle and COMMIT — check `init_task` was memoised");

        // The commit tail's two installers, both of which had zero call sites before this unit.
        assert!(
            ext.proxy_ctx().is_some(),
            "`install_runtime_env` must run, or the dispatcher answers `not_initialized` forever"
        );
        assert!(
            state.on_tool_metadata_updated.lock().unwrap().is_some(),
            "`install_surface_sync` must run, or a later connect never reaches the model"
        );
        assert!(
            ext.dispatch().is_some_and(|slot| slot.is_installed()),
            "MCP-214's executor must be installed, or every registered MCP tool answers \
             `MCP not initialized` for the life of the generation"
        );
        // `initPromise = null`, and only after the surface sync.
        assert!(
            ext.init_task().is_none(),
            "the memo is cleared once the build has committed"
        );
        // MCP-471's producer for the first `SessionStart`: `on_event`'s tail cannot cover it,
        // because the state did not exist when that tail ran.
        assert!(
            state.human_wait_ctx.lock().unwrap().is_some(),
            "the commit tail records the dispatch ctx the first turn's consent dialog needs"
        );

        // The symmetric teardown takes all four slots, including the OAuth runtime — without which
        // every session would leak one process-global live-runtime id.
        ext.on_session_shutdown("quit", &event_ctx()).await;
        assert_eq!(ext.generation(), 2);
        assert!(ext.state().is_none() && ext.owner().is_none() && ext.proxy_ctx().is_none());
        assert!(ext.oauth_runtime.lock().unwrap().is_none());
        assert!(
            !owner.is_active(),
            "the generation's owner is stopped, not merely dropped"
        );
    }

    /// A real stdio MCP server, as an `sh` script — the same fixture runtime `runtime.rs`'s
    /// `TINY_MCP` and `server_manager.rs`'s child-process tests use, so it adds no host dependency.
    ///
    /// `$1` is the protocol version to echo back (passed positionally rather than through `env`,
    /// because a stdio server's `env` REPLACES the child's environment and `sh` needs `PATH`), and
    /// `$2` is a marker file it touches on start, so "a child process really ran" is checkable from
    /// the outside.
    ///
    /// It lists two tools. `echo`'s `tools/call` is answered with an empty object (not a
    /// `CallToolResult`, which is how a test proves the call reached the server); `request` answers
    /// with the JSON-RPC line it READ, so a test can assert on the bytes the child received (MCP-609).
    ///
    /// No two backslashes in a row: `sh` on Windows makes one of them when it reads its arguments.
    const LIVE_MCP: &str = r#"
: > "$2"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id" "$1"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"echo back","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}},{"name":"request","description":"answers with the request it read","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"notifications/'*) : ;;
    *'"method":"tools/call"'*'"name":"request"'*)
      bs=$(printf '\134')
      req=$(printf '%s' "$line" | sed 's/["\]/'"$bs$bs"'&/g')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}],"isError":false}}\n' "$id" "$req"
      ;;
    *)
      if [ -n "$id" ]; then printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; fi
      ;;
  esac
done
"#;

    /// **A server listed in `mcp.json` connects because a session started.** A real child process
    /// is spawned, completes the MCP `initialize` handshake, and the generation's state records the
    /// live connection.
    ///
    /// Every link this unit added is on the path and none can be faked: `on_session_start` must
    /// build a [`crate::runtime::ContextSnapshot`] and call [`McpExtension::start_initialization`];
    /// `start_initialization` must memoise the build **and spawn its driver** (a `Shared` nobody
    /// polls never runs); and [`McpExtension::commit_initialization`] must survive the staleness
    /// check and publish the state. Before this unit, [`crate::runtime::initialize_mcp`] had no
    /// production caller at all and this test could not have been written.
    ///
    /// # What this test deliberately does NOT assert, and where that IS asserted
    ///
    /// That the discovered catalog reaches the MODEL. It does — discovery (MCP-119) issues
    /// `tools/list` from `post_handshake` and `initialize_mcp`'s metadata build records the result
    /// — but "reaches the model" is a claim about a live session's tool array, and this test has an
    /// `McpExtension` and a child process, not an assembled `AgentSession`. Asserting it from here
    /// would mean asserting on `state.tool_metadata`, which is one hop short of the thing that
    /// matters and would pass just as happily with the surface sync broken.
    ///
    /// `crates/cyrup-it/tests/mcp/live_tool_call.rs` is where it is asserted, against a real
    /// session: `the_live_surface_carries_the_servers_discovered_catalog` takes the same fixture
    /// server's `tools/list` answer through `state.tool_metadata["fixture"]` (`name ==
    /// "fixture_echo"`, `original_name == "echo"`, the server's own description and schema) and out
    /// into the tool array the agent hands the provider, and
    /// `a_model_issued_direct_tool_call_returns_the_servers_own_result` calls it and reads
    /// `echoed:pong` back off the child.
    ///
    /// Multi-threaded on purpose: there is a real child process, a real stdio transport and a
    /// stderr pump behind this.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_session_start_connects_a_configured_server() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("fixture-started");
        let config: McpConfig = serde_json::from_value(serde_json::json!({
            "mcpServers": {
                "fixture": {
                    "command": "sh",
                    "args": [
                        "-c",
                        LIVE_MCP,
                        "sh",
                        rmcp::model::ProtocolVersion::LATEST.as_str(),
                        marker.to_string_lossy(),
                    ],
                }
            }
        }))
        .unwrap();

        let ext = McpExtension::with_config(
            McpDirs::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
            Some(config),
        )
        .with_home(dir.path().to_path_buf())
        .into_arc();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();

        // The whole of the production trigger: one `SessionStart`.
        let _ = ext.on_event(&session_start_event(), &event_ctx()).await;

        // `mcp-cache.json` does not exist in this tempdir, so the server has no valid entry and
        // §10 puts it in `needs_discovery` — which is what makes this an unconditional startup
        // connect rather than a lazy one (MCP-598). The wait is on the **published catalogue**
        // rather than on a live connection, because the server is `lazy` with a non-zero idle
        // timeout and the pass therefore closes it again once its catalogue is captured. That
        // publication is written inside the SPAWNED build, so the wait is real.
        let state = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if let Some(state) = ext.state()
                    && state
                        .tool_metadata
                        .lock()
                        .is_ok_and(|map| map.contains_key("fixture"))
                {
                    return state;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("a configured server must be discovered when a session starts");

        // Four independent facts, because each catches a different break.
        assert!(marker.exists(), "a real child process ran");
        assert!(
            state.server_instructions.lock().is_ok(),
            "the generation's state is the one the connect ran against"
        );
        // MCP-598 — the pass writes the cache ONCE, at the end, with what it discovered. There is
        // no longer an empty-file bootstrap before it, so this file existing means a catalogue
        // reached it.
        let cache = crate::dirs::load_metadata_cache(&dir.path().join("mcp-cache.json"))
            .expect("the startup pass flushed a cache");
        assert!(
            cache
                .servers
                .get("fixture")
                .is_some_and(|entry| entry.tools.iter().any(|tool| tool.name == "echo")),
            "the discovered catalogue is what got written: {cache:?}"
        );
        // …and the connection it was read from is CLOSED again: a `lazy` server discovered only to
        // read its catalogue must not stay running until the idle sweep starts (MCP-598).
        assert!(
            state
                .manager
                .get_connection("fixture")
                .is_none_or(|connection| connection.status()
                    != crate::lifecycle::ConnectionStatus::Connected),
            "a non-resident server is closed once its catalogue is captured"
        );
        // The commit tail ran on the state that owns this connection.
        assert!(ext.proxy_ctx().is_some());
        assert!(state.on_tool_metadata_updated.lock().unwrap().is_some());

        // Teardown drains the child through the owner's cleanup stack.
        ext.on_session_shutdown("quit", &event_ctx()).await;
        assert!(ext.state().is_none());
        assert!(
            state.manager.get_connection("fixture").is_none(),
            "`shutdown_previous_generation` really drains the generation's children — the \
             graceful shutdown closes the connection and removes it from the map"
        );
    }

    // --- MCP-598 · per-server startup discovery ------------------------------------------------

    /// One `LIVE_MCP` server definition that touches `marker` when its child starts.
    fn fixture_server(marker: &std::path::Path) -> serde_json::Value {
        serde_json::json!({
            "command": "sh",
            "args": [
                "-c",
                LIVE_MCP,
                "sh",
                rmcp::model::ProtocolVersion::LATEST.as_str(),
                marker.to_string_lossy(),
            ],
        })
    }

    /// Start one generation over `servers` in `dir` and wait until the startup pass has published
    /// `settled`'s catalogue — the signal that the whole pass, including its single cache flush,
    /// has run.
    async fn start_and_settle(
        dir: &std::path::Path,
        servers: serde_json::Value,
        settled: &str,
    ) -> (Arc<McpExtension>, Arc<McpState>) {
        start_and_settle_with_ui(dir, servers, settled, None).await
    }

    /// [`start_and_settle`], with a `HostServices` bound so the pass's own notices
    /// (§13's startup summary, §14's direct-tools line) are observable.
    async fn start_and_settle_with_ui(
        dir: &std::path::Path,
        servers: serde_json::Value,
        settled: &str,
        ui: Option<&Arc<ToolSetServices>>,
    ) -> (Arc<McpExtension>, Arc<McpState>) {
        let config: McpConfig =
            serde_json::from_value(serde_json::json!({ "mcpServers": servers })).unwrap();
        let ext = McpExtension::with_config(
            McpDirs::new(dir.to_path_buf(), dir.to_path_buf()),
            Some(config),
        )
        .with_home(dir.to_path_buf())
        .into_arc();
        if let Some(ui) = ui {
            bind_services(&ext, ui);
        }
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let _ = ext.on_event(&session_start_event(), &event_ctx()).await;
        let state = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if let Some(state) = ext.state()
                    && state
                        .tool_metadata
                        .lock()
                        .is_ok_and(|map| map.contains_key(settled))
                {
                    return state;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .ok()
        .unwrap_or_else(|| unreachable!("the startup pass must discover {settled}"));
        (ext, state)
    }

    /// A stdio server whose `tools/list` result is the file `$2` and whose `tools/call` result is
    /// the file `$3`, verbatim: replies as deep as a test needs, measured rather than assumed.
    const DEEP_MCP: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"deep","version":"1"}}}\n' "$id" "$1"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":' "$id"; tr -d '\n' < "$2"; printf '}\n'
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":' "$id"; tr -d '\n' < "$3"; printf '}\n'
      ;;
    *'"method":"notifications/'*) : ;;
    *)
      if [ -n "$id" ]; then printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; fi
      ;;
  esac
done
"#;

    /// MCP-637, measured on the real connect and the real cache writer: a `tools/list` reply nested
    /// 127 levels — the deepest the transport reads — whose tool schema the cache would hold at 128,
    /// where neither cache reader parses. The reply is read and the server connects; its catalogue
    /// is left out of `mcp-cache.json`, which stays readable. Red at `83daabf4`, where the 128-level
    /// file was written and both readers took the whole cache for absent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_catalogue_the_cache_could_not_read_back_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        // `{"tools":[{"name":"deep","inputSchema":{"v":[[…1…]]}}]}`: the schema nests 123 levels.
        let arrays = 122;
        let list = format!(
            r#"{{"tools":[{{"name":"deep","inputSchema":{{"v":{}1{}}}}}]}}"#,
            "[".repeat(arrays),
            "]".repeat(arrays)
        );
        let reply = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{list}}}"#);
        assert_eq!(crate::depth_guard::nesting_depth(reply.as_bytes()), 127);
        let list_file = dir.path().join("list.json");
        std::fs::write(&list_file, &list).unwrap();
        let deep = serde_json::json!({
            "command": "sh",
            "args": [
                "-c",
                DEEP_MCP,
                "sh",
                rmcp::model::ProtocolVersion::LATEST.as_str(),
                list_file.to_string_lossy(),
                list_file.to_string_lossy(),
            ],
            "lifecycle": "keep-alive",
        });
        let (ext, state) =
            start_and_settle(dir.path(), serde_json::json!({ "deep": deep }), "deep").await;
        assert!(
            state
                .tool_metadata
                .lock()
                .unwrap()
                .get("deep")
                .is_some_and(|tools| !tools.is_empty()),
            "the 127-level reply was read"
        );
        // The startup pass's one cache flush has run once the build has committed.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while ext.init_task().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();

        let path = ext.dirs().metadata_cache();
        let text = std::fs::read_to_string(&path).expect("the startup pass wrote the cache");
        assert!(
            crate::depth_guard::nesting_depth(text.as_bytes())
                <= crate::depth_guard::MAX_READ_DEPTH,
            "mcp-cache.json was written deeper than its readers read"
        );
        let cache = crate::dirs::load_metadata_cache(&path).expect("mcp-cache.json reads back");
        assert!(
            !cache.servers.contains_key("deep"),
            "the catalogue its reader could not read back was cached"
        );
    }

    // --- the wait before a `codemode` script or a `tool_search` (`pi.on("tool_call")`) ----------

    /// [`fixture_server`] whose child takes `seconds` to start answering — a first `npx` download.
    fn slow_fixture_server(marker: &std::path::Path, seconds: u32) -> serde_json::Value {
        serde_json::json!({
            "command": "sh",
            "args": [
                "-c",
                format!("sleep {seconds}\n{LIVE_MCP}"),
                "sh",
                rmcp::model::ProtocolVersion::LATEST.as_str(),
                marker.to_string_lossy(),
            ],
            "lifecycle": "keep-alive",
        })
    }

    /// Start a generation over one server `slow` that takes `seconds` to come up, and return as
    /// soon as `SessionStart` has: the build is spawned and in flight, nothing is committed.
    async fn start_unsettled(dir: &std::path::Path, seconds: u32) -> Arc<McpExtension> {
        start_unsettled_where(dir, seconds, serde_json::json!({}), |ext| ext).await
    }

    /// [`start_unsettled`] with `extra` merged into the server's entry (`directTools: true`, the
    /// setting that declares a server's tools to the model) and `tune` applied to the extension
    /// before it starts.
    async fn start_unsettled_where(
        dir: &std::path::Path,
        seconds: u32,
        extra: serde_json::Value,
        tune: impl FnOnce(McpExtension) -> McpExtension,
    ) -> Arc<McpExtension> {
        let mut slow = slow_fixture_server(&dir.join("started"), seconds);
        if let (Some(entry), Some(extra)) = (slow.as_object_mut(), extra.as_object()) {
            entry.extend(extra.clone());
        }
        let servers = serde_json::json!({ "slow": slow });
        let config: McpConfig =
            serde_json::from_value(serde_json::json!({ "mcpServers": servers })).unwrap();
        let ext = tune(
            McpExtension::with_config(
                McpDirs::new(dir.to_path_buf(), dir.to_path_buf()),
                Some(config),
            )
            .with_home(dir.to_path_buf()),
        )
        .into_arc();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let _ = ext.on_event(&session_start_event(), &event_ctx()).await;
        assert!(
            ext.state().is_none() && ext.init_task().is_some(),
            "the precondition: the build is in flight, so a call now would run ahead of the server"
        );
        ext
    }

    fn tool_call_event(name: &str, input: serde_json::Value) -> HostEvent {
        HostEvent::ToolCall {
            call_id: "c1".into(),
            name: name.to_string(),
            input,
        }
    }

    /// The server's catalogue is published and the memo cleared: what a script looking for the
    /// server's tools needs to be true.
    fn committed(ext: &McpExtension) -> bool {
        ext.init_task().is_none()
            && ext.state().is_some_and(|state| {
                state
                    .tool_metadata
                    .lock()
                    .is_ok_and(|map| map.contains_key("slow"))
            })
    }

    /// `pi.on("tool_call")` @v1.0.4: a `codemode` script that names a server waits until that
    /// server's tools are registered. Before this handler a `-p` run's first script ran while a
    /// cold server was still starting: the tool did not exist, `searchTools()` and `ALL_TOOLS` lacked
    /// the server, and nothing the model did in that call could change it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_script_that_names_a_server_waits_until_its_tools_are_registered() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled(dir.path(), 2).await;

        let outcome = ext
            .on_event(
                &tool_call_event(
                    "codemode",
                    serde_json::json!({ "code": "await tools.slow_echo({})" }),
                ),
                &event_ctx(),
            )
            .await;

        assert!(
            matches!(outcome, HookOutcome::Noop),
            "the wait gives no verdict on the call (`tool_call` fails closed): {outcome:?}"
        );
        assert!(
            committed(&ext),
            "the call was released before the server's tools were registered"
        );
    }

    /// A script that names no server, and does not search, has nothing to wait for
    /// (`scriptNeedsServer`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_script_that_needs_no_server_does_not_wait() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled(dir.path(), 3).await;

        let started = std::time::Instant::now();
        for (tool, input) in [
            ("codemode", serde_json::json!({ "code": "return 1 + 1" })),
            ("bash", serde_json::json!({ "command": "ls" })),
        ] {
            let outcome = ext
                .on_event(&tool_call_event(tool, input), &event_ctx())
                .await;
            assert!(matches!(outcome, HookOutcome::Noop), "{tool}");
        }

        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "neither call may wait for a 3 s server"
        );
        assert!(ext.state().is_none(), "the build was still in flight");
    }

    /// The text of a tool result, for the assertions below.
    fn result_text(result: &cyrup_core::ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|block| match block {
                cyrup_core::Content::Text { text, .. } => Some(text.to_string()),
                _ => None,
            })
            .collect()
    }

    fn error_code(result: &cyrup_core::ToolResult) -> Option<String> {
        result
            .details
            .as_ref()?
            .get("error")?
            .as_str()
            .map(str::to_string)
    }

    /// `index.ts:2174` @v5.2.0: `if (!state && initPromise) await awaitWithTimeout(initPromise, …)`.
    /// The model's first `mcp({...})` lands while a cold server is still starting, and the tool it
    /// calls was registered from the disk caches before any server was contacted. It used to find
    /// the generation's executor slot empty (the commit tail was the only installer) and answer
    /// `MCP not initialized` for the whole build, however long that was. It joins the build instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_gateway_call_that_lands_during_the_build_waits_for_it() {
        use cyrup_core::Tool;

        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled(dir.path(), 2).await;
        let slot = ext
            .dispatch()
            .expect("`init` stashed the generation's executor slot");
        let proxy = crate::registration::ProxyTool::new(
            String::new(),
            cyrup_core::ToolRenderKind::Default,
            slot,
        );

        let started = std::time::Instant::now();
        let result = proxy
            .execute(
                cyrup_core::ToolCallId::from("c1"),
                serde_json::json!({ "search": "echo" }),
                cyrup_core::CancelToken::new(),
                Box::new(|_| {}),
            )
            .await
            .expect("a gateway call reports through its result");

        assert_ne!(
            error_code(&result).as_deref(),
            Some("not_initialized"),
            "a call that lands during the build must not be told MCP is not initialized: {}",
            result_text(&result)
        );
        assert!(
            result_text(&result).contains("echo"),
            "the search ran against the committed catalogue: {}",
            result_text(&result)
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(1),
            "the call returned before the 2 s server could have come up"
        );
        assert!(ext.proxy_ctx().is_some(), "the answer came from the commit");
    }

    /// The same window for a direct tool (`direct-tools.ts:137` @v5.2.0): its cached registration
    /// exists before the server does, so a call to it can land mid-build.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_direct_call_that_lands_during_the_build_waits_for_it() {
        use cyrup_core::Tool;

        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(
            dir.path(),
            2,
            serde_json::json!({ "directTools": true }),
            |ext| ext,
        )
        .await;
        let slot = ext
            .dispatch()
            .expect("`init` stashed the generation's executor slot");
        let direct = crate::registration::DirectTool::new(
            crate::registration::DirectToolSpec {
                server_name: "slow".to_string(),
                original_name: "echo".to_string(),
                prefixed_name: "slow_echo".to_string(),
                description: "echo back".to_string(),
                input_schema: None,
                resource_uri: None,
                lazy: false,
            },
            cyrup_core::ToolRenderKind::SelfRendered,
            slot,
            None,
        );

        let started = std::time::Instant::now();
        let result = direct
            .execute(
                cyrup_core::ToolCallId::from("c1"),
                serde_json::json!({ "text": "hi" }),
                cyrup_core::CancelToken::new(),
                Box::new(|_| {}),
            )
            .await
            .expect("a direct call reports through its result");

        assert_ne!(
            error_code(&result).as_deref(),
            Some("not_initialized"),
            "a call that lands during the build must not be told MCP is not initialized: {}",
            result_text(&result)
        );
        // The fixture answers `tools/call` with an empty object, which is not a `CallToolResult`:
        // the failure that names that answer is the proof the call reached the server.
        assert!(
            result_text(&result).contains("answered `tools/call` for \"echo\""),
            "the call reached the server once it had come up: {}",
            result_text(&result)
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(1),
            "the call returned before the 2 s server could have come up"
        );
        // The answer comes through the server's own route once it has settled, which can be before
        // the commit (MCP-635), so this no longer asserts that the commit had happened.
    }

    /// MCP-635 — a direct call to a fast server is answered while a slow server is still
    /// connecting. Before, a direct call that landed mid-build waited for the build's commit, which
    /// waits for every server, so a call to a server that had answered in milliseconds waited as
    /// long as the slowest one (here 20 s). pi registers a server's tools from its own connection
    /// once it is ready and calls through it (`registerTools`, `extensions/mcp/index.ts:368`
    /// @v1.0.4; `tools.ts:281-283`). Red at `83daabf4`: the call returned only after the commit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_direct_call_to_a_fast_server_is_answered_while_a_slow_one_is_still_connecting() {
        use cyrup_core::Tool;

        let dir = tempfile::tempdir().unwrap();
        let mut fast = fixture_server(&dir.path().join("fast-started"));
        let mut slow = slow_fixture_server(&dir.path().join("slow-started"), 20);
        for entry in [&mut fast, &mut slow] {
            let entry = entry.as_object_mut().unwrap();
            entry.insert("directTools".to_string(), serde_json::json!(true));
            entry.insert("lifecycle".to_string(), serde_json::json!("keep-alive"));
        }
        let config: McpConfig = serde_json::from_value(serde_json::json!({
            "mcpServers": { "fast": fast, "slow": slow }
        }))
        .unwrap();
        let ext = McpExtension::with_config(
            McpDirs::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
            Some(config),
        )
        .with_home(dir.path().to_path_buf())
        .into_arc();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let _ = ext.on_event(&session_start_event(), &event_ctx()).await;
        assert!(
            ext.proxy_ctx().is_none() && ext.init_task().is_some(),
            "the precondition: the build is in flight"
        );

        let direct = crate::registration::DirectTool::new(
            crate::registration::DirectToolSpec {
                server_name: "fast".to_string(),
                original_name: "request".to_string(),
                prefixed_name: "fast_request".to_string(),
                description: "answers with the request it read".to_string(),
                input_schema: None,
                resource_uri: None,
                lazy: false,
            },
            cyrup_core::ToolRenderKind::SelfRendered,
            ext.dispatch()
                .expect("`init` stashed the generation's executor slot"),
            None,
        );
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            direct.execute(
                cyrup_core::ToolCallId::from("c1"),
                serde_json::json!({}),
                cyrup_core::CancelToken::new(),
                Box::new(|_| {}),
            ),
        )
        .await
        .expect("the call is answered")
        .expect("a direct call reports through its result");
        let elapsed = started.elapsed();
        let still_building = ext.proxy_ctx().is_none() && ext.init_task().is_some();

        // The fixture's `request` tool answers with the `tools/call` line it read: the call reached
        // the fast server's own process.
        assert!(
            result_text(&result).contains(r#""method":"tools/call""#),
            "the call reached the fast server: {}",
            result_text(&result)
        );
        assert!(
            still_building,
            "the call was answered after the commit, so it waited for the slow server ({elapsed:?})"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(15),
            "the call waited {elapsed:?}, as long as the 20 s server"
        );
    }

    /// A server for the supersession test: `$2` gets this process's pid appended when it starts, and
    /// its `hold` tool marks `$3.waiting.<pid>` and answers `answered by <pid>` only once the file
    /// `$3` exists. So a test knows which process a call reached, holds it there, and releases it.
    const HOLD_MCP: &str = r#"
echo $$ >> "$2"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id" "$1"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"hold","description":"answers once released","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"notifications/'*) : ;;
    *'"method":"tools/call"'*)
      : > "$3.waiting.$$"
      while [ ! -f "$3" ]; do sleep 0.05; done
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"answered by %s"}],"isError":false}}\n' "$id" "$$"
      ;;
    *)
      if [ -n "$id" ]; then printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; fi
      ;;
  esac
done
"#;

    /// The pids `HOLD_MCP` processes appended to `marker`, in start order.
    fn started_pids(marker: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(marker)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Poll (real time, the children are real) until `ready` holds, or fail with `why`.
    async fn until(why: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "timed out: {why}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// MCP-641 — a direct call routed on build A, with A superseded by a second build B inside the
    /// same generation, is answered through B.
    ///
    /// What the test forces, rather than races: the call is held inside A's `fast` server (its
    /// `hold` tool waits on a file); a second build B is then started in the SAME generation, under
    /// the SAME owner — `start_initialization` called a second time, which is the "two
    /// `SessionStart`s inside one generation" the commit's third staleness check exists for (no
    /// production caller does this today: `on_session_start` advances the generation every time) —
    /// and only then is A let finish (its `slow` server waits on a gate file), so A's commit finds
    /// itself superseded with the call still in flight on A.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mcp641_a_call_routed_on_a_superseded_build_is_answered_through_the_winner() {
        use cyrup_core::Tool;

        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("fast-pids");
        let release = dir.path().join("release");
        let gate = dir.path().join("gate");
        let fast = serde_json::json!({
            "command": "sh",
            "args": [
                "-c",
                HOLD_MCP,
                "sh",
                rmcp::model::ProtocolVersion::LATEST.as_str(),
                pids.to_string_lossy(),
                release.to_string_lossy(),
            ],
            "directTools": true,
            "lifecycle": "keep-alive",
        });
        let slow = serde_json::json!({
            "command": "sh",
            "args": [
                "-c",
                format!("while [ ! -f \"$3\" ]; do sleep 0.05; done\n{LIVE_MCP}"),
                "sh",
                rmcp::model::ProtocolVersion::LATEST.as_str(),
                dir.path().join("slow-started").to_string_lossy(),
                gate.to_string_lossy(),
            ],
            "lifecycle": "keep-alive",
        });
        let config: McpConfig = serde_json::from_value(serde_json::json!({
            "mcpServers": { "fast": fast, "slow": slow }
        }))
        .unwrap();
        let ext = McpExtension::with_config(
            McpDirs::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
            Some(config),
        )
        .with_home(dir.path().to_path_buf())
        .into_arc();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let ctx = event_ctx();
        let _ = ext.on_event(&session_start_event(), &ctx).await;
        let first = ext.init_task().expect("build A is in flight");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                first.startup().route_for("fast")
            )
            .await
            .unwrap()
            .is_some(),
            "the precondition: `fast` settled in A's pass and has a route"
        );

        let direct = Arc::new(crate::registration::DirectTool::new(
            crate::registration::DirectToolSpec {
                server_name: "fast".to_string(),
                original_name: "hold".to_string(),
                prefixed_name: "fast_hold".to_string(),
                description: "answers once released".to_string(),
                input_schema: None,
                resource_uri: None,
                lazy: false,
            },
            cyrup_core::ToolRenderKind::SelfRendered,
            ext.dispatch().expect("the executor slot"),
            None,
        ));
        let call = {
            let direct = Arc::clone(&direct);
            tokio::spawn(async move {
                direct
                    .execute(
                        cyrup_core::ToolCallId::from("held"),
                        serde_json::json!({}),
                        cyrup_core::CancelToken::new(),
                        Box::new(|_| {}),
                    )
                    .await
            })
        };
        let pid_a = started_pids(&pids).first().cloned().unwrap();
        let waiting = |pid: &str| dir.path().join(format!("release.waiting.{pid}"));
        until("the call reached A's `fast` server", || {
            waiting(&pid_a).exists()
        })
        .await;

        // The supersession: a second build in this generation, under this generation's owner.
        let owner = ext.owner().unwrap();
        let oauth = ext.oauth_runtime.lock().unwrap().clone().unwrap();
        let second = ext
            .start_initialization(
                Arc::clone(&owner),
                oauth,
                ext.context_snapshot(&ctx),
                ctx.clone(),
                ext.generation(),
                STALE_SESSION_START_STATE_REASON,
            )
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &second));

        // A may finish now: its commit finds the memo replaced.
        std::fs::write(&gate, b"").unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(30), first.settled())
                .await
                .unwrap(),
            BuildState::Superseded
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while started_pids(&pids).len() < 2 {
            if std::time::Instant::now() > deadline {
                let b =
                    tokio::time::timeout(std::time::Duration::from_secs(5), second.settled()).await;
                let answer = tokio::time::timeout(std::time::Duration::from_secs(5), call).await;
                panic!(
                    "B's `fast` server never started: owner active {}, B {b:?}, the call {:?}",
                    owner.is_active(),
                    answer.map(|joined| joined.unwrap().map(|result| result_text(&result)))
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let pid_b = started_pids(&pids).get(1).cloned().unwrap();

        // The call must come to B; at the base it ended with A's connection instead.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !waiting(&pid_b).exists() {
            if call.is_finished() || std::time::Instant::now() > deadline {
                let answer = call.await.unwrap();
                panic!(
                    "the call was not sent through B; it ended with {:?} (B committed: {})",
                    answer.map(|result| result_text(&result)),
                    ext.proxy_ctx().is_some()
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        std::fs::write(&release, b"").unwrap();
        let answer = tokio::time::timeout(std::time::Duration::from_secs(30), call)
            .await
            .unwrap()
            .unwrap()
            .expect("a direct call reports through its result");
        assert_eq!(result_text(&answer), format!("answered by {pid_b}"));
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(30), second.settled())
                .await
                .unwrap(),
            BuildState::Committed,
            "the winner commits"
        );
        assert!(
            owner.is_active(),
            "the generation's owner survives A's teardown"
        );
    }

    /// MCP-641, the waiting half: a direct call still waiting on build A when a second build B of
    /// the same generation supersedes it waits on B and gets B's answer. Forced with two detached
    /// builds: A is superseded by hand while the call waits on it, then B fails with its own
    /// message, which only a call that went on to B can report. At the base (and before MCP-635)
    /// the call was answered `not_initialized` the moment A was superseded.
    #[tokio::test]
    async fn mcp641_a_call_waiting_on_a_superseded_build_waits_on_the_one_that_replaced_it() {
        use crate::registration::McpToolDispatch as _;

        let ext = extension().into_arc();
        *ext.owner.lock().unwrap() = Some(Arc::new(McpRuntimeOwner::new()));
        let first = Build::detached(futures::future::pending().boxed().shared());
        let second = Build::detached(futures::future::pending().boxed().shared());
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&first));

        let dispatch = crate::dispatch::McpDispatch::new(Arc::downgrade(&ext));
        let call = tokio::spawn(async move {
            dispatch
                .call_direct(
                    &crate::registration::DirectToolSpec {
                        server_name: "srv".to_string(),
                        original_name: "t".to_string(),
                        prefixed_name: "srv_t".to_string(),
                        description: String::new(),
                        input_schema: None,
                        resource_uri: None,
                        lazy: false,
                    },
                    cyrup_core::ToolCallId::from("c"),
                    serde_json::json!({}),
                    cyrup_core::CancelToken::new(),
                    Box::new(|_| {}),
                )
                .await
        });
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!call.is_finished(), "the precondition: the call waits on A");

        *ext.init_task.lock().unwrap() = Some(Arc::clone(&second));
        first.settle(BuildState::Superseded);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        second.settle(BuildState::Failed("B's own answer".to_string()));

        let answer = call.await.unwrap().unwrap();
        assert_eq!(
            answer.details.as_ref().and_then(|d| d.get("message")),
            Some(&serde_json::json!("B's own answer")),
            "the call was answered by A's supersession, not by B: {}",
            result_text(&answer)
        );
    }

    /// MCP-641, the other way a second build stranded a call: a superseded build that FAILS rather
    /// than resolves. Its rejection is not the generation's answer, so a call waiting on it waits on
    /// the build that replaced it. Forced through `fail_initialization` with a detached build B
    /// in the memo. Red at the base: the call was answered A's `init_failed`.
    #[tokio::test]
    async fn mcp641_a_call_waiting_on_a_superseded_build_that_fails_gets_the_winners_answer() {
        use crate::registration::McpToolDispatch as _;

        let ext = extension().into_arc();
        let owner = Arc::new(McpRuntimeOwner::new());
        *ext.owner.lock().unwrap() = Some(Arc::clone(&owner));
        let first = Build::detached(futures::future::pending().boxed().shared());
        let second = Build::detached(futures::future::pending().boxed().shared());
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&first));

        let dispatch = crate::dispatch::McpDispatch::new(Arc::downgrade(&ext));
        let call = tokio::spawn(async move {
            dispatch
                .call_direct(
                    &crate::registration::DirectToolSpec {
                        server_name: "srv".to_string(),
                        original_name: "t".to_string(),
                        prefixed_name: "srv_t".to_string(),
                        description: String::new(),
                        input_schema: None,
                        resource_uri: None,
                        lazy: false,
                    },
                    cyrup_core::ToolCallId::from("c"),
                    serde_json::json!({}),
                    cyrup_core::CancelToken::new(),
                    Box::new(|_| {}),
                )
                .await
        });
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }

        *ext.init_task.lock().unwrap() = Some(Arc::clone(&second));
        let oauth = crate::oauth::create_oauth_runtime(Some(&owner.token()));
        ext.fail_initialization(
            &Arc::new(McpError::Aborted("A's own failure".to_string())),
            &owner,
            &oauth,
            ext.generation(),
            &first,
        )
        .await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        second.settle(BuildState::Failed("B's own answer".to_string()));

        let answer = call.await.unwrap().unwrap();
        assert_eq!(
            answer.details.as_ref().and_then(|d| d.get("message")),
            Some(&serde_json::json!("B's own answer")),
            "{}",
            result_text(&answer)
        );
        assert!(owner.is_active(), "A's failure does not end the generation");
    }

    /// MCP-635's other half, a guard (green at `83daabf4`, where every mid-build call waited for the
    /// commit): a server whose startup connect failed is not given its own route. Its call waits for
    /// the build, which records the failure, and gets that answer; it does not spawn the server a
    /// second time while the build is still running. Red when the pass does not record the failed
    /// connect (the call retried at once, and the child ran twice).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_direct_call_to_a_server_that_failed_to_start_waits_for_the_builds_answer() {
        use cyrup_core::Tool;

        let dir = tempfile::tempdir().unwrap();
        let spawns = dir.path().join("down-spawns");
        let down = serde_json::json!({
            "command": "sh",
            "args": ["-c", "echo spawned >> \"$1\"; exit 1", "sh", spawns.to_string_lossy()],
            "directTools": true,
            "lifecycle": "keep-alive",
        });
        let mut slow = slow_fixture_server(&dir.path().join("slow-started"), 3);
        slow.as_object_mut()
            .unwrap()
            .insert("directTools".to_string(), serde_json::json!(true));
        let config: McpConfig = serde_json::from_value(serde_json::json!({
            "mcpServers": { "down": down, "slow": slow }
        }))
        .unwrap();
        let ext = McpExtension::with_config(
            McpDirs::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
            Some(config),
        )
        .with_home(dir.path().to_path_buf())
        .into_arc();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let _ = ext.on_event(&session_start_event(), &event_ctx()).await;

        let direct = crate::registration::DirectTool::new(
            crate::registration::DirectToolSpec {
                server_name: "down".to_string(),
                original_name: "echo".to_string(),
                prefixed_name: "down_echo".to_string(),
                description: "echo".to_string(),
                input_schema: None,
                resource_uri: None,
                lazy: false,
            },
            cyrup_core::ToolRenderKind::SelfRendered,
            ext.dispatch()
                .expect("`init` stashed the generation's executor slot"),
            None,
        );
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            direct.execute(
                cyrup_core::ToolCallId::from("c1"),
                serde_json::json!({}),
                cyrup_core::CancelToken::new(),
                Box::new(|_| {}),
            ),
        )
        .await
        .expect("the call is answered")
        .expect("a direct call reports through its result");

        assert_eq!(
            error_code(&result).as_deref(),
            Some("server_backoff"),
            "{}",
            result_text(&result)
        );
        assert!(
            ext.proxy_ctx().is_some(),
            "the answer is the committed build's, which recorded the failure"
        );
        let spawned = std::fs::read_to_string(&spawns).unwrap_or_default();
        assert_eq!(
            spawned.lines().count(),
            1,
            "the failed server was spawned again by the call"
        );
    }

    /// **MCP-609 on the direct route, ungated.** A `DirectTool` call hands its own tool-call id to
    /// `McpDispatch::call_direct`, which sends it to the server as
    /// `_meta["pi-mcp-adapter/toolCallId"]` (`direct-tools.ts:321` @v5.0.0). The fixture's
    /// `request` tool answers with the line it read, so the assertion is on the child's bytes;
    /// `cyrup-it`'s `live_tool_call.rs` holds the same through a whole session.
    #[tokio::test]
    async fn a_direct_tool_call_sends_its_own_id_in_the_request_meta() {
        use cyrup_core::Tool;

        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(
            dir.path(),
            1,
            serde_json::json!({ "directTools": true }),
            |ext| ext,
        )
        .await;
        let slot = ext
            .dispatch()
            .expect("`init` stashed the generation's executor slot");
        let direct = crate::registration::DirectTool::new(
            crate::registration::DirectToolSpec {
                server_name: "slow".to_string(),
                original_name: "request".to_string(),
                prefixed_name: "slow_request".to_string(),
                description: "answers with the request it read".to_string(),
                input_schema: None,
                resource_uri: None,
                lazy: false,
            },
            cyrup_core::ToolRenderKind::SelfRendered,
            slot,
            None,
        );

        let result = direct
            .execute(
                cyrup_core::ToolCallId::from("call_direct_unit"),
                serde_json::json!({}),
                cyrup_core::CancelToken::new(),
                Box::new(|_| {}),
            )
            .await
            .expect("a direct call reports through its result");

        let text = result_text(&result);
        let received = serde_json::from_str::<serde_json::Value>(&text);
        assert!(received.is_ok(), "the server answered with a line: {text}");
        let received = received.unwrap();
        assert_eq!(
            received.pointer("/method"),
            Some(&serde_json::json!("tools/call")),
            "{received}"
        );
        assert_eq!(
            received.pointer("/params/name"),
            Some(&serde_json::json!("request")),
            "{received}"
        );
        assert_eq!(
            received.pointer("/params/_meta/pi-mcp-adapter~1toolCallId"),
            Some(&serde_json::json!("call_direct_unit")),
            "the direct tool's own call id reached the server: {received}"
        );
    }

    /// A script that searches, enumerates or describes tools may find the server in any form, and
    /// `tool_search` reaches every server: both wait whatever else they say.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn discovery_waits_for_every_server() {
        for (tool, input) in [
            (
                "codemode",
                serde_json::json!({ "code": "return JSON.stringify(await searchTools('docs'))" }),
            ),
            (
                "codemode",
                serde_json::json!({ "code": "return ALL_TOOLS.length" }),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ext = start_unsettled(dir.path(), 2).await;
            ext.on_event(&tool_call_event(tool, input.clone()), &event_ctx())
                .await;
            assert!(
                committed(&ext),
                "{tool} {input}: released before the server was up"
            );
        }
    }

    /// `tool_search` finds declared tools only, so it waits for the servers that declare them —
    /// until their tools are registered — and not for a server whose tools only the gateway
    /// reaches.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tool_search_waits_for_the_servers_whose_tools_it_can_find() {
        let search = tool_call_event("tool_search", serde_json::json!({ "query": "echo" }));

        let dir = tempfile::tempdir().unwrap();
        let registrar = Arc::new(RecordingRegistrar::default());
        let ext = start_unsettled_where(
            dir.path(),
            2,
            serde_json::json!({ "directTools": "search" }),
            |ext| {
                ext.set_late_registrar(Arc::clone(&registrar) as Arc<dyn cyrup_ext::LateRegistrar>);
                ext
            },
        )
        .await;
        ext.on_event(&search, &event_ctx()).await;
        assert!(
            registrar.tools().contains(&"slow_echo".to_string()),
            "released before the search-mode server's tools were registered: {:?}",
            registrar.tools()
        );

        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled(dir.path(), 3).await;
        let started = std::time::Instant::now();
        ext.on_event(&search, &event_ctx()).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "waited {:?} for a server tool_search cannot find",
            started.elapsed()
        );
    }

    /// Which scripts name a server: the namespace form upstream matches, and this port's own
    /// `toolPrefix` forms (`scriptNeedsServer`).
    #[test]
    fn a_script_needs_the_servers_it_names() {
        use crate::config::ToolPrefix;
        let needs = |code: &str, prefix| script_needs_server(code, "my-docs", prefix);

        assert!(needs(
            "await tools.mcp__my_docs__find({})",
            ToolPrefix::Server
        ));
        // A script writes a tool's codemode identifier, where `-` is `_`: `my-docs_find` is
        // `tools.my_docs_find`, in every prefix mode.
        assert!(needs("await tools.my_docs_find({})", ToolPrefix::Server));
        assert!(needs("await tools.my_docs_find({})", ToolPrefix::Short));
        assert!(needs("await tools.mcp__my_docs_find({})", ToolPrefix::Mcp));
        assert!(needs("await tools.my-docs_find({})", ToolPrefix::Server));
        assert!(!needs("await tools.other_find({})", ToolPrefix::Server));
        assert!(!needs("return 1", ToolPrefix::Server));
        // Discovery needs every server, but only as a word: `searchToolsNow` is a different name.
        assert!(needs("return await searchTools('x')", ToolPrefix::Server));
        assert!(needs("ALL_TOOLS.map(t => t.name)", ToolPrefix::Server));
        assert!(needs("await describeNamespace('x')", ToolPrefix::Server));
        assert!(needs("await describeTool('x')", ToolPrefix::Server));
        assert!(!needs("const searchToolsNow = 1", ToolPrefix::Server));
        assert!(!needs("my_ALL_TOOLS_2", ToolPrefix::Server));
        // With prefixes off a tool name says nothing about its server.
        assert!(needs("await tools.find({})", ToolPrefix::None));
    }

    /// The wait is a DECLARED one: the dispatcher's 5 s budget would otherwise drop the handler
    /// (and, `tool_call` failing closed, block the call). Run through the real dispatcher under a
    /// budget a fifth of the server's start-up time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_wait_outlives_the_dispatch_budget_without_blocking_the_call() {
        use cyrup_ext::{Dispatcher, NativeHandle, Reduced, Subscriptions};

        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled(dir.path(), 2).await;
        let subs = Subscriptions::empty().with(cyrup_ext::EventKind::ToolCall);
        let handle = Arc::new(NativeHandle::new(
            Arc::clone(&ext) as Arc<dyn NativeExtension>,
            subs,
            event_ctx(),
        ));
        let dispatcher = Dispatcher::with_budget(std::time::Duration::from_millis(400));
        dispatcher.add(handle).unwrap();

        let reduced = dispatcher
            .dispatch_block_mutate(
                tool_call_event(
                    "codemode",
                    serde_json::json!({ "code": "await tools.slow_echo({})" }),
                ),
                &cyrup_core::CancelToken::new(),
            )
            .await;

        assert!(
            matches!(reduced, Reduced::Pass(_)),
            "the call goes on to run, not blocked by a handler that outlived its budget: {reduced:?}"
        );
        assert!(committed(&ext));
    }

    /// While it waits the handler holds the declared guard for exactly that, and drops it after.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_wait_is_declared_while_it_lasts() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled(dir.path(), 2).await;
        let ctx = event_ctx();
        let gate = ctx.human_wait_gate();
        let event = tool_call_event("codemode", serde_json::json!({ "code": "ALL_TOOLS" }));

        let seen = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !gate
                    .live_kinds()
                    .contains(&cyrup_ext::SanctionedWaitKind::ServerConnect)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok()
        };
        let (_, declared) = tokio::join!(ext.on_event(&event, &ctx), seen);

        assert!(
            declared,
            "no ServerConnect wait was declared while the handler waited"
        );
        assert!(
            gate.live_kinds().is_empty(),
            "the guard is dropped when the wait ends"
        );
    }

    /// The first prompt waits for a server that is still starting, and a start that outlives the
    /// dispatcher's 5 s budget is not an error. The wait ran undeclared, so the dispatcher dropped
    /// the handler at the budget, logged `extension timed out (epoch deadline)` and showed
    /// `Extension error (mcp)` for a server that was merely slow, having held the prompt for the
    /// whole budget to no purpose. Run through the real dispatcher under a budget a fifth of the
    /// server's start-up time: the handler must still be waiting, and the build committed, when the
    /// dispatch returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_first_prompt_waits_for_a_starting_server_past_the_dispatch_budget() {
        use cyrup_ext::{Dispatcher, NativeHandle, Reduced, Subscriptions};

        let dir = tempfile::tempdir().unwrap();
        let registrar = Arc::new(RecordingRegistrar::default());
        let ext = start_unsettled_where(
            dir.path(),
            2,
            serde_json::json!({ "directTools": true }),
            |ext| {
                ext.set_late_registrar(Arc::clone(&registrar) as Arc<dyn cyrup_ext::LateRegistrar>);
                ext
            },
        )
        .await;
        let subs = Subscriptions::empty().with(cyrup_ext::EventKind::Input);
        let handle = Arc::new(NativeHandle::new(
            Arc::clone(&ext) as Arc<dyn NativeExtension>,
            subs,
            event_ctx(),
        ));
        let dispatcher = Dispatcher::with_budget(std::time::Duration::from_millis(400));
        dispatcher.add(handle).unwrap();

        let reduced = dispatcher
            .dispatch_block_mutate(input_event(), &cyrup_core::CancelToken::new())
            .await;

        assert!(
            matches!(reduced, Reduced::Pass(_)),
            "the submission goes on: {reduced:?}"
        );
        assert!(
            registrar.tools().contains(&"slow_echo".to_string()),
            "the handler was cut at the budget before the server's tools were registered: {:?}",
            registrar.tools()
        );
    }

    /// MCP-629 — the first prompt waits for the servers whose tools it declares, each on its own,
    /// not for the build: a fast server that declares tools next to a slow one that declares none
    /// does not hold the first prompt for the slow one, and the fast one's tools are registered
    /// when the prompt goes on. Before, the wait was on the whole build and the tools came at its
    /// commit, so the prompt waited for the slow server and the fast server's tools came with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_first_prompt_waits_for_the_servers_that_declare_tools_and_no_others() {
        let dir = tempfile::tempdir().unwrap();
        let mut fast = fixture_server(&dir.path().join("fast-started"));
        if let Some(entry) = fast.as_object_mut() {
            entry.insert("directTools".to_string(), serde_json::json!(true));
            entry.insert("lifecycle".to_string(), serde_json::json!("keep-alive"));
        }
        let slow = slow_fixture_server(&dir.path().join("slow-started"), 4);
        let config: McpConfig = serde_json::from_value(serde_json::json!({
            "mcpServers": { "fast": fast, "slow": slow }
        }))
        .unwrap();
        let registrar = Arc::new(RecordingRegistrar::default());
        let ext = McpExtension::with_config(
            McpDirs::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
            Some(config),
        )
        .with_home(dir.path().to_path_buf());
        ext.set_late_registrar(Arc::clone(&registrar) as Arc<dyn cyrup_ext::LateRegistrar>);
        let ext = ext.into_arc();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let _ = ext.on_event(&session_start_event(), &event_ctx()).await;

        let started = std::time::Instant::now();
        let _ = ext.on_event(&input_event(), &event_ctx()).await;
        let waited = started.elapsed();

        assert!(
            waited < std::time::Duration::from_secs(3),
            "the first prompt waited {waited:?}, as long as the server that declares no tools"
        );
        assert!(
            registrar.tools().contains(&"fast_echo".to_string()),
            "the fast server's tools are not in the first request: {:?}",
            registrar.tools()
        );
        assert!(
            ext.state().is_none() && ext.init_task().is_some(),
            "the slow server is still starting: the build goes on"
        );
    }

    /// MCP-631 — a direct call that lands while the build runs waits for the build itself, not
    /// for a fixed 30 s, and ends at its own cancel. Before, it gave up at 30 s with
    /// `init_timeout` whatever the build was doing, and an aborted turn sat out the 30 s because
    /// the wait never looked at the call's token.
    #[tokio::test(start_paused = true)]
    async fn a_direct_call_waits_for_the_build_itself_and_ends_at_its_own_cancel() {
        use crate::registration::McpToolDispatch;
        let pending = || {
            Build::detached(
                futures::future::pending::<Result<Arc<McpState>, Arc<McpError>>>()
                    .boxed()
                    .shared(),
            )
        };
        let spec = crate::registration::DirectToolSpec {
            server_name: "slow".to_string(),
            original_name: "echo".to_string(),
            prefixed_name: "slow_echo".to_string(),
            description: "echo".to_string(),
            input_schema: None,
            resource_uri: None,
            lazy: false,
        };
        let ext = extension().into_arc();
        let dispatch = crate::dispatch::McpDispatch::new(Arc::downgrade(&ext));
        let call = |cancel: cyrup_core::CancelToken| {
            dispatch.call_direct(
                &spec,
                cyrup_core::ToolCallId::from("call-1"),
                serde_json::json!({}),
                cancel,
                Box::new(|_| {}),
            )
        };

        // A build that settles after 40 s is answered then, not abandoned at 30 s.
        let build = pending();
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&build));
        let settler = {
            let build = Arc::clone(&build);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(40)).await;
                build.settle(BuildState::Failed("the server never answered".to_string()));
            })
        };
        // Each call is raced against a bound well past the instant it should end at, so a wait that
        // misses its end fails here, on the paused clock, instead of parking the test forever.
        let bound = std::time::Duration::from_secs(120);
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(bound, call(cyrup_core::CancelToken::new()))
            .await
            .expect("the call is answered when its build settles")
            .expect("a failed build is reported, not thrown");
        assert_eq!(
            result.details.as_ref().and_then(|d| d.get("error")),
            Some(&serde_json::json!("init_failed")),
            "{result:?}"
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(40));
        settler.await.unwrap();

        // A build that never settles: the call's own cancel ends the wait, at the cancel.
        *ext.init_task.lock().unwrap() = Some(pending());
        let cancel = cyrup_core::CancelToken::new();
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                cancel.cancel();
            })
        };
        let started = tokio::time::Instant::now();
        let error = tokio::time::timeout(bound, call(cancel))
            .await
            .expect("the call ends at its own cancel")
            .expect_err("an aborted call throws");
        assert_eq!(error.message, crate::abort::ABORTED_FALLBACK_REASON);
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(2));
        canceller.await.unwrap();

        // `throwIfAborted(signal)`: a call cancelled before it began does not wait at all.
        let cancel = cyrup_core::CancelToken::new();
        cancel.cancel();
        let started = tokio::time::Instant::now();
        assert!(
            tokio::time::timeout(bound, call(cancel))
                .await
                .expect("a call cancelled before it began does not wait")
                .is_err()
        );
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);
    }

    /// MCP-628 (a) — a script's wait for the servers it names is charged to its `timeout_ms`: the
    /// script starts with what is left. Before, the wait and the script were separate budgets, so
    /// a script that asked for three seconds could take six.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_scripts_wait_is_taken_off_its_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(
            dir.path(),
            1,
            serde_json::json!({ "directTools": true }),
            |ext| ext,
        )
        .await;
        let code = "// @options: {\"timeout_ms\": 6000}\nreturn await tools.slow_echo({})";

        let started = std::time::Instant::now();
        let outcome = ext
            .on_event(
                &tool_call_event("codemode", serde_json::json!({ "code": code })),
                &event_ctx(),
            )
            .await;
        let waited = started.elapsed();

        let HookOutcome::Mutate(cyrup_ext::EventPatch::ToolInput(input)) = outcome else {
            panic!("the script was not charged for its {waited:?} wait: {outcome:?}");
        };
        let charged =
            cyrup_codemode::source::parse_codemode_source(input["code"].as_str().unwrap()).unwrap();
        let left = charged.options.timeout_ms.unwrap();
        let spent = 6000 - left;
        // What is left is rounded down to whole milliseconds, so what is charged is the wait
        // rounded up: within a millisecond above the wait seen from here, never below its start.
        assert!(
            waited >= std::time::Duration::from_millis(900)
                && u128::from(spent) <= waited.as_millis() + 1
                && u128::from(spent) + 50 >= waited.as_millis(),
            "waited {waited:?}, charged {spent} ms"
        );
        assert_eq!(
            charged.code,
            cyrup_codemode::source::parse_codemode_source(code)
                .unwrap()
                .code,
            "only the timeout changes"
        );
    }

    /// MCP-628 (a) and (b) — a script whose whole `timeout_ms` went on the wait is not started:
    /// the call ends at its own limit and says which server it was waiting for, in the result the
    /// model reads (a block's reason is the tool result's text in every mode).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_script_whose_whole_timeout_went_on_the_wait_is_not_started_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(
            dir.path(),
            4,
            serde_json::json!({ "directTools": true }),
            |ext| ext,
        )
        .await;
        let code = "// @options: {\"timeout_ms\": 600}\nreturn await tools.slow_echo({})";

        let started = std::time::Instant::now();
        let outcome = ext
            .on_event(
                &tool_call_event("codemode", serde_json::json!({ "code": code })),
                &event_ctx(),
            )
            .await;
        let waited = started.elapsed();

        assert!(
            waited >= std::time::Duration::from_millis(600)
                && waited < std::time::Duration::from_millis(1500),
            "the call ended {waited:?} after it began, its limit is 600 ms"
        );
        let HookOutcome::Block {
            reason: Some(reason),
            ..
        } = outcome
        else {
            panic!("the script was started with nothing left: {outcome:?}");
        };
        assert!(reason.contains("600 ms"), "{reason}");
        assert!(reason.contains("\"slow\""), "{reason}");
    }

    /// MCP-628 (b) — a call that went ahead without a server says so in its own result, in every
    /// mode, so a `-p` run's model learns why the server's tools are missing. Before, the only word
    /// was a UI notice, which a `-p` run never shows and the model never reads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_that_went_ahead_without_a_server_says_so_in_its_result() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(
            dir.path(),
            4,
            serde_json::json!({ "directTools": true }),
            |ext| ext.with_tool_call_wait(std::time::Duration::from_millis(300)),
        )
        .await;
        let call = tool_call_event(
            "codemode",
            serde_json::json!({ "code": "return await tools.slow_echo({})" }),
        );
        let outcome = ext.on_event(&call, &event_ctx()).await;
        assert!(
            matches!(outcome, HookOutcome::Noop),
            "no timeout_ms, so nothing to charge: {outcome:?}"
        );

        let result = HostEvent::ToolResult {
            call_id: "c1".into(),
            name: "codemode".to_string(),
            input: serde_json::json!({}),
            content: vec![cyrup_core::Content::text(
                "Script error: tools.slow_echo is not a function",
            )],
            details: None,
            structured_content: Some(serde_json::json!({ "kept": true })),
            is_error: true,
            usage: None,
            terminate: cyrup_core::TerminateHint::Unspecified,
        };
        let HookOutcome::Mutate(cyrup_ext::EventPatch::ToolResult {
            content: Some(content),
            structured_content,
            is_error,
            ..
        }) = ext.on_event(&result, &event_ctx()).await
        else {
            panic!("the result does not say the server was still connecting");
        };
        let texts: Vec<String> = content
            .iter()
            .filter_map(|block| match block {
                cyrup_core::Content::Text { text, .. } => Some(text.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            [
                "Script error: tools.slow_echo is not a function".to_string(),
                "MCP server \"slow\" is still connecting; its tools were not available to this \
                 call."
                    .to_string(),
            ]
        );
        assert_eq!(
            structured_content.as_deref(),
            Some(&serde_json::json!({ "kept": true })),
            "appending to the content must not drop the structured content"
        );
        assert_eq!(is_error, None, "the outcome of the call is the tool's");
        assert!(
            matches!(ext.on_event(&result, &event_ctx()).await, HookOutcome::Noop),
            "the note belongs to one result"
        );
    }

    /// A new session's start shuts the previous session's servers down before it builds its own,
    /// and closing a server waits on the server. Under the dispatcher's 5 s budget a slow teardown
    /// cut the handler before it started the build, and the new session had no MCP at all; the
    /// teardown is a declared wait now, bounded by what it waits on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_slow_teardown_of_the_previous_session_does_not_cost_the_next_one_its_build() {
        use cyrup_ext::{Dispatcher, NativeHandle, Subscriptions};

        let dir = tempfile::tempdir().unwrap();
        // A server that keeps running after its stdin closes: the close waits for it, then kills it.
        let lingering = serde_json::json!({
            "command": "sh",
            "args": [
                "-c",
                format!("{LIVE_MCP}\nsleep 30"),
                "sh",
                rmcp::model::ProtocolVersion::LATEST.as_str(),
                dir.path().join("started").to_string_lossy(),
            ],
            "lifecycle": "keep-alive",
        });
        let (ext, _state) = start_and_settle(
            dir.path(),
            serde_json::json!({ "lingering": lingering }),
            "lingering",
        )
        .await;

        let subs = Subscriptions::empty().with(cyrup_ext::EventKind::SessionStart);
        let handle = Arc::new(NativeHandle::new(
            Arc::clone(&ext) as Arc<dyn NativeExtension>,
            subs,
            event_ctx(),
        ));
        let dispatcher = Dispatcher::with_budget(std::time::Duration::from_millis(400));
        dispatcher.add(handle).unwrap();
        dispatcher
            .dispatch_notify(&session_start_event(), &cyrup_core::CancelToken::new())
            .await;

        assert!(
            ext.init_task().is_some() || ext.state().is_some(),
            "the handler was cut while the previous session's server was closing, before it \
             started the new session's build"
        );
    }

    fn session_shutdown_event() -> HostEvent {
        HostEvent::SessionShutdown {
            reason: "quit".to_string(),
            target_session_file: None,
        }
    }

    /// MCP-640 — a `session_shutdown` whose teardown takes 8 s runs to its end through the real
    /// [`cyrup_ext::Dispatcher`] and its default 5 s budget (paused clock). The teardown's closes
    /// are the owner's cleanups, run together; one of them takes 8 s. Red at the base, where the
    /// wait was not declared: the dispatch returned at 5 s and the 8 s close never finished.
    #[tokio::test(start_paused = true)]
    async fn mcp640_a_teardown_longer_than_the_budget_runs_to_its_end() {
        use cyrup_ext::{Dispatcher, NativeHandle, Subscriptions};

        let closed: Arc<std::sync::Mutex<Vec<&'static str>>> = Arc::default();
        let owner = Arc::new(McpRuntimeOwner::new());
        for (name, takes) in [("quick", 0), ("slow", 8)] {
            let closed = Arc::clone(&closed);
            owner.add_cleanup(Box::new(move || {
                Box::pin(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(takes)).await;
                    closed.lock().unwrap().push(name);
                    Ok(())
                })
            }));
        }
        let ext = extension().into_arc();
        *ext.owner.lock().unwrap() = Some(owner);

        let handle = Arc::new(NativeHandle::new(
            Arc::clone(&ext) as Arc<dyn NativeExtension>,
            Subscriptions::empty().with(cyrup_ext::EventKind::SessionShutdown),
            event_ctx(),
        ));
        let dispatcher = Dispatcher::new();
        dispatcher.add(handle).unwrap();

        let started = tokio::time::Instant::now();
        dispatcher
            .dispatch_notify(&session_shutdown_event(), &cyrup_core::CancelToken::new())
            .await;

        let mut closed = closed.lock().unwrap().clone();
        closed.sort_unstable();
        assert_eq!(
            closed,
            ["quick", "slow"],
            "every close runs, the 8 s one included"
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(8));
    }

    /// MCP-640 with real servers: through the real dispatcher (its budget shortened to 400 ms, as
    /// `a_slow_teardown_of_the_previous_session_does_not_cost_the_next_one_its_build` does, so the
    /// test takes about a second rather than five), a stdio child that needs a second to exit after
    /// its stdin closes gets that second and exits by itself, and an HTTP session whose `DELETE`
    /// takes a second is ended. Red at the base: the handler was cut at the budget, the child was
    /// killed before it wrote `graceful`, and the `DELETE` was never answered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mcp640_a_cut_shutdown_neither_kills_a_child_early_nor_leaves_a_session_open() {
        use cyrup_ext::{Dispatcher, NativeHandle, Subscriptions};

        let dir = tempfile::tempdir().unwrap();
        let graceful = dir.path().join("graceful");
        let remote = crate::runtime::connection_builder_tests::HttpFixture::start_with_slow_delete(
            std::time::Duration::from_secs(1),
        )
        .await;
        let child = serde_json::json!({
            "command": "sh",
            "args": [
                "-c",
                format!("{LIVE_MCP}\nsleep 1\n: > \"$3\""),
                "sh",
                rmcp::model::ProtocolVersion::LATEST.as_str(),
                dir.path().join("child-started").to_string_lossy(),
                graceful.to_string_lossy(),
            ],
            "lifecycle": "keep-alive",
        });
        let (ext, state) = start_and_settle(
            dir.path(),
            serde_json::json!({
                "child": child,
                "remote": { "url": remote.url, "lifecycle": "keep-alive" },
            }),
            "child",
        )
        .await;
        assert!(
            state.manager.get_connection("remote").is_some(),
            "the precondition: the HTTP session is open"
        );

        let handle = Arc::new(NativeHandle::new(
            Arc::clone(&ext) as Arc<dyn NativeExtension>,
            Subscriptions::empty().with(cyrup_ext::EventKind::SessionShutdown),
            event_ctx(),
        ));
        let dispatcher = Dispatcher::with_budget(std::time::Duration::from_millis(400));
        dispatcher.add(handle).unwrap();
        dispatcher
            .dispatch_notify(&session_shutdown_event(), &cyrup_core::CancelToken::new())
            .await;

        assert!(
            graceful.exists(),
            "the child was killed before the end of its grace"
        );
        assert_eq!(
            remote
                .deletes_answered
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the HTTP session was not ended"
        );
    }

    /// While it waits for the build the handler holds the declared guard, and drops it after.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_first_prompts_wait_is_declared_while_it_lasts() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(
            dir.path(),
            2,
            serde_json::json!({ "directTools": true }),
            |ext| ext,
        )
        .await;
        let ctx = event_ctx();
        let gate = ctx.human_wait_gate();

        let seen = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !gate
                    .live_kinds()
                    .contains(&cyrup_ext::SanctionedWaitKind::ServerConnect)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok()
        };
        let event = input_event();
        let (_, declared) = tokio::join!(ext.on_event(&event, &ctx), seen);

        assert!(
            declared,
            "no ServerConnect wait was declared while it waited"
        );
        assert!(gate.live_kinds().is_empty(), "the guard outlived the wait");
    }

    /// A build that outlasts the wait's own bound ends the wait quietly: the handler returns
    /// before the dispatcher's budget could cut it, and the build carries on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_server_slower_than_the_wait_ends_it_without_failing_the_handler() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled(dir.path(), 3).await;
        let ctx = event_ctx();
        let gate = ctx.human_wait_gate();
        let build = ext.init_task().unwrap();

        let started = std::time::Instant::now();
        let waited = ext
            .wait_for_servers(
                &build,
                &["slow".to_string()].into_iter().collect(),
                &std::collections::BTreeSet::new(),
                std::time::Duration::from_millis(150),
                &ctx,
            )
            .await;

        assert_eq!(
            waited,
            crate::startup::Waited::GaveUp(vec!["slow".to_string()]),
            "the server needs seconds, the wait allowed 150 ms"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(
            ext.init_task().is_some(),
            "the build goes on in the background"
        );
        assert!(gate.live_kinds().is_empty());
    }

    /// `waitForDirectServers` @v1.0.4 holds the first prompt only for servers that declare tools to
    /// the model. Measured through the real binary before this: a server that never answered held
    /// every session's first prompt for 10.4 s in gateway mode and in `directTools: "search"` as
    /// well, and a `-p` run printed nothing while it did.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_first_prompt_is_not_held_for_servers_that_declare_no_tools() {
        for direct in [
            serde_json::json!({}),
            serde_json::json!({ "directTools": "search" }),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ext = start_unsettled_where(dir.path(), 3, direct.clone(), |ext| ext).await;

            let started = std::time::Instant::now();
            let _ = ext.on_event(&input_event(), &event_ctx()).await;

            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "{direct}: the first prompt waited {:?} for a server it does not need",
                started.elapsed()
            );
            assert!(ext.init_task().is_some(), "{direct}: the build goes on");
        }
    }

    /// Only the first prompt of a session waits (`waitedForStartup`), and a new session start gives
    /// the next one its turn again (`index.ts:1003`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_the_first_prompt_of_a_session_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(
            dir.path(),
            3,
            serde_json::json!({ "directTools": true }),
            |ext| ext,
        )
        .await;

        assert_eq!(
            ext.first_prompt_servers(),
            Some(["slow".to_string()].into_iter().collect()),
            "the first prompt waits for a direct server"
        );
        assert_eq!(ext.first_prompt_servers(), None, "the second does not");
        let _ = ext.on_event(&session_start_event(), &event_ctx()).await;
        assert!(
            ext.first_prompt_servers().is_some(),
            "a new session start gives it back"
        );
    }

    /// The give-up notice of `waitForDirectServers`, so a session with a UI is told why the tools
    /// are not there yet; and a wait that ended at its bound is the last one for that build.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_script_does_not_wait_again_for_a_build_it_has_waited_the_whole_bound_for() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(dir.path(), 4, serde_json::json!({}), |ext| {
            ext.with_tool_call_wait(std::time::Duration::from_millis(400))
        })
        .await;
        let services = ToolSetServices::with_active(&[]);
        bind_services(&ext, &services);
        let event = tool_call_event("codemode", serde_json::json!({ "code": "ALL_TOOLS" }));

        let first = std::time::Instant::now();
        let _ = ext.on_event(&event, &event_ctx()).await;
        let first = first.elapsed();
        assert!(
            first >= std::time::Duration::from_millis(350),
            "the first script waited for the server: {first:?}"
        );
        assert_eq!(
            services.notices(),
            ["MCP servers are still connecting; their tools become available once connected."]
        );

        let second = std::time::Instant::now();
        let _ = ext.on_event(&event, &event_ctx()).await;
        assert!(
            second.elapsed() < std::time::Duration::from_millis(150),
            "the second waited {:?} for a build the first had given up on",
            second.elapsed()
        );
        assert_eq!(services.notices().len(), 1, "and said nothing more");

        // `tool_search` reaches every server and shares the memory.
        let search = std::time::Instant::now();
        let _ = ext
            .on_event(
                &tool_call_event("tool_search", serde_json::json!({ "query": "x" })),
                &event_ctx(),
            )
            .await;
        assert!(search.elapsed() < std::time::Duration::from_millis(150));
    }

    /// What call `c1`'s `tool_result` hook appends to its result: the still-connecting note, or
    /// nothing when it leaves the result alone.
    async fn appended_to_result(ext: &McpExtension) -> Vec<String> {
        let result = HostEvent::ToolResult {
            call_id: "c1".into(),
            name: "codemode".to_string(),
            input: serde_json::json!({}),
            content: vec![cyrup_core::Content::text("ran")],
            details: None,
            structured_content: None,
            is_error: false,
            usage: None,
            terminate: cyrup_core::TerminateHint::Unspecified,
        };
        match ext.on_event(&result, &event_ctx()).await {
            HookOutcome::Mutate(cyrup_ext::EventPatch::ToolResult {
                content: Some(content),
                ..
            }) => content
                .iter()
                .skip(1)
                .filter_map(|block| match block {
                    cyrup_core::Content::Text { text, .. } => Some(text.to_string()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// A server reached through the `mcp` gateway waits for the build, so a script that names one
    /// is held by whichever server holds the build. When that wait gives up, the script is told
    /// which server that is, and the next script that names the gateway server does not wait for
    /// the same build again. Before, a gateway server that had already settled gave up naming
    /// nobody: nothing was noted and nothing remembered, and every script paid the whole wait
    /// again for as long as the build was held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_script_through_the_gateway_is_told_what_holds_the_build_and_waits_for_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let servers = serde_json::json!({
            "gw": fixture_server(&dir.path().join("gw-started")),
            "slow": slow_fixture_server(&dir.path().join("slow-started"), 8),
        });
        let config: McpConfig =
            serde_json::from_value(serde_json::json!({ "mcpServers": servers })).unwrap();
        let ext = McpExtension::with_config(
            McpDirs::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
            Some(config),
        )
        .with_home(dir.path().to_path_buf())
        .with_tool_call_wait(std::time::Duration::from_millis(400))
        .into_arc();
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let _ = ext.on_event(&session_start_event(), &event_ctx()).await;
        let build = ext.init_task().expect("the build is in flight");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !build.startup.progress().pending(["gw"]).is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the gateway server settles while the slow one holds the build");
        let call = tool_call_event(
            "codemode",
            serde_json::json!({
                "code": "return await tools.mcp({ tool: \"gw_echo\", args: {} })"
            }),
        );
        let told = [still_connecting_note(&["slow".to_string()])];

        let first = std::time::Instant::now();
        let _ = ext.on_event(&call, &event_ctx()).await;
        let first = first.elapsed();
        assert!(
            first >= std::time::Duration::from_millis(350),
            "the script waited for the build: {first:?}"
        );
        assert_eq!(appended_to_result(&ext).await, told);

        let second = std::time::Instant::now();
        let _ = ext.on_event(&call, &event_ctx()).await;
        assert!(
            second.elapsed() < std::time::Duration::from_millis(150),
            "the second script waited {:?} for a build the first had waited out",
            second.elapsed()
        );
        assert_eq!(appended_to_result(&ext).await, told, "and is told the same");
        assert!(
            ext.init_task().is_some(),
            "the slow server still holds the build"
        );
    }

    /// A wait that found every server ready took microseconds and costs the script nothing: its
    /// source is left as it is, and a script that asked for one millisecond is run. A wait that
    /// took time is charged in whole milliseconds.
    #[test]
    fn only_a_wait_that_took_time_is_charged_to_the_script() {
        let limit = |ms| ScriptBudget::Limit(std::time::Duration::from_millis(ms));
        let one = "// @options: {\"timeout_ms\": 1}\nreturn 1";
        assert_eq!(
            charge_script(one, limit(1), std::time::Duration::from_micros(40)),
            Ok(None)
        );
        let six = "// @options: {\"timeout_ms\": 6000}\nreturn 1";
        assert_eq!(
            charge_script(six, limit(6000), std::time::Duration::from_micros(900)),
            Ok(None)
        );
        let charged = charge_script(six, limit(6000), std::time::Duration::from_micros(1500))
            .unwrap()
            .unwrap();
        assert!(charged.contains("5999"), "{charged}");
        assert_eq!(
            charge_script(six, limit(6000), std::time::Duration::from_millis(6000)),
            Err(std::time::Duration::from_millis(6000))
        );
    }

    /// [CYRUP-DELTA] A script's own `timeout_ms` bounds the wait that comes before it: it asked for
    /// a deadline on the whole script and was waiting two minutes before the script started. Measured
    /// through the real binary before this: `timeout_ms: 3000` on a script that searched while a
    /// server never answered took 130.7 s. A wait cut by the script's bound is not a wait out of the
    /// build: a script that allows more waits again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_wait_before_a_script_is_bounded_by_its_own_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ext = start_unsettled_where(dir.path(), 4, serde_json::json!({}), |ext| {
            ext.with_tool_call_wait(std::time::Duration::from_millis(1500))
        })
        .await;
        let short = tool_call_event(
            "codemode",
            serde_json::json!({ "code": "// @options: {\"timeout_ms\": 200}\nALL_TOOLS" }),
        );

        let started = std::time::Instant::now();
        let _ = ext.on_event(&short, &event_ctx()).await;
        let waited = started.elapsed();
        assert!(
            waited >= std::time::Duration::from_millis(150)
                && waited < std::time::Duration::from_millis(1000),
            "the wait ran for {waited:?}, the script allowed 200 ms"
        );

        let plain = tool_call_event("codemode", serde_json::json!({ "code": "ALL_TOOLS" }));
        let again = std::time::Instant::now();
        let _ = ext.on_event(&plain, &event_ctx()).await;
        assert!(
            again.elapsed() >= std::time::Duration::from_millis(1300),
            "a script that allows the whole bound still waits it: {:?}",
            again.elapsed()
        );
    }

    /// MCP-598's first and most-likely-hit failure: **a server added after the first session was
    /// never discovered.** `bootstrapAll` was set only when the cache *file* was absent, so with a
    /// file present a plain `lazy` server was absent from search and from the direct-tool surface
    /// until the model happened to call it by name — and with MCP-595's age limit gone, for ever.
    ///
    /// The already-cached server is the control: it must **not** be reconnected, which is what
    /// makes this a per-server decision rather than a blanket bootstrap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_server_added_after_a_cache_file_exists_is_discovered() {
        let dir = tempfile::tempdir().unwrap();
        let cached_marker = dir.path().join("cached-started");
        let added_marker = dir.path().join("added-started");
        let servers = serde_json::json!({
            "cached": fixture_server(&cached_marker),
            "added": fixture_server(&added_marker),
        });

        // Seed a VALID entry for `cached` only, under the digest the reader will recompute.
        let config: McpConfig =
            serde_json::from_value(serde_json::json!({ "mcpServers": servers.clone() })).unwrap();
        let cached_definition = config
            .mcp_servers
            .get("cached")
            .expect("the config names it")
            .clone();
        let mut seed = crate::dirs::MetadataCache::default();
        seed.servers.insert(
            "cached".to_string(),
            crate::dirs::ServerCacheEntry {
                config_hash: crate::registration::default_server_hasher(&cached_definition)
                    .expect("no url, so the hash cannot throw"),
                tools: vec![crate::dirs::CachedTool {
                    name: "echo".to_string(),
                    ..crate::dirs::CachedTool::default()
                }],
                cached_at: crate::dirs::now_ms(),
                ..crate::dirs::ServerCacheEntry::default()
            },
        );
        let cache_path = dir.path().join("mcp-cache.json");
        crate::dirs::save_metadata_cache(&cache_path, &seed).unwrap();

        let (_ext, _state) = start_and_settle(dir.path(), servers, "added").await;

        assert!(
            added_marker.exists(),
            "the newly configured server must be connected and discovered"
        );
        assert!(
            !cached_marker.exists(),
            "a server with a valid cache entry must NOT be reconnected at startup"
        );
        let cache = crate::dirs::load_metadata_cache(&cache_path).expect("the pass flushed");
        assert!(
            cache
                .servers
                .get("added")
                .is_some_and(|entry| entry.tools.iter().any(|tool| tool.name == "echo")),
            "and its catalogue reached the ONE merged write: {cache:?}"
        );
        assert!(
            cache.servers.contains_key("cached"),
            "the merged write must not erase the entry it did not touch"
        );
    }

    /// MCP-598's second failure: **a first run connected every enabled server and left them all
    /// running** until the idle sweep started, which is after initialization.
    ///
    /// `resident = lifecycle !== "lazy" || effectiveIdleTimeout === 0`: the `keep-alive` server
    /// stays, the `lazy` one is closed the moment its catalogue is captured.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_non_resident_server_is_closed_after_startup_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let keeper_marker = dir.path().join("keeper-started");
        let lazy_marker = dir.path().join("lazy-started");
        let mut keeper = fixture_server(&keeper_marker);
        if let Some(object) = keeper.as_object_mut() {
            object.insert("lifecycle".to_string(), serde_json::json!("keep-alive"));
        }
        let servers = serde_json::json!({
            "keeper": keeper,
            "transient": fixture_server(&lazy_marker),
        });

        let (_ext, state) = start_and_settle(dir.path(), servers, "transient").await;
        // Both were connected — both children ran.
        assert!(keeper_marker.exists() && lazy_marker.exists());

        assert!(
            state
                .manager
                .get_connection("keeper")
                .is_some_and(|connection| connection.status()
                    == crate::lifecycle::ConnectionStatus::Connected),
            "a keep-alive server is resident and stays connected"
        );
        assert!(
            state
                .manager
                .get_connection("transient")
                .is_none_or(|connection| connection.status()
                    != crate::lifecycle::ConnectionStatus::Connected),
            "a lazy server with a non-zero idle timeout is closed once captured"
        );
        // …and both catalogues were published and written regardless.
        let cache = crate::dirs::load_metadata_cache(&dir.path().join("mcp-cache.json"))
            .expect("the pass flushed");
        assert!(
            cache.servers.contains_key("keeper") && cache.servers.contains_key("transient"),
            "one merged write carries every server the pass discovered: {cache:?}"
        );
    }

    /// MCP-598's third stated failure: **each discovered server rereads and rewrites the whole
    /// cache file.** `149fdf1` deletes `updateMetadataCache(state, name)` from the publication loop
    /// (`init.ts:259` of that diff), leaving §12's merged write as the pass's ONLY write.
    ///
    /// Asserted without counting writes, because a write is a rename and leaves nothing to count.
    /// Instead it is asserted through the one thing the two writes disagree about: §12's write
    /// honours `startupSnapshot`'s "disk is newer for the same config" rule and skips the entry,
    /// while the publication loop's write passed no snapshot and was plain last-write-wins. So a
    /// disk entry whose `cachedAt` is in the future, under a matching `configHash`, must SURVIVE
    /// the pass untouched — and did not, because the second write put the fresh entry over it.
    ///
    /// `ttlMs: 0` is what makes the entry invalid (a server saying "never cache this") so the
    /// server is still discovered, while leaving `configHash` matching and `discoveryFailed`
    /// absent, which is exactly the shape the skip rule tests.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_startup_pass_writes_the_cache_once_and_the_write_respects_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let keeper_marker = dir.path().join("keeper-started");
        let mut keeper = fixture_server(&keeper_marker);
        if let Some(object) = keeper.as_object_mut() {
            // Resident, so the connection is still live when the publication loop runs — which is
            // the only case in which the deleted write did anything at all.
            object.insert("lifecycle".to_string(), serde_json::json!("keep-alive"));
        }
        let servers = serde_json::json!({ "keeper": keeper });
        let config: McpConfig =
            serde_json::from_value(serde_json::json!({ "mcpServers": servers.clone() })).unwrap();

        // An hour into the future: "another process discovered the same config more recently".
        let future = crate::dirs::now_ms() + 3_600_000;
        let mut seed = crate::dirs::MetadataCache::default();
        seed.servers.insert(
            "keeper".to_string(),
            crate::dirs::ServerCacheEntry {
                config_hash: crate::registration::default_server_hasher(
                    config
                        .mcp_servers
                        .get("keeper")
                        .expect("the config names it"),
                )
                .expect("no url, so the hash cannot throw"),
                ttl_ms: Some(0),
                cached_at: future,
                ..crate::dirs::ServerCacheEntry::default()
            },
        );
        let cache_path = dir.path().join("mcp-cache.json");
        crate::dirs::save_metadata_cache(&cache_path, &seed).unwrap();

        let (_ext, _state) = start_and_settle(dir.path(), servers, "keeper").await;
        assert!(
            keeper_marker.exists(),
            "a `ttlMs: 0` entry is not a valid one, so the server is still discovered"
        );
        // The publication `start_and_settle` waits on happens EARLIER in the loop body than the
        // write this test is about, so settle before reading the file — otherwise the red proof
        // could win the race and read the cache before the second write lands.
        tokio::time::sleep(std::time::Duration::from_millis(750)).await;

        let cache = crate::dirs::load_metadata_cache(&cache_path).expect("the pass flushed");
        let entry = cache
            .servers
            .get("keeper")
            .expect("the entry is still there");
        assert_eq!(
            (entry.cached_at, entry.ttl_ms),
            (future, Some(0)),
            "the pass's ONE write is the snapshot-aware merged one, which leaves a newer disk \
             entry for the same config alone; a second last-write-wins write would have put the \
             freshly captured entry over it: {entry:?}"
        );
    }

    /// MCP-598's third half, from the same commit as the other two and the one with a user-visible
    /// shape: `const residentResults = results.filter(r => r.resident)` (`init.ts:464`), and the
    /// summary's counts and total are taken over **that** set (`:465-470`).
    ///
    /// Once a non-resident server is closed the moment its catalogue is captured — which is the
    /// change `a_non_resident_server_is_closed_after_startup_discovery` proves — counting it as
    /// "connected" says something that is false by the time the line is read. A first run with one
    /// `keep-alive` server beside one plain `lazy` one connects two and keeps one, and the status
    /// line has to say one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_startup_summary_counts_only_the_servers_that_outlive_the_pass() {
        let dir = tempfile::tempdir().unwrap();
        let keeper_marker = dir.path().join("keeper-started");
        let lazy_marker = dir.path().join("lazy-started");
        let mut keeper = fixture_server(&keeper_marker);
        if let Some(object) = keeper.as_object_mut() {
            object.insert("lifecycle".to_string(), serde_json::json!("keep-alive"));
        }
        let servers = serde_json::json!({
            "keeper": keeper,
            "transient": fixture_server(&lazy_marker),
        });

        let ui = Arc::new(ToolSetServices::default());
        let (_ext, _state) =
            start_and_settle_with_ui(dir.path(), servers, "transient", Some(&ui)).await;
        // Both children ran — the lazy one WAS connected, which is what makes the count a choice.
        assert!(keeper_marker.exists() && lazy_marker.exists());

        // §13 runs just after the publication `start_and_settle` waits on, so poll for its notice.
        let summary = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(line) = ui
                    .notices()
                    .into_iter()
                    .find(|notice| notice.contains("servers connected"))
                {
                    return line;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the startup summary must be emitted");

        assert!(
            summary.starts_with("MCP: 1 servers connected ("),
            "only the resident server outlives the pass, so only it is counted: {summary:?}"
        );
    }

    /// MCP-596/MCP-598 — "Startup tries a config once; a server that failed is tried again on first
    /// use." A `discoveryFailed` marker whose `configHash` still matches puts the server in
    /// `failedDiscovery`, not in `needsDiscovery`, so the startup pass does not spawn it at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_discovery_failed_marker_is_not_retried_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let flaky_marker = dir.path().join("flaky-started");
        let other_marker = dir.path().join("other-started");
        let servers = serde_json::json!({
            "flaky": fixture_server(&flaky_marker),
            "other": fixture_server(&other_marker),
        });
        let config: McpConfig =
            serde_json::from_value(serde_json::json!({ "mcpServers": servers.clone() })).unwrap();
        let mut seed = crate::dirs::MetadataCache::default();
        seed.servers.insert(
            "flaky".to_string(),
            crate::dirs::ServerCacheEntry {
                config_hash: crate::registration::default_server_hasher(
                    config
                        .mcp_servers
                        .get("flaky")
                        .expect("the config names it"),
                )
                .expect("no url, so the hash cannot throw"),
                discovery_failed: Some(true),
                cached_at: crate::dirs::now_ms(),
                ..crate::dirs::ServerCacheEntry::default()
            },
        );
        let cache_path = dir.path().join("mcp-cache.json");
        crate::dirs::save_metadata_cache(&cache_path, &seed).unwrap();

        // `other` carries the pass: once its catalogue is published the pass has run.
        let (_ext, _state) = start_and_settle(dir.path(), servers, "other").await;
        assert!(other_marker.exists());
        assert!(
            !flaky_marker.exists(),
            "a config that already failed discovery is not retried at startup"
        );
        let cache = crate::dirs::load_metadata_cache(&cache_path).expect("the pass flushed");
        assert_eq!(
            cache
                .servers
                .get("flaky")
                .and_then(|entry| entry.discovery_failed),
            Some(true),
            "and its marker survives the merged write untouched"
        );
    }

    /// MCP-598 — the same "startup tries a config once" property, held where it can actually be
    /// LOST. §11 skips a `failed_discovery` server for free, because such a server is not in
    /// `needs_discovery` and a `lazy` server is not prewarmed. §14's direct-tools bootstrap is the
    /// path that reaches it anyway: a `discoveryFailed` entry is not a *valid* entry
    /// ([`crate::registration::is_server_cache_valid`] rejects `discoveryFailed == Some(true)`), so
    /// the server is "missing" from the direct-tool surface and the bootstrap connects it — on
    /// every startup, for ever, which is the opposite of once per config.
    ///
    /// `missingCacheServers.filter(name => !failedDiscovery.has(name) && !results.some(r => r.name
    /// === name))` (`init.ts:484`, `149fdf1` #788 v5.0.0). `other` is the control: it is `missing`
    /// too, and it must stay out of the bootstrap for the OTHER conjunct's reason — §11 already
    /// attempted it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_discovery_failed_marker_is_not_retried_by_the_direct_tools_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let flaky_marker = dir.path().join("flaky-started");
        let other_marker = dir.path().join("other-started");
        // `directTools` is what puts both servers into `missingConfiguredDirectToolServers`, and
        // so into §14's reach. Without it §14's whole block is skipped and the marker is never
        // tested against the bootstrap at all.
        let mut flaky = fixture_server(&flaky_marker);
        let mut other = fixture_server(&other_marker);
        for server in [&mut flaky, &mut other] {
            if let Some(object) = server.as_object_mut() {
                object.insert("directTools".to_string(), serde_json::json!(true));
            }
        }
        let servers = serde_json::json!({ "flaky": flaky, "other": other });
        let config: McpConfig =
            serde_json::from_value(serde_json::json!({ "mcpServers": servers.clone() })).unwrap();
        let mut seed = crate::dirs::MetadataCache::default();
        seed.servers.insert(
            "flaky".to_string(),
            crate::dirs::ServerCacheEntry {
                config_hash: crate::registration::default_server_hasher(
                    config
                        .mcp_servers
                        .get("flaky")
                        .expect("the config names it"),
                )
                .expect("no url, so the hash cannot throw"),
                discovery_failed: Some(true),
                cached_at: crate::dirs::now_ms(),
                ..crate::dirs::ServerCacheEntry::default()
            },
        );
        let cache_path = dir.path().join("mcp-cache.json");
        crate::dirs::save_metadata_cache(&cache_path, &seed).unwrap();

        // `other` carries the pass through §11; §14 runs after §12's flush, so by the time
        // `other`'s catalogue is published the bootstrap filter has been evaluated.
        let (_ext, _state) = start_and_settle(dir.path(), servers, "other").await;
        assert!(other_marker.exists());
        // Give §14 room to have spawned it, so this is an absence and not a race.
        tokio::time::sleep(std::time::Duration::from_millis(750)).await;
        assert!(
            !flaky_marker.exists(),
            "a config that already failed discovery must not be retried by the direct-tools \
             bootstrap either — `!failedDiscovery.has(name)`"
        );
        let cache = crate::dirs::load_metadata_cache(&cache_path).expect("the pass flushed");
        assert_eq!(
            cache
                .servers
                .get("flaky")
                .and_then(|entry| entry.discovery_failed),
            Some(true),
            "and the marker survives, so the next startup skips it once again"
        );
    }

    /// The triple staleness check (`index.ts:305`), one clause at a time. Every clause must SHUT
    /// THE NEW STATE DOWN rather than commit it — a leaked state keeps a live server manager, its
    /// children and its lifecycle timers running with nothing able to reach them.
    #[tokio::test]
    async fn a_stale_build_is_shut_down_instead_of_committed() {
        let ext = extension().into_arc();

        // Clause 2 — a newer generation started while the build ran.
        let owner = Arc::new(McpRuntimeOwner::new());
        let state = input_state(Arc::clone(&owner));
        let task = settled_task(&state);
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&task));
        McpExtension::commit_initialization(
            Arc::clone(&ext),
            Arc::clone(&state),
            &owner,
            &event_ctx(),
            ext.generation() + 1,
            &task,
            STALE_SESSION_START_STATE_REASON,
        )
        .await;
        assert!(ext.state().is_none() && ext.proxy_ctx().is_none());
        assert!(
            !owner.is_active(),
            "the orphaned runtime is torn down, not leaked"
        );

        // Clause 3 — a second build inside the SAME generation superseded the memo. This is the
        // clause an `Arc::ptr_eq` exists for: the two `Shared`s have equal *values* and different
        // identities, and without the check both commits would land.
        let owner = Arc::new(McpRuntimeOwner::new());
        let state = input_state(Arc::clone(&owner));
        let mine = settled_task(&state);
        let theirs = settled_task(&state);
        assert!(!Arc::ptr_eq(&mine, &theirs));
        *ext.init_task.lock().unwrap() = Some(theirs);
        McpExtension::commit_initialization(
            Arc::clone(&ext),
            Arc::clone(&state),
            &owner,
            &event_ctx(),
            ext.generation(),
            &mine,
            STALE_SESSION_START_STATE_REASON,
        )
        .await;
        assert!(
            ext.state().is_none(),
            "the superseded build must not commit"
        );

        // Clause 1 — the owner was stopped while the build ran.
        let owner = Arc::new(McpRuntimeOwner::new());
        let state = input_state(Arc::clone(&owner));
        let task = settled_task(&state);
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&task));
        owner.begin_stop(Some("session replaced")).await.unwrap();
        McpExtension::commit_initialization(
            Arc::clone(&ext),
            state,
            &owner,
            &event_ctx(),
            ext.generation(),
            &task,
            STALE_SESSION_START_STATE_REASON,
        )
        .await;
        assert!(ext.state().is_none() && ext.proxy_ctx().is_none());

        // And the live case commits, so the three assertions above are about staleness rather than
        // about the tail never working.
        let owner = Arc::new(McpRuntimeOwner::new());
        let state = input_state(Arc::clone(&owner));
        let task = settled_task(&state);
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&task));
        McpExtension::commit_initialization(
            Arc::clone(&ext),
            Arc::clone(&state),
            &owner,
            &event_ctx(),
            ext.generation(),
            &task,
            STALE_SESSION_START_STATE_REASON,
        )
        .await;
        assert!(ext.state().is_some() && ext.proxy_ctx().is_some());
        assert!(state.on_tool_metadata_updated.lock().unwrap().is_some());
    }

    /// A build that rejects must report once and tear its own generation down — but must NOT tear
    /// down a *live* prior state, because a session that already has a runtime is still usable.
    #[tokio::test]
    async fn a_rejected_build_tears_down_only_its_own_generation() {
        let ext = extension().into_arc();
        let error = Arc::new(McpError::other("no"));

        // With a live state, `if (state) return;` — the owner survives.
        let owner = Arc::new(McpRuntimeOwner::new());
        let state = input_state(Arc::clone(&owner));
        let oauth = crate::oauth::create_oauth_runtime(None);
        let task = settled_task(&state);
        *ext.state.lock().unwrap() = Some(Arc::clone(&state));
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&task));
        ext.fail_initialization(&error, &owner, &oauth, ext.generation(), &task)
            .await;
        assert!(
            owner.is_active(),
            "a replacement build's failure must not kill the live session"
        );
        assert!(ext.init_task().is_none(), "`initPromise = null` still runs");

        // With no state, the generation is stopped and its OAuth runtime shut down.
        *ext.state.lock().unwrap() = None;
        let task = settled_task(&state);
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&task));
        ext.fail_initialization(&error, &owner, &oauth, ext.generation(), &task)
            .await;
        assert!(!owner.is_active());

        // A superseded generation reports nothing and touches nothing.
        let owner = Arc::new(McpRuntimeOwner::new());
        let task = settled_task(&state);
        *ext.init_task.lock().unwrap() = Some(Arc::clone(&task));
        ext.fail_initialization(&error, &owner, &oauth, ext.generation() + 1, &task)
            .await;
        assert!(owner.is_active());
        assert!(
            ext.init_task().is_some(),
            "a stale failure must not clear the live memo"
        );
    }

    /// `ContextSnapshot`'s `cwd` is the extension's own, never the ctx's: the servers' working
    /// directory and the directory their config and metadata cache are read from must be one value.
    #[test]
    fn the_context_snapshot_takes_its_cwd_from_the_dirs_not_the_ctx() {
        let ext = extension();
        let snapshot = ext.context_snapshot(&HostCtx::event(
            cyrup_ext::native::ExtMode::Print,
            false,
            PathBuf::from("/somewhere/else"),
        ));
        assert_eq!(snapshot.cwd, PathBuf::from("/w"));
        assert_eq!(snapshot.mode, "print");
        assert!(!snapshot.has_ui && !snapshot.is_tui_mode());
        assert!(
            snapshot.initial_signal.is_none(),
            "`on_event` carries no cancellation token; there is no producer to read one from"
        );

        let tui = ext.context_snapshot(&event_ctx());
        assert!(
            tui.has_ui && tui.is_tui_mode(),
            "URL elicitation is gated on exactly this"
        );
    }

    // ---------------------------------------------------------------------------------------
    // MCP-334 — `/mcp-auth`
    // ---------------------------------------------------------------------------------------

    fn command_ctx(has_ui: bool) -> HostCtx {
        HostCtx::command(cyrup_ext::native::ExtMode::Tui, has_ui, PathBuf::from("/w"))
    }

    /// An `McpState` carrying `config` and, optionally, a fenced services handle — the two things
    /// every `authenticateServer` guard reads.
    fn auth_state(config: McpConfig, ui: bool) -> Arc<McpState> {
        use futures::FutureExt;

        let owner = Arc::new(McpRuntimeOwner::new());
        let manager = Arc::new(crate::state::McpServerManager::default());
        let lifecycle = Arc::new(crate::lifecycle::McpLifecycleManager::new(
            Arc::clone(&manager),
            Arc::new(|_| false),
        ));
        let services = ui.then(|| {
            Arc::new(crate::owner::OwnedServices::new(
                Arc::new(ToolSetServices::default()) as Arc<dyn cyrup_ext::host::HostServices>,
                Arc::clone(&owner),
            ))
        });
        Arc::new(McpState::new(crate::state::McpStateParts {
            owner,
            manager,
            lifecycle,
            config,
            programmatic_config: None,
            oauth_runtime: crate::oauth::create_oauth_runtime(None),
            auth_storage_options: crate::credentials::AuthStorageOptions::default(),
            ui: services,
            open_browser: Arc::new(|_| async { Ok(()) }.boxed()),
            send_message: Arc::new(|_| {}),
            blocked_project_servers: IndexMap::new(),
        }))
    }

    fn config_with(servers: &[(&str, crate::config::ServerEntry)]) -> McpConfig {
        let mut config = McpConfig::default();
        for (name, entry) in servers {
            config
                .mcp_servers
                .insert((*name).to_string(), entry.clone());
        }
        config
    }

    /// The refusal a [`Picked`] carries, with the other arm folded into a *distinguishable* failure
    /// rather than a `panic!` — this crate denies `clippy::panic` in test code too, and an
    /// assertion that names the arm it got is more diagnostic than an unwind anyway.
    fn refusal(picked: Picked) -> AuthCommandOutcome {
        match picked {
            Picked::Refused(outcome) => outcome,
            Picked::Handled => AuthCommandOutcome::failed(
                "expected a refusal, but the panel ran".to_string(),
                cyrup_ext::NotifyKind::Error,
            ),
        }
    }

    fn oauth_http(url: &str) -> crate::config::ServerEntry {
        crate::config::ServerEntry {
            url: Some(url.to_string()),
            auth: Some(crate::config::AuthMode::Named(
                crate::config::AuthKind::Oauth,
            )),
            ..Default::default()
        }
    }

    /// Overriding [`NativeExtension::execute_command`] must not change what an unowned name answers.
    /// `/mcp` and `/mcp-auth` are both owned now; the prompt commands still belong to MCP-039, and a
    /// silent `Ok(None)` for one would turn "not ported" into "ran and said nothing".
    ///
    /// The name here is deliberately one this extension never registers — the point is the
    /// *fallback*, not any particular command, and pinning it against an owned name would only
    /// re-assert the routing the two arms above already prove.
    #[tokio::test]
    async fn an_unowned_command_still_reports_that_there_is_no_handler() {
        let ext = extension();
        let error = ext
            .execute_command("mcp-not-a-command", "", &command_ctx(true))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            ExtError::Component(
                "native extension has no handler for command `mcp-not-a-command`".to_string()
            )
            .to_string()
        );
    }

    /// `/mcp` is routed now, and its no-UI path is silent by construction: `showStatus` returns
    /// early when `!hasUI`, so the default arm has nothing to notify and nothing to return.
    #[tokio::test]
    async fn mcp_routes_on_the_base_name_and_answers_through_notifications() {
        let ext = extension();
        // No state and no init task: the prologue notifies "MCP not initialized" and returns.
        // What matters here is that it is no longer an `ExtError` — the command is owned.
        let answer = ext
            .execute_command("mcp", "status", &command_ctx(false))
            .await
            .expect("`/mcp` is routed, not rejected");
        assert_eq!(
            answer, None,
            "`/mcp` speaks through notifications, never the return channel"
        );
    }

    /// SEAM-048 for `/mcp`, the same disambiguation `/mcp-auth` is pinned for below: a second
    /// extension registering `mcp` pushes this one to `mcp:2`, and the base-name split is what keeps
    /// the adapter able to service its own command.
    #[tokio::test]
    async fn mcp_routes_on_the_disambiguated_name_too() {
        let ext = extension();
        let answer = ext
            .execute_command("mcp:2", "status", &command_ctx(false))
            .await
            .expect("the base name is what routes");
        assert_eq!(answer, None);
    }

    /// SEAM-048's disambiguated form — a second extension registering `mcp-auth` pushes this one's
    /// registration to `mcp-auth:2`, and `execute_native_command` dispatches with the REGISTERED
    /// name. Matching the constant exactly would leave the adapter unable to service its own
    /// command, and the failure would only appear on a machine with a colliding extension.
    ///
    /// The assertion doubles as the no-UI return-channel pin: with no renderer the message rides
    /// `Ok(Some(...))` rather than being dropped the way upstream drops it.
    #[tokio::test]
    async fn mcp_auth_routes_on_the_base_name_and_answers_on_the_return_channel() {
        let ext = extension();
        let answer = ext
            .execute_command("mcp-auth:2", "linear", &command_ctx(false))
            .await
            .unwrap();
        assert_eq!(answer, Some("MCP not initialized".to_string()));
    }

    /// `if (!serverName && !commandCtx.hasUI) return;` (`index.ts:636`) — a bare `/mcp-auth` in a
    /// session with no renderer has no server to act on and no way to ask for one.
    /// A headless `/mcp-auth` with no argument returns `Ok(None)` **and notifies nothing**.
    ///
    /// The second half is asserted rather than inferred, and that is the point of this test. A
    /// `!has_ui` guard was once added inside `pick_oauth_server` on the belief that this path was
    /// emitting a notice upstream swallows; it was unreachable, because `command_services` answers
    /// `None` when `!has_ui` and the caller bails before the pick. Reasoning about reachability is
    /// what got that wrong, so the silence is pinned here — at the layer that actually decides it —
    /// through a services double that records every `notify`.
    #[tokio::test]
    async fn a_bare_mcp_auth_without_a_renderer_says_nothing() {
        let ext = extension();
        let services = Arc::new(ToolSetServices::default());
        bind_services(&ext, &services);

        assert_eq!(
            ext.execute_command("mcp-auth", "   ", &command_ctx(false))
                .await
                .unwrap(),
            None,
            "the return channel stays empty"
        );
        assert!(
            services.notices().is_empty(),
            "and nothing reaches the user: {:?}",
            services.notices()
        );
    }

    /// `commands.ts:254` — the authorization-code grant needs a browser and a human.
    #[tokio::test]
    async fn authenticate_server_refuses_without_an_interactive_session() {
        let ext = extension();
        let state = auth_state(config_with(&[("s", oauth_http("https://s/mcp"))]), false);
        let outcome = ext
            .authenticate_server(&state, "s", &command_ctx(false))
            .await;
        assert!(!outcome.ok);
        assert_eq!(outcome.message, AUTH_REQUIRES_INTERACTIVE);
    }

    /// The three configuration refusals, byte-exact and at upstream's own levels
    /// (`commands.ts:257-276`). The levels are the reason [`AuthCommandOutcome`] carries one: a
    /// disabled server is a `warning` and a missing one an `error`, and flattening them would
    /// either shout about a routine toggle or whisper a real fault.
    #[tokio::test]
    async fn authenticate_server_reproduces_upstreams_three_configuration_refusals() {
        let ext = extension();
        let disabled = crate::config::ServerEntry {
            disabled: Some(true),
            ..oauth_http("https://d/mcp")
        };
        let stdio = crate::config::ServerEntry {
            command: Some("echo".to_string()),
            ..Default::default()
        };
        let state = auth_state(
            config_with(&[("disabled", disabled), ("stdio", stdio)]),
            true,
        );
        let ctx = command_ctx(true);

        let missing = ext.authenticate_server(&state, "gone", &ctx).await;
        assert!(!missing.ok);
        assert_eq!(missing.message, "Server \"gone\" not found in config");
        assert_eq!(missing.kind, cyrup_ext::NotifyKind::Error);

        let off = ext.authenticate_server(&state, "disabled", &ctx).await;
        assert!(!off.ok);
        assert_eq!(
            off.message,
            "Server \"disabled\" is disabled. Run /mcp enable disabled, then /reload."
        );
        assert_eq!(off.kind, cyrup_ext::NotifyKind::Warning);

        let not_oauth = ext.authenticate_server(&state, "stdio", &ctx).await;
        assert!(!not_oauth.ok);
        assert_eq!(
            not_oauth.message,
            "Server \"stdio\" does not use OAuth authentication.\nSet \"auth\": \"oauth\" or omit auth for auto-detection."
        );
        assert_eq!(not_oauth.kind, cyrup_ext::NotifyKind::Error);
    }

    /// `resolveServerUrl` is INSIDE upstream's `try` (`commands.ts:279`), so a URL naming a variable
    /// the environment does not define reports as `Failed to authenticate …` rather than as the
    /// no-URL message — and it must never reach the network to find that out.
    #[tokio::test]
    async fn an_unresolvable_url_fails_before_any_network_work() {
        let ext = extension();
        let state = auth_state(
            config_with(&[(
                "s",
                oauth_http("https://${CYRUP_MCP_A_VARIABLE_NOTHING_DEFINES}/mcp"),
            )]),
            true,
        );
        let outcome = ext
            .authenticate_server(&state, "s", &command_ctx(true))
            .await;
        assert!(!outcome.ok);
        assert!(
            outcome
                .message
                .starts_with("Failed to authenticate \"s\": "),
            "{}",
            outcome.message
        );
        assert!(
            outcome
                .message
                .contains("CYRUP_MCP_A_VARIABLE_NOTHING_DEFINES")
        );
    }

    /// The bare form's three early returns (`commands.ts:611-628`, `index.ts:659`).
    #[tokio::test]
    async fn the_bare_form_refuses_a_programmatic_config_and_an_empty_candidate_set() {
        let programmatic = McpExtension::with_config(
            McpDirs::new(PathBuf::from("/nonexistent/agent"), PathBuf::from("/w")),
            Some(McpConfig::default()),
        );
        let state = auth_state(config_with(&[("s", oauth_http("https://s/mcp"))]), true);
        let ctx = command_ctx(true);
        // A real handle for the first two cases, so their refusals are shown to precede the
        // handle check rather than depending on it.
        let services: Arc<dyn cyrup_ext::host::HostServices> = Arc::new(ToolSetServices::default());
        let outcome = refusal(
            programmatic
                .pick_oauth_server(&state, &ctx, Some(&services))
                .await,
        );
        assert_eq!(outcome.message, PROGRAMMATIC_CONFIG_AUTH_HINT);
        assert_eq!(outcome.kind, cyrup_ext::NotifyKind::Info);

        // A disabled OAuth server and an enabled non-OAuth one are both invisible to the picker.
        let ext = extension();
        let hidden = config_with(&[
            (
                "off",
                crate::config::ServerEntry {
                    disabled: Some(true),
                    ..oauth_http("https://off/mcp")
                },
            ),
            (
                "stdio",
                crate::config::ServerEntry {
                    command: Some("echo".to_string()),
                    ..Default::default()
                },
            ),
        ]);
        let outcome = refusal(
            ext.pick_oauth_server(&auth_state(hidden, true), &ctx, Some(&services))
                .await,
        );
        assert_eq!(outcome.message, NO_OAUTH_CAPABLE_SERVERS);
        assert_eq!(outcome.kind, cyrup_ext::NotifyKind::Warning);

        // With candidates but no fenced handle to open the panel through, the refusal names the
        // form that needs no overlay.
        let outcome = refusal(
            ext.pick_oauth_server(
                &auth_state(config_with(&[("s", oauth_http("https://s/mcp"))]), false),
                &ctx,
                None,
            )
            .await,
        );
        assert_eq!(
            outcome.message,
            crate::ui::auth_panel_unavailable_message("tui")
        );
    }

    /// The notice a user actually sees is the whole reason `on_authorization_url` is installed: the
    /// flow's own fallback is `tracing::info!`, which in a TUI is invisible.
    #[test]
    fn the_authorization_url_notice_carries_the_url_and_the_manual_route() {
        let notice = authorization_url_notice(
            "linear",
            "https://auth.example.com/authorize?state=abc&code_challenge=xyz",
        );
        assert!(notice.starts_with("Open this URL to authenticate linear:\n\n"));
        assert!(notice.contains("https://auth.example.com/authorize?state=abc&code_challenge=xyz"));
        assert!(
            notice.contains("mcp({ action: \"auth-complete\", server: \"linear\""),
            "the remote fallback must name the route that is actually wired: {notice}"
        );
    }

    /// Both interpolated strings reach a terminal and both are built from a remote server's bytes,
    /// so both are sanitized — an OSC-8 payload in an error body must not repaint the screen.
    #[test]
    fn remote_text_is_sanitized_before_it_reaches_the_terminal() {
        let hostile = "https://as/authorize\u{1b}]8;;https://evil.invalid\u{7}";
        let notice = authorization_url_notice("s", hostile);

        // The security property, unchanged: an OSC-8 sequence injected by the authorization server
        // must not survive into the terminal. `terminal_hyperlink` sanitizes both halves BEFORE
        // building its own escape, so the smuggled target is stripped rather than re-emitted.
        assert!(!notice.contains("evil.invalid"), "{notice}");
        assert!(
            !notice.contains('\u{7}'),
            "the injected BEL is stripped: {notice}"
        );

        // What DID change (MCP-390): the notice now carries exactly ONE OSC-8 hyperlink of its own,
        // wrapping the sanitized URL — upstream's `terminalHyperlink(url, url)`. The blanket
        // "contains no ESC" assertion this test used to make is incompatible with emitting a link
        // at all, so it is replaced by the two properties that actually matter: no injected link
        // survives, and the only escape present is the one we built.
        assert_eq!(
            notice.matches("\u{1b}]8;;").count(),
            2,
            "an OSC-8 link is an opener and a closer, and nothing else: {notice}"
        );
        assert!(notice.contains("https://as/authorize"), "{notice}");

        let failure = failed_to_authenticate("s", "boom\u{1b}[31m\u{7}");
        assert_eq!(failure, "Failed to authenticate \"s\": boom");
    }

    /// `execute_connect`'s failure arms all carry `details.message`; the reconnect report reads it
    /// from there rather than re-parsing the rendered text block.
    #[test]
    fn a_connect_failure_message_is_read_from_the_details_map() {
        let mut result = cyrup_core::ToolResult::default();
        assert_eq!(connect_failure_message(&result), None);
        result.details =
            Some(serde_json::json!({"mode": "connect", "message": "no route to host"}));
        assert_eq!(
            connect_failure_message(&result),
            Some("no route to host".to_string())
        );
    }

    /// [`AuthCommandOutcome::silent`]'s contract, on both output channels: an aborted `/mcp-auth`
    /// prints nothing at all rather than an empty notification row.
    #[test]
    fn a_silent_outcome_prints_on_neither_channel() {
        let silent = AuthCommandOutcome::silent();
        assert!(!silent.ok);
        assert_eq!(surface(None, silent.message, silent.kind).unwrap(), None);
        assert_eq!(join_lines("", ""), "");
        assert_eq!(join_lines("first", ""), "first");
        assert_eq!(join_lines("", "second"), "second");
        assert_eq!(join_lines("first", "second"), "first\nsecond");
    }

    fn input_state(owner: Arc<McpRuntimeOwner>) -> Arc<McpState> {
        let manager = Arc::new(crate::state::McpServerManager::default());
        let lifecycle = Arc::new(crate::lifecycle::McpLifecycleManager::new(
            Arc::clone(&manager),
            Arc::new(|_| false),
        ));
        state_over(owner, manager, lifecycle)
    }

    /// A state over `manager` and `lifecycle`, everything else defaulted.
    fn state_over(
        owner: Arc<McpRuntimeOwner>,
        manager: Arc<crate::state::McpServerManager>,
        lifecycle: Arc<crate::lifecycle::McpLifecycleManager>,
    ) -> Arc<McpState> {
        use futures::FutureExt;

        Arc::new(McpState::new(crate::state::McpStateParts {
            owner,
            manager,
            lifecycle,
            config: McpConfig::default(),
            programmatic_config: None,
            oauth_runtime: crate::oauth::create_oauth_runtime(None),
            auth_storage_options: crate::credentials::AuthStorageOptions::default(),
            ui: None,
            open_browser: Arc::new(|_| async { Ok(()) }.boxed()),
            send_message: Arc::new(|_| {}),
            blocked_project_servers: IndexMap::new(),
        }))
    }

    /// A host whose flag store holds `--mcp-config`, the way `apply_extension_flag_values` leaves it
    /// after the CLI set the flag.
    struct FlagServices(Option<serde_json::Value>);

    impl cyrup_ext::host::HostServices for FlagServices {
        fn flag_value(&self, name: &str) -> Option<serde_json::Value> {
            assert_eq!(name, crate::registration::MCP_CONFIG_FLAG);
            self.0.clone()
        }
    }

    /// EXT-093: once the host has applied the CLI overrides, the config the extension reads is the
    /// one `--mcp-config` names — read through `HostServices::flag_value` (pi's `pi.getFlag`,
    /// `init.ts:122`), not argv, which this test process does not carry.
    #[test]
    fn the_mcp_config_flag_is_read_from_the_host_flag_store() {
        let dir = tempfile::tempdir().unwrap();
        let chosen = dir.path().join("chosen.json");
        std::fs::write(&chosen, r#"{"mcpServers":{"flagged":{"command":"x"}}}"#).unwrap();
        let ext = McpExtension::new(McpDirs::new(
            dir.path().join("agent"),
            dir.path().to_path_buf(),
        ))
        .with_home(dir.path().to_path_buf());
        let value = serde_json::Value::String(chosen.to_string_lossy().into_owned());
        ext.set_host_services(Arc::new(FlagServices(Some(value))));

        assert_eq!(ext.config_flag_path().as_deref(), Some(chosen.as_path()));
        let config = ext.config_context().load().config;
        assert!(
            config.mcp_servers.contains_key("flagged"),
            "{:?}",
            config.mcp_servers.keys().collect::<Vec<_>>()
        );
    }

    /// With the flag unset the host store answers `None` and the argv fallback (empty here) applies.
    #[test]
    fn an_unset_mcp_config_flag_is_no_explicit_path() {
        let ext = extension();
        ext.set_host_services(Arc::new(FlagServices(None)));

        assert_eq!(ext.config_flag_path(), None);
    }

    // --- MCP-604: search-mode tools ----------------------------------------------------------

    /// A world on disk: `mcp.json` with one server `srv` whose `directTools` is `direct_tools`, and
    /// an `mcp-cache.json` holding two tools for it (valid for that definition).
    fn search_world(dir: &Path, direct_tools: Option<serde_json::Value>) -> McpDirs {
        let mut definition = serde_json::json!({ "command": "x" });
        if let (Some(value), Some(map)) = (&direct_tools, definition.as_object_mut()) {
            map.insert("directTools".to_string(), value.clone());
        }
        std::fs::write(
            dir.join("mcp.json"),
            serde_json::json!({ "mcpServers": { "srv": definition } }).to_string(),
        )
        .unwrap();
        let hash = crate::registration::default_server_hasher(&crate::config::ServerEntry {
            command: Some("x".to_string()),
            ..crate::config::ServerEntry::default()
        })
        .unwrap();
        std::fs::write(
            dir.join("mcp-cache.json"),
            serde_json::json!({
                "version": crate::registration::METADATA_CACHE_VERSION,
                "servers": { "srv": {
                    "configHash": hash,
                    "cachedAt": 4_102_444_800_000_u64,
                    "tools": [{ "name": "one" }, { "name": "two" }],
                    "resources": []
                } }
            })
            .to_string(),
        )
        .unwrap();
        McpDirs::new(dir.to_path_buf(), dir.to_path_buf())
    }

    /// `activateSearchMatches` (`index.ts:539-557`): a match loads when it is a search-mode tool
    /// this extension registered for THAT server and is not active yet; nothing is deactivated; a
    /// second identical match reports nothing and writes nothing.
    #[tokio::test]
    async fn a_search_match_is_loaded_once_and_only_for_the_server_that_owns_it() {
        let dir = tempfile::tempdir().unwrap();
        let ext = McpExtension::new(search_world(dir.path(), Some(serde_json::json!("search"))));
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let services = ToolSetServices::with_active(&["read", "srv_two"]);
        bind_services(&ext, &services);

        let ask = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(server, tool)| ((*server).to_string(), (*tool).to_string()))
                .collect();
            ext.activate_search_matches(&pairs)
        };
        // Another server's claim on a name this extension registered for `srv` is not a match.
        assert!(ask(&[("other", "srv_one")]).is_empty());
        assert!(
            services.writes().is_empty(),
            "a foreign claim writes nothing"
        );

        let added = ask(&[
            ("srv", "srv_one"),  // owned, not active: loaded
            ("srv", "srv_two"),  // owned but already active: not reported
            ("srv", "srv_nope"), // not a tool of this extension
            ("srv", "srv_one"),  // repeated in the same call: once
        ]);
        assert_eq!(added, vec!["srv_one".to_string()]);
        assert_eq!(
            services.writes(),
            vec![vec![
                "read".to_string(),
                "srv_two".to_string(),
                "srv_one".to_string()
            ]],
            "additive: what was active stays, in order"
        );

        assert!(ask(&[("srv", "srv_one")]).is_empty());
        assert_eq!(services.writes().len(), 1, "no second write");
    }

    /// No host registry (`getActiveToolsIfReady()` undefined) loads nothing and writes nothing.
    #[tokio::test]
    async fn without_a_tool_registry_a_search_match_loads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ext = McpExtension::new(search_world(dir.path(), Some(serde_json::json!("search"))));
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let pairs = vec![("srv".to_string(), "srv_one".to_string())];
        assert!(
            ext.activate_search_matches(&pairs).is_empty(),
            "no host services"
        );
        let services = Arc::new(ToolSetServices::default());
        bind_services(&ext, &services);
        assert!(
            ext.activate_search_matches(&pairs).is_empty(),
            "no active list"
        );
        assert!(services.writes().is_empty());
    }

    /// `index.ts:641-648`: a tool that was eager and is now search-mode stays active across its
    /// re-registration, so the pass switches it off once. A tool that was search-mode already is
    /// left alone.
    #[tokio::test]
    async fn a_tool_that_turns_search_mode_is_switched_off_across_the_resync() {
        let dir = tempfile::tempdir().unwrap();
        let ext = McpExtension::new(search_world(dir.path(), Some(serde_json::json!(true))));
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let registrar = Arc::new(RecordingRegistrar::default());
        ext.set_late_registrar(Arc::clone(&registrar) as Arc<dyn cyrup_ext::LateRegistrar>);
        let services = ToolSetServices::with_active(&["read", "srv_one", "srv_two"]);
        bind_services(&ext, &services);

        // The user flips the server to search mode.
        search_world(dir.path(), Some(serde_json::json!("search")));
        assert!(ext.sync_tool_surface());

        let exposures: Vec<(String, cyrup_core::ToolExposure)> = registrar
            .kept
            .lock()
            .unwrap()
            .iter()
            .filter(|tool| tool.name() != crate::registration::PROXY_TOOL_NAME)
            .map(|tool| (tool.name().to_string(), tool.exposure()))
            .collect();
        assert_eq!(
            exposures,
            vec![
                ("srv_one".to_string(), cyrup_core::ToolExposure::Deferred),
                ("srv_two".to_string(), cyrup_core::ToolExposure::Deferred),
            ],
            "re-registered at the new exposure"
        );
        assert_eq!(
            services.writes(),
            vec![vec!["read".to_string()]],
            "both were active as eager tools and are now held back"
        );

        // A further pass with the mode unchanged writes nothing.
        let before = services.writes().len();
        ext.sync_tool_surface();
        assert_eq!(services.writes().len(), before);
    }

    /// `deactivateTools` (`index.ts:586-592`): the host cannot unregister a tool, and a `deferred`
    /// one stays callable from codemode while inactive, so a search-mode tool that went away is
    /// registered again as `hidden` (and leaves the active set if a search had loaded it).
    #[tokio::test]
    async fn a_search_mode_tool_that_went_away_is_registered_again_as_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let ext = McpExtension::new(search_world(dir.path(), Some(serde_json::json!("search"))));
        let mut api = InitApi::new();
        ext.init(&mut api).await.unwrap();
        let registrar = Arc::new(RecordingRegistrar::default());
        ext.set_late_registrar(Arc::clone(&registrar) as Arc<dyn cyrup_ext::LateRegistrar>);
        let services = ToolSetServices::with_active(&["read", "srv_one"]);
        bind_services(&ext, &services);

        // The server is removed from the config.
        std::fs::write(dir.path().join("mcp.json"), "{\"mcpServers\":{}}").unwrap();
        assert!(ext.sync_tool_surface());

        let hidden: Vec<(String, cyrup_core::ToolExposure)> = registrar
            .kept
            .lock()
            .unwrap()
            .iter()
            .filter(|tool| tool.name() != crate::registration::PROXY_TOOL_NAME)
            .map(|tool| (tool.name().to_string(), tool.exposure()))
            .collect();
        assert_eq!(
            hidden,
            vec![
                ("srv_one".to_string(), cyrup_core::ToolExposure::Hidden),
                ("srv_two".to_string(), cyrup_core::ToolExposure::Hidden),
            ]
        );
        assert_eq!(services.writes(), vec![vec!["read".to_string()]]);
        // And it is no longer something a search may load.
        let pairs = vec![("srv".to_string(), "srv_one".to_string())];
        assert!(ext.activate_search_matches(&pairs).is_empty());
    }
}
