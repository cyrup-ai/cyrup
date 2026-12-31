//! Host-side backing for the guest capability imports (arch-08 §3.6). A loaded WASM extension
//! calls the `ui`/`session`/`models`/`exec`/`ext-fs`/`bus`/`control`/`registration` imports; those
//! land in [`GuestState`], which records registrations/observable effects and delegates interactive
//! capabilities to a pluggable [`HostServices`] backend. The default backend denies all interactive
//! capability (no ambient authority, R-ARCH-EXT-011); the session service injects a real one.

use crate::event::{EventKind, Subscriptions};
use crate::manifest::Capabilities;
use crate::native::{CtxTier, ExtMode};
use crate::nested::ExtensionToolContext;
use crate::registry::ExtensionRegistry;
use cyrup_core::{CancelToken, ExtensionId, ToolCallId};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

// Re-exported for downstream backends (e.g. `cyrup-session-svc::LiveHostServices`), which reach
// these DTOs the same way it reaches `ExecOutput`/`DialogOptions` (`cyrup_ext::host::{..}`).
pub use crate::caps::http::{HttpRequest, HttpResponse, HttpStreamResponse};
pub use crate::caps::proc::ProcSpawnSpec;

/// What became of a message handed to [`HostServices::inject_message_ack`].
///
/// # Two variants, and why there is no third
///
/// A caller asking to inject is stating a fact ("here is a message"), not asking a question that
/// may be refused. The only thing that can genuinely go wrong is that there is nobody to state it
/// to. "The session is busy right now" is NOT a failure and never appears here: scheduling the
/// message onto a turn is the backend's own business, and a backend that returns
/// [`Self::Accepted`] only after the message is in the transcript needs no `Busy`/`Retry` variant
/// for a caller to interpret — the caller would have nothing useful to do with one that the
/// backend cannot do better itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InjectOutcome {
    /// The message is in the session: it is the input of a run the agent has accepted (so the
    /// transcript records it and the model sees it), or it was persisted durably on the no-turn
    /// path. This is the ONLY licence for the caller to destroy its own copy of the data.
    Accepted,
    /// The session could not take it — it was dropped, the host is headless, or it cannot run
    /// turns at all. Nothing was delivered and nothing was consumed: the caller keeps its copy.
    ///
    /// Named for what the CALLER must do, not for one particular cause, because every cause has
    /// the same consequence. In particular "a run is in flight right now" is NOT one of them: a
    /// backend schedules around a busy session itself rather than reporting it, since a caller
    /// could do nothing better with that fact than wait — which is the backend's own job.
    SessionUnavailable,
}

/// Bounds how many DISTINCT ids [`GuestState::aborted_signals`] can ever hold. `ui.abort-signal`
/// (the WIT `abort-signal: func(signal-id: string)`) carries no error channel and is reachable by
/// a guest at ANY trust tier (`live.rs`'s `ui::Host` impl applies no tier guard), unlike the
/// `http-client`/`proc` registries this same DoS-cap effort already bounded (`faaf191`/`907a6f8`):
/// an unbounded `Mutex<HashSet<String>>` that unconditionally `insert`s any guest-supplied string
/// lets a malicious/broken guest grow host memory without bound simply by calling `abort-signal`
/// with a fresh id in a loop. A legitimate guest only ever aborts signal ids it itself minted for
/// its OWN in-flight dialogs/tool calls (Pi `ExtensionUIDialogOptions.signal`), a count bounded by
/// how many concurrent dialogs/tool calls that guest could possibly have open — comfortably under
/// this cap. As with `MAX_OPEN_STREAMS`/`MAX_SPAWNED_PROCESSES`, the point is FINITE, not a
/// specific magic number, and there is no Pi-derived exact count to port (Pi's `AbortController`
/// objects are ordinary garbage-collected JS values with no analogous host-side registry at all).
/// Once at the cap, a NEW distinct id is silently dropped (never marked aborted) rather than
/// erroring — the WIT signature has no error channel to surface a rejection through, and a dialog
/// bound to a dropped id simply never observes a programmatic abort (degrades to "wait for the
/// human"/"wait for the real host-side timeout", never a host crash or unbounded growth). An id
/// already tracked stays tracked (this is a bound on DISTINCT ids, not a re-insert budget).
const MAX_ABORTED_SIGNALS: usize = 4096;

// EXT-054 denial messages. Each names the exact `extension.json` key that would grant the call, so
// the operator reading the refusal reads the same words they would write to fix it. Kept as
// constants because tests pin them and both the WIT `result` arms and the crate docs quote them.
/// Refusal for `exec.run` and every `proc.*` import when `capabilities.exec` is false.
pub const DENIED_EXEC: &str =
    "capability denied: `extension.json` does not declare `capabilities.exec: true`";
/// Refusal for every `http-client.*` import when `capabilities.net` is false.
pub const DENIED_NET: &str =
    "capability denied: `extension.json` does not declare `capabilities.net: true`";
/// Refusal for the `ui.*` imports when `capabilities.ui` is false.
pub const DENIED_UI: &str =
    "capability denied: `extension.json` does not declare `capabilities.ui: true`";
/// Refusal for the `models.complete` / `stream` / `stream-simple` / `poll-stream` / `close-stream`
/// imports when `capabilities.modelCalls` is false (EXT-086). The read-only `models.*` imports are
/// not behind it.
pub const DENIED_MODEL_CALLS: &str =
    "capability denied: `extension.json` does not declare `capabilities.modelCalls: true`";

/// How stale [`GuestState::last_wait_touch`] is allowed to be, at the moment
/// [`GuestState::take_dialog_extra_ticks`] runs, before the recorded wait anchor is distrusted as
/// belonging to an already-finished dialog rather than the trap that is actually firing right now.
/// A genuinely live wait chain (the blocking `ui.*`/`exec`/`proc` call that is CAUSING this exact
/// trap, or a back-to-back batch of several such calls with no intervening checkpoint) always has
/// [`GuestState::note_dialog_wait`] run within microseconds of the trap firing — wasmtime's epoch
/// checkpoint fires at the very next instrumented point once the guest resumes wasm execution, and
/// nothing but host code (which just ran `note_dialog_wait`) executes in between. Anything wider than
/// a couple of ticks' worth of pure scheduling/host-call overhead means real, untracked guest cpu
/// execution happened after the last recorded wait ended — exactly the same-dispatch stale-anchor
/// class [`GuestState::last_wait_touch`]'s doc describes. Not a Pi-derived value (Pi has no analogous
/// host-side epoch budget at all): deliberately generous relative to `epoch::DEFAULT_TICK` (5ms) to
/// absorb scheduler jitter without ever mistaking a real wait for a stale one.
/// 20 ms was not enough for that: a busy CI machine paused longer between the wait and the check,
/// and a guest denied its ticks there is trapped. Small against the real budget of 5 s.
const STALE_WAIT_TOUCH_GAP: std::time::Duration = std::time::Duration::from_millis(60);

/// Result of a capability-scoped `exec.run` (mirrors the WIT `exec-result`; 1:1 with Pi `ExecResult`,
/// exec.ts:23-28). `killed` is true when the host SIGTERM/SIGKILLed the process on a timeout/abort.
#[derive(Clone, Debug, Default)]
pub struct ExecOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub killed: bool,
}

/// UI dialog options bag (pi `ExtensionUIDialogOptions`, types.ts:95-101 @v0.83.0; EXT-072: `:89`
/// is the `AppKeybinding` re-export — the same wrong value EXT-048 already struck from the WIT):
/// a live-countdown `timeout_ms`
/// and/or a programmatic-dismiss `signal_id` for `confirm`/`input`/`select` (host gap-08-sdk #4).
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DialogOptions {
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub signal_id: Option<String>,
    /// [CYRUP-DELTA] The tool call that the dialog asks about, for a client that shows it better
    /// than as text. Only host code sets it: a guest's bag must not name a call that it does not
    /// gate, so it is not read from `opts-json`.
    #[serde(skip)]
    pub tool_call: Option<DialogToolCall>,
}

/// See [`DialogOptions::tool_call`].
#[derive(Clone, Debug, PartialEq)]
pub struct DialogToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
    /// The session whose call it is, when that is a subagent's and not the one that asks.
    pub session: Option<String>,
}

impl DialogOptions {
    /// Parse from the guest's `opts-json` (degrades to the empty bag, never panics).
    pub fn parse(opts_json: &str) -> Self {
        serde_json::from_str(opts_json).unwrap_or_default()
    }
}

/// A command-tier session/runtime mutation requested via the `control` import (arch-08 §6.3).
#[derive(Clone, Debug)]
pub enum ControlOp {
    NewSession {
        opts: Value,
    },
    Switch {
        session_id: String,
        opts: Value,
    },
    Fork {
        entry_id: String,
        opts: Value,
    },
    Navigate {
        entry_id: String,
        opts: Value,
    },
    Reload,
    /// Trigger a manual compaction (Pi `ctx.compact(options?)`, extensions/types.ts:344). Carries
    /// Pi's `CompactOptions.customInstructions` (types.ts:296-300) — the extra guidance handed to
    /// the summarizer — or `None` when the guest passed no options. Pi's `onComplete`/`onError`
    /// callbacks have no cross-boundary analog; a guest observes completion through the
    /// `session_compact` event it can already subscribe to.
    Compact {
        custom_instructions: Option<String>,
    },
    WaitIdle,
    SendMessage {
        message: Value,
        opts: Value,
    },
    SendUserMessage {
        content: String,
        opts: Value,
    },
    SetModel(Value),
    SetThinkingLevel(String),
    /// Abort the in-flight agent run (Pi `ctx.abort()`, extensions/types.ts:336 @v0.83.0, doc
    /// "Abort the current agent operation" at `:335`). Legal from EVERY tier, unlike the
    /// session-replacement ops above. EXT-073: `:339`/"Available in all contexts" is `shutdown`'s.
    Abort,
    /// Request a graceful host shutdown (Pi `ctx.shutdown()`, extensions/types.ts:340 @v0.83.0,
    /// doc "Gracefully shutdown pi and exit. Available in all contexts." at `:339`; the runner entry
    /// point is runner.ts:656-662). Legal from every tier. EXT-073: `:344` is `compact`. The
    /// host acts on it at its next settle point (Pi rpc-mode.ts:355-358).
    Shutdown,
}

/// The ONE host-owned, session-scoped lock that serializes HUMAN interactions across the companion
/// extensions (C3, reconciliation §1 / §4 step 6). It is the single point at which a prompt-to-the-
/// human is serialized: the permission gate's `ask` dialog (cyrup-permission-system `resolve_ask`) and
/// the intercom clarify's supervisor prompt (cyrup-intercom `IntercomClarifyChannel::ask`) each acquire
/// this SAME lock before surfacing anything to the human, so a permission approval and a subagent
/// clarify can never prompt the same human simultaneously. It REPLACES the two former private single-
/// slot locks — permission's `Semaphore(1)` and intercom's `AskLock` slots map — which each guarded
/// only their own companion and could therefore double-prompt when both were installed.
///
/// Owned by the live session's [`HostServices`] backend (one instance per session, `LiveHostServices`)
/// and reached by both companions — which run OUTSIDE any live `HostCtx`, so the captured backend Arc,
/// not a ctx field, is the load-bearing handle — through [`HostServices::human_interaction_lock`]. A
/// single permit models "at most one human prompt open at a time". Both current callers WAIT via
/// [`Self::acquire`] (the permission `ask` and the intercom clarify each surface after any in-flight
/// prompt finishes, never dropping a legitimate request); a reject-immediately ("busy") variant is not
/// added until a caller needs it (workspace no-dead-primitives policy).
///
/// Backed by an `Arc<Semaphore>` so the guard holds an OWNED permit (no borrow of `self`), which is
/// what lets a companion hold it across the `.await` of a blocking dialog without a self-referential
/// future.
#[derive(Debug)]
pub struct HumanInteractionLock {
    slot: Arc<Semaphore>,
}

impl Default for HumanInteractionLock {
    fn default() -> Self {
        Self::new()
    }
}

impl HumanInteractionLock {
    /// A fresh, unheld lock (one permit).
    #[must_use]
    pub fn new() -> Self {
        Self {
            slot: Arc::new(Semaphore::new(1)),
        }
    }

    /// Acquire the single human-interaction slot, WAITING until any in-flight prompt finishes. Hold
    /// the returned guard across the blocking dialog; dropping it releases the slot. The semaphore is
    /// never closed (nothing calls `Semaphore::close`), so acquisition cannot fail — the guard degrades
    /// to "unheld" in the impossible closed case rather than panicking (workspace no-panic policy).
    pub async fn acquire(&self) -> HumanInteractionGuard {
        HumanInteractionGuard {
            _permit: Arc::clone(&self.slot).acquire_owned().await.ok(),
        }
    }

    /// Whether a human prompt is open RIGHT NOW — i.e. some companion holds the single permit.
    ///
    /// A non-blocking read of the semaphore's permit count, so an observer never contends with the
    /// prompt it is observing and can never itself take the slot. This is the ONE seam a process
    /// can ask "is cyrup parked on the human?" and get an answer that covers every companion:
    /// the permission dialog (`crates/cyrup-permission-system/src/extension/prompt.rs:176`), the
    /// permission ask-forwarder (`crates/cyrup-permission-system/src/forwarding.rs:1231`), MCP's
    /// dialog owner (`crates/cyrup-mcp/src/owner.rs:659`), intercom's clarify
    /// (`crates/cyrup-intercom/src/seams.rs:369`) and flux's ask tool
    /// (`crates/cyrup-flux/src/ask_tool.rs:185`) all acquire THIS instance — the one
    /// [`HostServices::human_interaction_lock`] hands every native off the single backend Arc
    /// `load_native_with_services` clones into each of them
    /// (`crates/cyrup-session-svc/src/builder.rs:1221-1224`).
    ///
    /// Contrast [`crate::native::HumanWaitGate`], which is minted FRESH per native ctx
    /// (`HostCtx::event`, `crates/cyrup-ext/src/native.rs:170-180`; one ctx per native at
    /// `crates/cyrup-ext/src/facade.rs:541`) and is therefore only ever raised by the native that
    /// owns it. That gate answers the dispatcher's budget question ("may I forgive THIS handler's
    /// deadline?"); this lock answers the cross-extension question ("is a human being waited on at
    /// all?"). They are not interchangeable.
    #[must_use]
    pub fn is_held(&self) -> bool {
        self.slot.available_permits() == 0
    }
}

/// RAII guard for the single human-interaction slot (see [`HumanInteractionLock`]). While held, no
/// other companion can open a human prompt; on drop (including a panic unwind) the slot is released.
#[must_use = "the human-interaction slot is only held while this guard is alive"]
pub struct HumanInteractionGuard {
    _permit: Option<OwnedSemaphorePermit>,
}

// ---- provider catalog refresh (EXT-022, native flavour; EXT-M07) --------------------------------
//
// pi's `ModelRegistry.refresh({ providers, allowNetwork, signal })` hands a provider's
// `refreshModels` a `RefreshModelsContext` — `credential`, a read-only `stored` snapshot, a
// generation-checked `publish({ persist, update })`, `allowNetwork`, `force` and an always-present
// `signal` (`packages/ai/src/models.ts:74-90` @v0.99.2-17). That contract is
// `cyrup_provider::RefreshModelsContext` — the argument `Provider::refresh_models` receives
// carries all of it (PROV-111); the types below are the host's request side of it, and the session
// service implements the registry half (`cyrup-session-svc`'s `GuestProviderRegistry`).

// The publication types are `cyrup-provider`'s, because they are part of the argument
// `Provider::refresh_models` receives (`cyrup_provider::RefreshModelsContext`, PROV-111); they are
// re-exported here so the host-side paths keep working.
pub use cyrup_provider::{ModelsPersist, ModelsPublication, ModelsPublisher};

/// One refresh request, pi's `ModelsRefreshOptions` (`models.ts:92-99`).
#[derive(Clone, Debug)]
pub struct ProviderRefreshRequest {
    /// pi `providers?` — restrict the refresh to these ids; `None` refreshes every provider.
    pub providers: Option<Vec<String>>,
    /// pi `allowNetwork?`. `None` falls back to the host's model-network switch (pi
    /// `options.allowNetwork ?? this.modelNetworkEnabled`, `core/model-runtime.ts:850`), which an
    /// offline run turns off; `Some(_)` is explicit and overrides it either way.
    pub allow_network: Option<bool>,
    /// pi `force?`.
    pub force: bool,
    /// pi `signal?`.
    pub cancel: CancelToken,
}

/// The host's catalog-refresh engine, the thing [`HostServices::refresh_provider`] reaches. Held by
/// a live backend and implemented by the session's guest-provider registry.
#[async_trait::async_trait]
pub trait ProviderRefresher: Send + Sync {
    /// pi `ModelRegistry.refresh(options)` (`models.ts:546-606`): each selected provider is
    /// restored from its stored catalog, then (network allowed, credential resolved) refreshed; a
    /// per-provider failure is recorded in the result, never thrown.
    async fn refresh(&self, request: ProviderRefreshRequest)
    -> cyrup_provider::ModelsRefreshResult;
}

/// The value of a registered flag, given its registered `spec`: the CLI override the registry holds
/// for `name` (pi `runtime.flagValues`, filled by `applyExtensionFlagValues`) when there is one,
/// else the spec's `default` (pi seeds `flagValues` from `options.default`,
/// `core/extensions/loader.ts:259`). A `null` override or default is pi's `undefined`, so `None`.
///
/// The two steps `GuestState::get_flag` (a WASM guest) and `HostServices::flag_value` (a native)
/// both take; the caller decides the ownership gate (pi `extension.flags.has(name)`, `:368`) and
/// supplies the spec it found.
pub fn resolve_flag_value(
    registry: &ExtensionRegistry,
    name: &str,
    spec: &serde_json::Value,
) -> Option<serde_json::Value> {
    // `flag_values` is keyed by flag name and shared across extensions, like pi's single
    // `runtime.flagValues` map.
    if let Ok(Some(override_value)) = registry.flag_value(name) {
        return (!override_value.is_null()).then_some(override_value);
    }
    // A bare (non-object) stored value is itself the resolved value (defensive).
    let value = match spec.as_object() {
        Some(_) => spec.get("default")?,
        None => spec,
    };
    (!value.is_null()).then(|| value.clone())
}

/// The answer of a host with no model registry to refresh through: an abort is still an abort, and
/// the one provider asked about reports why nothing happened. It is not a clean result, because an
/// extension that asked for a refresh must not read "nothing failed" as "the catalog is current".
pub fn no_refresh_backend(
    provider_id: &str,
    cancel: &CancelToken,
) -> cyrup_provider::ModelsRefreshResult {
    let mut result = cyrup_provider::ModelsRefreshResult {
        aborted: cancel.is_cancelled(),
        ..Default::default()
    };
    if !result.aborted {
        result.errors.insert(
            provider_id.to_string(),
            cyrup_provider::ProviderError::ModelSource(
                "this host has no model registry to refresh through".into(),
            ),
        );
    }
    result
}

/// One standalone model completion, as [`HostServices::complete_standalone`] runs it: a system
/// prompt, ONE user message, no tools, and a token cap.
///
/// pi's `ctx.modelRegistry.complete(ctx.model, { systemPrompt, messages: [user] }, { signal,
/// cacheRetention: "none", sessionId: randomUUID(), maxTokens })` (`handover.ts:66-72` @v0.16.0).
/// The cache policy and the fresh session id are not fields because they are not the caller's to
/// choose: a standalone completion is by definition one that must not share a prompt cache or a
/// provider-side session with the conversation it summarizes, so the backend always applies both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandaloneCompletion {
    /// The system prompt.
    pub system_prompt: String,
    /// The text of the single user message.
    pub user_text: String,
    /// `maxTokens` — the cap on the completion's output.
    pub max_tokens: u32,
}

/// Why [`HostServices::complete_standalone`] ran no completion at all. A completion that ran and
/// failed is NOT one of these: provider and transport failures settle as an
/// [`cyrup_core::AssistantMessage`] with `StopReason::Error`, exactly as pi's `complete` resolves
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StandaloneCompletionRefusal {
    /// `ctx.model` is unset: the session has no model selected, or this host has no live session.
    #[error("no model is selected")]
    NoModel,
    /// The caller's [`CancelToken`] fired before the completion settled.
    #[error("the completion was cancelled")]
    Cancelled,
}

/// What [`HostServices::provider_auth`] hands a native: pi's `AuthResult`
/// (`packages/ai/src/auth/types.ts`, `{ auth: { apiKey?, baseUrl?, headers? }, env?, source? }`)
/// flattened to the three members an extension reads — `result.auth.apiKey`,
/// `result.auth.baseUrl` and `result.env` (`extensions/llama/index.ts:30-37` @v0.99.2-17). `source`
/// is pi's `AuthResult.source`, the human label of where the credential came from.
///
/// `Debug` is hand-written because `api_key` is a secret: a derived one would print it into any log
/// line that formats a result. `env` is the provider-scoped overlay, which for other providers
/// carries secrets of its own (cloud keys, tokens, URLs with credentials), so only its variable
/// NAMES are printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HostProviderAuth {
    /// pi `auth.apiKey`.
    pub api_key: Option<String>,
    /// pi `auth.baseUrl` — the request endpoint the strategy resolved, which replaces a model's own.
    pub base_url: Option<String>,
    /// pi `env` — the provider-scoped environment overlay (`{ LLAMA_BASE_URL: … }` for llama.cpp).
    pub env: BTreeMap<String, String>,
    /// pi `source` (`"stored credential"`, `"LLAMA_BASE_URL"`, …).
    pub source: Option<String>,
}

impl std::fmt::Debug for HostProviderAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostProviderAuth")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("base_url", &self.base_url)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("source", &self.source)
            .finish()
    }
}

/// Something to ask the person in one go, besides the four plain dialogs: a whole form, or to open
/// a page in their browser ([`HostServices::elicit`]).
#[derive(Clone, Debug, PartialEq)]
pub enum ElicitRequest {
    /// Fill in a form.
    Form {
        /// What the form is for.
        message: String,
        /// The fields, as the JSON Schema that MCP's `elicitation/create` defines.
        schema: Value,
    },
    /// Open a page.
    Link {
        /// Names this request to [`HostServices::elicit_finished`].
        id: String,
        /// What the page is for.
        message: String,
        /// The page.
        url: String,
    },
}

/// The answer to an [`ElicitRequest`].
#[derive(Clone, Debug, PartialEq)]
pub enum ElicitReply {
    /// The person agreed: the fields of a form by name, or an empty object for a page.
    Accept(Value),
    /// The person said no.
    Decline,
    /// The person closed the question.
    Cancel,
}

/// A subagent: an agent that a tool started in a process of its own.
#[derive(Clone, Debug)]
pub struct ChildAgent {
    /// Names it in every [`ChildAgentEvent`].
    pub id: String,
    /// The agent's name.
    pub agent: String,
    /// What it was asked to do.
    pub task: String,
    pub cwd: PathBuf,
    /// The call of the tool that started it.
    pub tool_call: String,
    /// Stops this one alone.
    pub stop: CancelToken,
}

/// What a front end that shows subagents hears about them ([`HostServices::child_agents`]).
#[derive(Clone, Debug)]
pub enum ChildAgentEvent {
    Started(ChildAgent),
    /// A line that the subagent wrote: an event of its session, as `--mode json` prints it.
    Line {
        id: String,
        line: String,
    },
    Ended {
        id: String,
        end: ChildAgentEnd,
    },
}

/// How a subagent ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChildAgentEnd {
    Done,
    /// It was stopped, alone or with the tool that started it.
    Stopped,
    /// With the reason.
    Failed(String),
}

/// Where the events of subagents go.
pub type ChildAgentSink = tokio::sync::mpsc::UnboundedSender<ChildAgentEvent>;

/// The pluggable host backend for interactive capabilities (arch-08 §3.6). Every method defaults to
/// "denied / empty" so the default host grants NO ambient authority; the session service overrides
/// the ones it wants to expose. All methods are sync (the host runs them on its own executor; the
/// guest is suspended across the call by Wasmtime's async support).
pub trait HostServices: Send + Sync {
    // --- ui (R-08-022) ---
    /// `message` is Pi's `confirm(title, message, opts)` body (`rpc-types.ts:240` @v0.83.0;
    /// EXT-036 corrected `:232`, a blank line) — distinct from
    /// `prompt` (the title); denied by default (empty confirm surfaces as `false`, same as before).
    fn confirm(&self, _prompt: &str, _message: &str, _opts: &DialogOptions) -> bool {
        false
    }
    /// `placeholder` is Pi's `input(title, placeholder, opts)` optional field
    /// (`rpc-types.ts:241-248` @v0.83.0; EXT-036 corrected `:233-240`).
    fn input(
        &self,
        _prompt: &str,
        _placeholder: Option<&str>,
        _opts: &DialogOptions,
    ) -> Option<String> {
        None
    }
    fn select(&self, _prompt: &str, _options: &Value, _opts: &DialogOptions) -> Option<String> {
        None
    }

    // --- provider OAuth login callbacks (Pi OAuthLoginCallbacks, host gap-08 #1) ---
    /// Prompt for a value during a guest `login` flow (Pi `onPrompt`); `Err` = cancelled.
    fn oauth_prompt(
        &self,
        _message: &str,
        _placeholder: Option<&str>,
        _allow_empty: bool,
    ) -> Result<String, String> {
        Err("oauth prompt capability not granted".into())
    }
    /// Interactive selector during a guest `login` flow (Pi `onSelect`); returns the chosen id.
    fn oauth_select(&self, _message: &str, _options: &Value) -> Option<String> {
        None
    }
    fn editor(&self, _title: &str, _initial: &str) -> Option<String> {
        None
    }
    /// A custom overlay component; returns an optional serialized result (Pi `custom()`).
    ///
    /// The WASM tier's route to pi's `ctx.ui.custom(factory, …)`: `spec` is a
    /// [`crate::host::CustomSpec`] — what the guest wants painted — and the returned string is the
    /// [`crate::host::CustomOption::id`] the human chose, or `None` for a dismissal. A guest cannot
    /// hand over a component factory across the component boundary, so it hands over the component's
    /// CONTENT and the host owns the keyboard; see [`crate::host::CustomSpec`] for the `[CYRUP-DELTA]`.
    ///
    /// A NATIVE extension does not come here at all: it hands the host a real
    /// `Box<dyn `[`crate::host::InteractiveOverlay`]`>` through [`Self::open_overlay`] and keeps
    /// per-keystroke control — the direct analogue of pi's `{ overlay: true }` branch
    /// (`interactive-mode.ts:2719`, the only `showOverlay` consumer upstream has).
    ///
    /// Denied by default (`None`), which is also the honest answer with no interactive surface
    /// attached — pi's own RPC mode answers this verb `undefined` unconditionally
    /// ("Custom UI not supported in RPC mode", `modes/rpc/rpc-mode.ts:228-231` @v0.84.2).
    fn custom(&self, _spec: &Value) -> Option<String> {
        None
    }

    /// Hand a live, focus-capturing modal to the host's terminal owner and BLOCK until the user
    /// closes it — the interactive half of pi's `ctx.ui.custom(factory, { overlay: true, … })`.
    ///
    /// Returns `true` when a host actually took the overlay and ran it to completion, `false` when
    /// there is no interactive surface to run it on (headless print/json, or a default host). A
    /// `false` return is the caller's cue to fall back to whatever non-interactive rendering it has
    /// — exactly pi's own `if (!ctx.hasUI)` branch, and NOT an error.
    ///
    /// Denied by default: the default host owns no terminal, so it accepts no overlay. See
    /// [`crate::host::overlay`] for the contract the boxed value must satisfy.
    fn open_overlay(&self, _overlay: Box<dyn crate::host::overlay::InteractiveOverlay>) -> bool {
        false
    }
    /// Current editor buffer text (Pi `getEditorText`).
    fn editor_text(&self) -> String {
        String::new()
    }
    /// Whether the EDITOR is the component currently holding keyboard focus — pi's
    /// `editorHasFocus()` (`pi-subagents/src/tui/fleet-status.ts:965-976` @v0.68.0), the first
    /// guard of its raw-terminal-input handler (`:701-704`).
    ///
    /// Upstream cannot answer this directly: `editorHasFocus` STRUCTURALLY DUCK-TYPES
    /// `tui.focusedComponent` for five `EditorComponent` methods, with the in-source excuses
    /// *"pi-tui exposes focus mutation but no focus getter"* and *"instanceof is unreliable across
    /// jiti module boundaries"*. cyrup has neither problem, so this is a plain read of which
    /// component the key path would route to.
    ///
    /// \[CYRUP-DELTA] It is NOT terminal-window focus. `FocusGained`/`FocusLost`
    /// (`cyrup-tui/src/app/input.rs`, DEC `?1004`) says whether the TERMINAL has the OS focus,
    /// which upstream's `focusedComponent` is entirely independent of; answering with that would
    /// leave the fleet roster active behind an open selector — the exact state the guard exists
    /// to end.
    ///
    /// `false` by default, which is also the honest answer in every non-interactive mode: there
    /// is no editor to focus. That matches pi's `noOpUIContext`, whose whole UI surface is inert
    /// (`core/extensions/runner.ts:253`).
    fn editor_has_focus(&self) -> bool {
        false
    }
    /// Active theme name (Pi `getTheme`).
    fn theme(&self) -> Option<String> {
        None
    }
    /// Every available theme as `{name, path}` (Pi `getAllThemes(): {name, path}[]`,
    /// `extensions/types.ts:269` @v0.83.0). `path` is `null` for a built-in theme, which is the
    /// only way a guest can tell a built-in from a file-backed one — EXT-021: cyrup returned bare
    /// names.
    fn theme_list(&self) -> Value {
        json!([])
    }

    /// Load one theme BY NAME without switching to it (Pi `getTheme(name): Theme | undefined`,
    /// `extensions/types.ts:272` @v0.83.0). `None` = no such theme. Distinct from [`Self::theme`],
    /// which reports the ACTIVE theme.
    fn theme_by_name(&self, _name: &str) -> Option<Value> {
        None
    }
    /// Switch the active theme (Pi `setTheme`); denied by default.
    fn set_theme(&self, _name: &str) -> Result<(), String> {
        Err("theme capability not granted".into())
    }
    /// Whether tool rows are expanded (Pi `getToolsExpanded()`, `types.ts:278` @v0.83.0).
    /// The host's EFFECTIVE keybinding table for `namespace` (`"app"`, `"tui.editor"`,
    /// `"tui.select"`, `"app.tree"`), as `{ "<id>": ["<key>", …], … }` — pi's
    /// `keybindingsManager.getBindings()` read an extension does through `ctx`, rather than
    /// re-reading `keybindings.json` for itself. TUI-126.
    ///
    /// The point is LIVENESS and PRECEDENCE, not convenience: the host's table is the user's
    /// `keybindings.json` already merged over the platform-conditional defaults of
    /// `core/keybindings.ts` and already re-merged on a live rebind, so an extension that reads
    /// this cannot drift from the keys the rest of the UI answers to. An extension that reads the
    /// file itself gets neither — it misses the defaults it did not reimplement, and it freezes
    /// whatever was on disk when it opened.
    ///
    /// The default is an empty object: a host with no keymap (RPC, print/json, a test) answers
    /// nothing and the caller keeps its own defaults, which is the shape every other
    /// live-UI-state read here takes.
    fn effective_keybindings(&self, _namespace: &str) -> Value {
        serde_json::json!({})
    }

    fn tools_expanded(&self) -> bool {
        false
    }

    /// EXT-064 — the read half of pi's `ReadonlyFooterDataProvider`, the value upstream hands the
    /// `setFooter` factory as its third argument
    /// (`setFooter(factory: (tui, theme, footerData) => Component)`,
    /// `core/extensions/types.ts:183-187` @v0.87.1; the call site is
    /// `this.customFooter = factory(this.ui, theme, this.footerDataProvider)`,
    /// `modes/interactive/interactive-mode.ts:2440` @v0.87.1).
    ///
    /// `ReadonlyFooterDataProvider` is
    /// `Pick<FooterDataProvider, "getGitBranch" | "getExtensionStatuses" | "getAvailableProviderCount" | "onBranchChange">`
    /// (`core/footer-data-provider.ts:385-388` @v0.87.1). CITATION NOTE, carried forward from the
    /// row: the file is `core/footer-data-provider.ts`, NOT
    /// `modes/interactive/footer-data-provider.ts` — a pass greping the latter concludes the type
    /// was deleted.
    ///
    /// The three POLLABLE members ride this one getter as a json object under pi's own field
    /// names, because cyrup's chrome seam takes the RENDERED footer text once rather than a
    /// factory the draw path re-invokes (the `[CYRUP-DELTA]` above `set-footer` in `world.wit`), so
    /// there is no factory argument to hang them off — the guest pulls them instead:
    ///
    /// ```json
    /// {"gitBranch": "main" | null, "extensionStatuses": {"<key>": "<text>"}, "availableProviderCount": 3}
    /// ```
    ///
    /// * `gitBranch` — `getGitBranch(): string | null` (`:126-132`), whose doc reads *"null if not
    ///   in repo, \"detached\" if detached HEAD"*. That TRI-STATE survives the port intact:
    ///   `"detached"` is an ordinary `Some("detached")`, distinct from both a branch name and the
    ///   `null` of "no repo". Collapsing it would lose the one thing the footer renders
    ///   differently.
    /// * `extensionStatuses` — `getExtensionStatuses(): ReadonlyMap<string, string>` (`:135-137`),
    ///   the segments OTHER extensions set through [`Self::set_status`]. A json object, so key
    ///   order is the serializer's; upstream's `Map` iterates in insertion order and nothing in
    ///   pi's footer depends on it (`footer.ts` joins them).
    /// * `availableProviderCount` — `getAvailableProviderCount(): number` (`:160-162`).
    ///
    /// The FOURTH member, `onBranchChange(callback): () => void` (`:140-143`), is deliberately NOT
    /// here: it is a PUSH subscription, which no import signature can satisfy — it needs an event
    /// EXPORT, and that is a `HOST_WORLD` bump of its own rather than something to smuggle into a
    /// pollable getter. Filed separately.
    ///
    /// `None` — not an empty object — is "no footer data provider attached", and that is
    /// upstream's own answer outside the interactive TUI rather than a cyrup gap: pi constructs
    /// its ONE `FooterDataProvider` in `interactive-mode.ts:611` and nowhere else, so in RPC,
    /// print and json modes no extension footer factory is ever invoked and no extension ever sees
    /// this value. The default below therefore reproduces upstream exactly in every headless mode,
    /// the same way the [`Self::theme`] family's defaults reproduce `noOpUIContext`.
    fn footer_data(&self) -> Option<String> {
        None
    }

    // --- fire-and-forget ui effects (Pi `ExtensionUIContext` mutators, types.ts:131-281) ---
    // Unlike confirm/input/select/editor above, the guest does NOT block on a reply for any of
    // these — Pi's own signatures return `void` (`types.ts:142,148,164,170,183,190,193,216,281`
    // @v0.83.0) and its RPC-mode wire handlers explicitly say "Fire and forget - no response
    // needed" (`modes/rpc/rpc-mode.ts:152,168` @v0.83.0; the sibling "Fire and forget - host can
    // implement …" at `:218` and `:238` cover the title and editor verbs). No-op by default (no
    // ambient delivery authority); the session service routes these to the active mode's live
    // renderer.
    //
    // EXT-036: every citation in this block used to sit ~6 lines low
    // (`types.ts:136,142,164,177,184,187,210,275`, `rpc-mode.ts:149,163,196`) — the SAME uniform
    // offset as the `interface ui` cluster in `world.wit` and the `Ui` cluster in
    // `cyrup-ext-sdk/src/ctx/`. Note the tell: the citations ADDED by the EXT-021/EXT-047 pass
    // just above (`:151`, `:154`, `:164`, `:167`, `:170-175`) are all EXACT, so the rot is
    // confined to the original import of this block and is not a systematic misreading.
    /// Show a whole form, or ask to open a page, where the front end has such a thing.
    ///
    /// `None` says that it does not, or not for this request, and that nobody was asked: the caller
    /// then does what it does without it. Blocks until there is an answer, as [`Self::select`] does.
    fn elicit(&self, _request: &ElicitRequest) -> Option<ElicitReply> {
        None
    }
    /// What the page of [`ElicitRequest::Link`] was for is over, so the front end can stop waiting.
    fn elicit_finished(&self, _id: &str) {}
    /// Where to report the subagents that a tool runs, for a front end that shows what each does.
    fn child_agents(&self) -> Option<ChildAgentSink> {
        None
    }
    /// A notification toast (Pi `notify(message, type?)`, `types.ts:142` @v0.83.0).
    fn notify(&self, _message: &str, _kind: NotifyKind) {}
    /// A keyed status-bar segment (Pi `setStatus(key, text?)`, `types.ts:148` @v0.83.0); `None`
    /// clears the key.
    fn set_status(&self, _key: &str, _text: Option<&str>) {}
    /// One keyed extension widget (Pi `setWidget(key, content, options?)`,
    /// `extensions/types.ts:170-175` @v0.83.0).
    ///
    /// EXT-047: this took a single opaque `&Value` — the cyrup-invented collapse of pi's three
    /// arguments — and its own doc admitted there was "no cyrup-side convention to re-derive them
    /// from". Three concrete losses followed: two extensions setting a widget clobbered each other,
    /// a widget could not be REMOVED (the shipped subagents extension hand-rolled
    /// `{"key": …, "content": null}` for it and the slot stayed occupied), and `belowEditor`
    /// placement was unexpressible.
    ///
    /// * `key` — the map key. One widget per key; upstream's `setWidget` is a map write, not a
    ///   single slot.
    /// * `lines` — pi's `content: string[] | undefined`. `None` REMOVES this key's widget.
    /// * `placement` — [`WidgetPlacement`], upstream's `ExtensionWidgetOptions.placement`
    ///   (`:107-110`), defaulting to `AboveEditor` (`:108`).
    fn set_widget(&self, _key: &str, _lines: Option<&[String]>, _placement: WidgetPlacement) {}

    /// The streaming working/loading MESSAGE (Pi `setWorkingMessage(message?)`,
    /// `extensions/types.ts:151` @v0.83.0). `None` is upstream's no-argument call: "restore
    /// default".
    fn set_working_message(&self, _message: Option<&str>) {}

    /// Show/hide the built-in working loader row (Pi `setWorkingVisible(visible)`,
    /// `extensions/types.ts:154` @v0.83.0). Independent of the message — which is exactly what
    /// cyrup's collapsed `working-start(label)`/`working-stop()` pair could not express.
    fn set_working_visible(&self, _visible: bool) {}

    /// Configure the working indicator's frames/interval (Pi `setWorkingIndicator(options?)`,
    /// `extensions/types.ts:164` @v0.83.0; `WorkingIndicatorOptions {frames?, intervalMs?}` at
    /// `:116-121`). `None` restores the default animated spinner; `Some` with `frames: []` hides
    /// the indicator entirely.
    fn set_working_indicator(&self, _opts: Option<&Value>) {}

    /// The label shown for hidden thinking blocks (Pi `setHiddenThinkingLabel(label?)`,
    /// `extensions/types.ts:167` @v0.83.0). `None` restores the default.
    fn set_hidden_thinking_label(&self, _label: Option<&str>) {}
    /// Custom header content (Pi `setHeader(factory)`, `types.ts:190` @v0.83.0; `:195` @v0.87.1).
    ///
    /// EXT-064 — `None` is upstream's `undefined`, "restore the built-in header"
    /// (`modes/interactive/interactive-mode.ts:2481-2490` @v0.87.1). `Some("")` is an EMPTY CUSTOM
    /// header, which is a distinct state: it used to be unreachable because the empty string was
    /// the only value `&str` had left to carry the restore.
    fn set_header(&self, _content: Option<&str>) {}
    /// Custom footer content (Pi `setFooter(factory)`, `types.ts:183-187` @v0.83.0; `:188-192`
    /// @v0.87.1). See [`Self::set_header`] for the `Option` mapping.
    fn set_footer(&self, _content: Option<&str>) {}
    /// The terminal/window title (Pi `setTitle(title)`, `types.ts:193` @v0.83.0).
    fn set_title(&self, _title: &str) {}
    /// Replace (`is_paste=false`, Pi `setEditorText`, `types.ts:216` @v0.83.0) or paste-insert
    /// (`is_paste=true`, Pi `pasteToEditor`, `:213`) into the editor buffer.
    ///
    /// EXT-036, NAME correction: this doc cited "Pi `pasteEditorText`, types.ts:230". Upstream has
    /// no `pasteEditorText` at any version — the function is `pasteToEditor` — so the citation
    /// named a nonexistent symbol at a line that is `getEditorComponent`'s doc comment. The WIT
    /// import keeps cyrup's `paste-editor-text` spelling ([CYRUP-DELTA] vs `types.ts:213`) because
    /// renaming it would re-sign an import and force a `HOST_WORLD` bump for a comment fix.
    fn set_editor_text(&self, _text: &str, _is_paste: bool) {}
    /// Expand/collapse tool rows (Pi `setToolsExpanded(expanded)`, `types.ts:281` @v0.83.0).
    fn set_tools_expanded(&self, _expanded: bool) {}

    // --- session read-only view (R-08-027) ---
    fn entries(&self) -> Value {
        json!([])
    }
    fn branch(&self) -> Value {
        json!([])
    }
    fn tree(&self) -> Value {
        Value::Null
    }
    fn session_name(&self) -> Option<String> {
        None
    }

    /// The live session's id (Pi `sessionManager.getSessionId()`, index.ts:960-970 in
    /// pi-permission-system). Net-new alongside [`Self::session_name`] (P-2, reconciliation §2 item 2);
    /// `None` when no live session backend is attached (the default host has no session). Immutable per
    /// session, so a backend may cache it. Hard-required by the permission companion (its request/response
    /// spool routes on the parent session id) and by the shared subagents spawn-site parent-session
    /// anchor; an upgrade for intercom target-resolution.
    fn session_id(&self) -> Option<String> {
        None
    }

    /// The ONE host-owned, session-scoped human-interaction lock (C3, reconciliation §1 / §4 step 6).
    /// Both companion extensions acquire this SAME lock before surfacing a prompt to the human — the
    /// permission gate's `ask` dialog and the intercom clarify's supervisor prompt — so the two can
    /// never prompt the same human simultaneously. `None` on the default host (no live human to
    /// serialize); the live session backend ([`crate::host::LiveExtension`]'s `LiveHostServices`)
    /// returns `Some(<the session lock>)`, the SAME [`HumanInteractionLock`] instance on every call, so
    /// both companions (each handed the identical session backend `Arc`) converge on one lock. See
    /// [`HumanInteractionLock`] for why the captured backend Arc — not a `HostCtx` field — is the
    /// load-bearing handle (both human paths run outside any live `HostCtx`).
    fn human_interaction_lock(&self) -> Option<Arc<HumanInteractionLock>> {
        None
    }

    /// Emit an event on the host-owned inter-extension bus (Pi `pi.events.emit(channel, data)`,
    /// `core/event-bus.ts:12-32` @v0.83.0, threaded onto every `ExtensionAPI` at
    /// `extensions/loader.ts:389`).
    ///
    /// **Why this is on `HostServices` and not only on `GuestState`.** A WASM guest reaches the bus
    /// through its `bus.emit` import ([`GuestState::bus_emit`]); a compiled-in NATIVE extension has
    /// no import table and holds only this backend, so before this method existed the natives —
    /// the three extensions cyrup actually ships — could SUBSCRIBE to nothing and EMIT nothing.
    /// That is the seam PERM-011 half B was missing: `cyrup-permission-system` publishes its
    /// permission-request events here, and pi's own `pi.events` is a single object shared by every
    /// extension kind, so restricting it to one tier would be the divergence.
    ///
    /// Fire-and-forget and infallible, matching `emit`'s `void` return: a host with no bus attached
    /// (the default backend, a by-value session) drops the event, exactly as pi's `noOpUIContext`
    /// tier drops ui effects. Delivery is DEFERRED even when a bus is attached — see
    /// [`crate::bus::SharedBus::emit`] for why cyrup queues instead of fanning out inline.
    fn emit_event(&self, _topic: &str, _payload: &Value) {}

    /// Emit a TYPED event to the natives listening on `topic`
    /// ([`crate::InitApi::subscribe_typed_bus`]) and return after every listener has run — pi's
    /// synchronous `pi.events.emit`, for a typed request the listeners answer (see
    /// [`crate::SharedBus::emit_typed`]). A host with no bus attached has no listeners, so the
    /// event is handed to nobody and the emitter reads it back unanswered.
    fn emit_typed_event(&self, _topic: &str, _event: &dyn std::any::Any) {}

    /// The live session's persisted file path (Pi `sessionManager.sessionFilePath`). `None` when
    /// unattached, headless, or the session is not persisted (an ephemeral/in-memory session). This is
    /// the REAL orchestrator session file that cyrup-ext-subagents fork-context branches from, instead
    /// of its current `SessionManager::continue_recent(cwd)` most-recent-mtime HEURISTIC
    /// (`extension.rs:385-420`), which can pick the wrong session under multiple sessions per cwd (P-2).
    fn session_file(&self) -> Option<PathBuf> {
        None
    }

    /// Inject a user-visible message into the live session and OPTIONALLY trigger an agent turn over it
    /// (Pi `pi.sendMessage({content, customType, display, details}, {triggerTurn})` → `sendCustomMessage`,
    /// agent-session.ts:1337-1370). `custom_type = Some(t)` tags a custom (non-LLM) message (e.g.
    /// `"subagent-notify"`); `None` is a plain user message. `display` controls surfacing; `trigger_turn`
    /// re-enters the agent turn loop OVER the injected message — the `triggerTurn` branch cyrup's own
    /// `send_custom_message` otherwise lacked. Denied by default (`Err`) — the default host owns no live
    /// turn loop. This is the seam that lets a native extension's background task surface a completed
    /// result INTO the parent session (a real turn), closing R-SA-101 (cyrup-ext-subagents' background
    /// completion currently degrades to a stderr `LoggingCompletionSink`); [`crate::contract::HookOutcome`] has no such
    /// variant (Noop/Block/Mutate/Handled only), so this belongs on the capability backend, not a hook
    /// return.
    ///
    /// `details` is pi's opaque structured payload (`extensions/types.ts`
    /// `Pick<CustomMessage, "customType" | "content" | "display" | "details">`): it is persisted on the
    /// `CustomMessage` entry AND carried on the live message, so a registered message renderer can
    /// rebuild its card from structure instead of re-parsing the rendered `content`
    /// (pi-intercom `index.ts:1216` `details: deliveredEntry`, read back at `:1817`). It sits between
    /// `display` and `trigger_turn`, mirroring pi's split of the message object from the options bag;
    /// the differing parameter type makes a mis-ordered call site a compile error rather than a silent
    /// swap of two `bool`s.
    fn inject_message(
        &self,
        _content: &str,
        _custom_type: Option<&str>,
        _display: bool,
        _details: Option<&Value>,
        _trigger_turn: bool,
    ) -> Result<(), String> {
        Err("message injection not available".into())
    }

    /// [`Self::inject_message`] with an ACKNOWLEDGEMENT: the returned receiver resolves once the
    /// message's fate is settled ([`InjectOutcome`]).
    ///
    /// # Why this exists next to the fire-and-forget one
    ///
    /// `inject_message` returns as soon as the host has *taken* the message; it deliberately says
    /// nothing about whether the message reached the session, because a WASM guest is suspended
    /// across the call and cannot await anything. A NATIVE caller that holds the only copy of the
    /// data being announced — cyrup-ext-subagents' completion sink holds a background run's sole
    /// terminal result file, which it deletes once delivery is reported — cannot use that
    /// contract: "the host took it" is not "the session has it", and acting on the difference is
    /// silent data loss.
    ///
    /// The default is the same deny as `inject_message`, so no guest and no existing backend is
    /// affected by the addition.
    ///
    /// # Errors
    ///
    /// The seam is unavailable (no live session wired). A backend that returns `Ok` has ACCEPTED
    /// responsibility for the message and must eventually resolve the receiver.
    fn inject_message_ack(
        &self,
        _content: &str,
        _custom_type: Option<&str>,
        _display: bool,
        _details: Option<&Value>,
        _trigger_turn: bool,
    ) -> Result<tokio::sync::oneshot::Receiver<InjectOutcome>, String> {
        Err("message injection not available".into())
    }

    /// Inject a custom message with pi's `{ deliverAs: "steer" }` delivery and no `triggerTurn`
    /// (`pi.sendMessage(message, { deliverAs: "steer" })` → `sendCustomMessage`,
    /// `agent-session.ts:1949-1954` @v0.87.1): while an agent run is active the message goes to
    /// that run's steering queue and reaches the model at its next steering boundary, in the SAME
    /// run; while the session is idle it is appended to the session and the agent transcript with
    /// no turn (pi `_appendCustomMessage`).
    ///
    /// # Why this is not `inject_message(…, trigger_turn = false)`
    ///
    /// pi gives the two a different busy arm. `{ triggerTurn: false }` on a streaming session is
    /// deferred to the end of the current turn and never drives the model on its own
    /// (`_pendingCustomMessages`); `{ deliverAs: "steer" }` is `agent.steer`, which the model
    /// answers — so a steer that lands in the run's final turn extends the run. pi-intercom's busy
    /// delivery (`index.ts:1221-1246` @v0.14.0) depends on the second; a background notice that
    /// asked for no turn must not get it. One boolean cannot carry both (ICOM-035).
    ///
    /// The default falls back to [`Self::inject_message`] with `trigger_turn = false`, so a
    /// backend with no live run to steer into — and every existing double — keeps delivering the
    /// message without a turn.
    fn inject_message_steer(
        &self,
        content: &str,
        custom_type: Option<&str>,
        display: bool,
        details: Option<&Value>,
    ) -> Result<(), String> {
        self.inject_message(content, custom_type, display, details, false)
    }

    /// Wake an IDLE session with a user prompt that runs the NORMAL prompt lifecycle (pi
    /// `pi.sendUserMessage(text)` → `prompt(text, { expandPromptTemplates: false, source:
    /// "extension" })`, `agent-session.ts:2030-2035` @v0.87.1): the `input` event, then
    /// `before_agent_start`, then `agent_start` — everything a turn started by
    /// [`Self::inject_message`]`(…, trigger_turn = true)` skips, because that turn runs the injected
    /// message straight through the agent (pi `_runAgentPrompt`, pi#5581).
    ///
    /// pi-intercom relies on exactly this split (`index.ts:1297-1302` @v0.16.1, `104b83c` #154):
    /// the peer's card goes in through `sendMessage` with no `triggerTurn`, and an idle session is
    /// then woken with `sendUserMessage("New intercom message above.")`, so permission shaping,
    /// prompt sanitization and every other `before_agent_start` handler see the woken turn.
    ///
    /// Fire-and-forget, like pi's `void`-ed call. The prompt is delivered AFTER everything this
    /// backend has already been handed through the injection seams (FIFO), so a card injected
    /// just before is in the transcript when the woken run starts. A wake that finds a run already
    /// active is dropped rather than queued: that run is already carrying the card the wake was
    /// for, and pi's `sendUserMessage` on a streaming session without `deliverAs` is refused too
    /// (`agent-session.ts:1655-1659`).
    ///
    /// # Errors
    ///
    /// The default host owns no live prompt path, so it denies.
    fn wake_user_prompt(&self, _text: &str) -> Result<(), String> {
        Err("user-prompt wake not available".into())
    }

    /// pi `pi.sendUserMessage(text, { deliverAs })` for a NATIVE extension that sends from outside
    /// any handler (a poll timer, a watcher): `prompt(text, { expandPromptTemplates: false,
    /// streamingBehavior: deliverAs, source: "extension" })` (`agent-session.ts:2365-2389`
    /// @v1.1.0). So the `input` handlers always see it, and on an IDLE session it starts a run
    /// through the full lifecycle (`before_agent_start`, `agent_start`); on a STREAMING one it is
    /// queued onto the live run as a steer / follow-up after `input` has run (pi `_queueSteer` /
    /// `_queueFollowUp`).
    ///
    /// This is what [`Self::inject_message`]`(…, custom_type: None, trigger_turn: true)` is NOT:
    /// that turn hands the message straight to the agent at the next idle edge, skipping `input`
    /// and `before_agent_start` (pi `_runAgentPrompt`, pi#5581), and never steers a busy run. A
    /// guest's `sendUserMessage` reaches the same body through `ControlOp::SendUserMessage`, but
    /// that op is drained only at the command / event tiers, which a timer-driven send never hits.
    ///
    /// `deliver_as: None` on a streaming session is where cyrup departs from pi, which throws
    /// "Agent is already processing" (`agent-session.ts:1655-1659`) into a promise every caller
    /// `void`s. A fire-and-forget producer cannot observe that refusal, so the send is held and
    /// run as a fresh prompt at the next idle edge instead of vanishing.
    ///
    /// Fire-and-forget and FIFO with the injection seams, like [`Self::wake_user_prompt`].
    ///
    /// # Errors
    ///
    /// The default host owns no live prompt path, so it denies.
    fn send_user_message(
        &self,
        _text: &str,
        _deliver_as: Option<crate::event::InputStreamingBehavior>,
    ) -> Result<(), String> {
        Err("sendUserMessage not available".into())
    }

    // --- models ---
    fn models(&self) -> Value {
        json!([])
    }
    fn current_model(&self) -> Option<String> {
        None
    }
    /// pi `ctx.model` (`ExtensionContext.model`, read by pi-subagents' `addsToolsWithoutCheckpoint`
    /// at `src/extension/tool-activation.ts:36-53` @v0.76.1): the FULL catalog entry the session
    /// is on — `id`, `provider`, `api`, `compat`, … — serialized exactly as
    /// [`cyrup_provider::Model`] serializes (camelCase keys, unset compat keys ABSENT, so a reader
    /// can tell "declared false" from "not declared" the way pi's raw `model.compat` read does).
    ///
    /// [`Self::current_model`] is only the `"provider/id"` ref; this is the rest of the object.
    /// `None` when no live session is attached or no model is bound.
    fn current_model_info(&self) -> Option<Value> {
        None
    }
    fn context_usage(&self) -> Value {
        json!({})
    }
    fn thinking_level(&self) -> Option<String> {
        None
    }

    /// pi `ctx.modelRegistry.getRegisteredProviderConfig(provider)`
    /// (`pi-subagents/src/watchdog/permission-arbiter.ts:99-104` and
    /// `src/watchdog/review.ts:276-281` @v0.68.0) — the SESSION's own provider for `provider_id`,
    /// so a subagent-internal model call (the watchdog review, the permission arbiter) streams
    /// through the same transport, credentials, proxy and catalog overlay the session does instead
    /// of rebuilding one from the process environment.
    ///
    /// `None` is upstream's `undefined`, which falls through to the generic `streamSimple`: either
    /// no live session is attached, or this is not the provider it streams against. A caller MUST
    /// still apply upstream's api-equality guard (`registeredProvider.api === selection.model.api`)
    /// before using the returned provider — a provider registered for a different wire API would
    /// encode the request wrongly.
    ///
    /// Defaulted to `None` so no existing backend changes behaviour; `LiveHostServices` is the one
    /// implementation and answers from the live [`cyrup_provider::Provider`] the session's agent
    /// loop streams through, so a mid-session cross-provider `/model` swap is honoured.
    fn registered_provider(&self, _provider_id: &str) -> Option<Arc<dyn cyrup_provider::Provider>> {
        None
    }

    /// pi `ctx.modelRegistry.refresh({ providers: [id], allowNetwork, force, signal })`
    /// (`packages/ai/src/models.ts:546-606`, surfaced by `core/model-runtime.ts:839`
    /// @v0.99.2-17) for ONE registered provider — what the llama extension's `/llama` flow calls
    /// after every server-side change (`extensions/llama/index.ts:54-59`).
    ///
    /// The provider is restored from its stored catalog first (cache-only), then — when
    /// `allow_network` — refreshed from its source and its catalog persisted. `allow_network` is
    /// EXPLICIT: `true` overrides the host's offline switch for this call, exactly as pi's
    /// `/llama` passes `allowNetwork: true` so it "stays live even in PI_OFFLINE" (`index.ts:56`),
    /// because the command already contacted the configured server; `false` never touches the
    /// network. `force` is pi's `force` (`models.ts:91-98` @v1.0.0-25, same at v0.99.2): bypass the
    /// provider's freshness checks and fetch now. As in pi (`models.ts:541`) it reaches a provider
    /// only in its network phase, so `force` with `allow_network == false` is dropped, not forwarded.
    /// `cancel` is pi's `signal` (the extension's own timeout, `index.ts:51`).
    ///
    /// Like pi, a failure is never thrown: [`cyrup_provider::ModelsRefreshResult::aborted`] says
    /// the caller's `cancel` fired and `errors` carries the provider's failure by id
    /// (`index.ts:60-62` turns each into its own exception). An aborted provider records no error.
    ///
    /// Returns a boxed future where pi returns a `Promise`: this trait's methods are plain
    /// synchronous `fn`s (a wasm guest is suspended across them), and a native extension's command
    /// handler is already async, so it awaits the refresh directly. The default has no registry to
    /// refresh through and answers with an error for `provider_id` rather than a clean result.
    fn refresh_provider<'a>(
        &'a self,
        provider_id: &'a str,
        _allow_network: bool,
        _force: bool,
        cancel: CancelToken,
    ) -> futures::future::BoxFuture<'a, cyrup_provider::ModelsRefreshResult> {
        Box::pin(async move { no_refresh_backend(provider_id, &cancel) })
    }

    /// pi `pi.getFlag(name)` (`core/extensions/loader.ts:366-370` @v1.0.0-25, same at tag v0.99.2):
    /// the value of a registered CLI flag — the CLI override when `apply_extension_flag_values` has
    /// recorded one, else the default the flag was registered with. `None` is pi's `undefined`: no
    /// extension registered the flag, or it was registered without a default and the CLI did not
    /// set it. A boolean flag reads `Value::Bool`, a string flag `Value::String`.
    ///
    /// This is what lets a NATIVE extension read a flag it declared with
    /// `InitApi::register_flag`: a WASM guest has `GuestState::get_flag`, and a native has no
    /// guest state. It must be called from a handler, not from `init` — the CLI overrides are
    /// applied once every extension has loaded, so during `init` only the default is visible, as in
    /// pi (`runtime.flagValues` is filled after the load).
    ///
    /// Scoped to the CALLER's own flags, as pi's per-extension `getFlag` is (`:368`,
    /// `if (!extension.flags.has(name)) return undefined;`). A backend has no notion of who is
    /// asking, so the gate is not here: a native is handed the session's backend through a
    /// [`crate::host::CallerScopedServices`] fixed to its own [`ExtensionId`], which answers `None`
    /// for a flag that extension did not declare (EXT-105). A conflict loser did declare its flag,
    /// and reads the shared value, as in pi. A backend implementation answers for any registered
    /// flag name; only the scoped handle is what a native sees.
    ///
    /// Synchronous: a lock-and-clone of the registry, nothing awaited. The default has no registry
    /// to read, so it answers `None`.
    fn flag_value(&self, _name: &str) -> Option<serde_json::Value> {
        None
    }

    /// pi `ctx.modelRegistry.getProviderAuth(providerId)` (`core/model-registry.ts:180`, which is
    /// `runtime.getAuth(providerId)`, `core/model-runtime.ts:547-553` @v0.99.2-17): the request
    /// auth the provider's own strategy resolves for the stored credential and the ambient
    /// environment — the thing `/llama` reads to learn the server URL and key
    /// (`extensions/llama/index.ts:30-37`).
    ///
    /// `Ok(None)` is pi's `undefined`: the provider is not registered, has no auth strategy, or its
    /// strategy answered "not configured" (for llama.cpp, no URL is known from a stored credential
    /// or `LLAMA_BASE_URL`). `Err` is a strategy or credential-store failure, which pi lets reject.
    ///
    /// **Not scoped to the caller's own provider**, as pi's is not: `getProviderAuth` takes any
    /// provider id, so any native extension can resolve the request auth (key and base URL) of any
    /// provider, and for an OAuth credential that includes the locked refresh and write-back. The
    /// isolation boundary is [`Self::provider_credentials`], which hands out the credential STORE
    /// scoped to one provider; this method is the resolved-auth read pi gives every extension.
    ///
    /// Returns a boxed future where pi returns a `Promise`, for the reason
    /// [`Self::refresh_provider`] does. Denied by default: a host with no credential store answers
    /// `Ok(None)` rather than guessing.
    fn provider_auth<'a>(
        &'a self,
        _provider_id: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<Option<HostProviderAuth>, String>> {
        Box::pin(async { Ok(None) })
    }

    /// The session's credential store, scoped to ONE provider id, for a native that registered a
    /// live provider and must let that provider resolve its own auth on every request.
    ///
    /// pi's `Models.stream` resolves the model's provider auth per call (`applyAuth`,
    /// `packages/ai/src/models.ts:463-487`); cyrup's agent loop streams through
    /// [`cyrup_provider::Provider::stream`] directly, so a live provider has to read the stored
    /// credential itself — and must read the CURRENT one, not a key baked in at registration, which
    /// is what a [`cyrup_provider::ConfigProvider`] does. This hands it a store that answers for
    /// `provider_id` only: reads of any other id are `None`, and `list`, `modify` and `delete` of
    /// another id are refused, so a native cannot reach another provider's credential.
    ///
    /// `None` on a host with no credential store (the default).
    fn provider_credentials(
        &self,
        _provider_id: &str,
    ) -> Option<Arc<dyn cyrup_provider::CredentialStore>> {
        None
    }

    /// pi `buildSessionContext(ctx.sessionManager.getBranch()).messages` (`session-manager.ts`
    /// @v0.84.4, read by `handover.ts:48` @v0.16.0): the active branch as the MODEL would see it —
    /// the governing compaction summary first, then the entries it kept, then everything after it,
    /// with context edits applied — as raw [`cyrup_session::AgentMessage`]s, before `convertToLlm`.
    ///
    /// Distinct from [`Self::entries`]/[`Self::branch`] on purpose: those are the raw tree, so a
    /// compacted-away message is still in them, and a summary built from them would hand the
    /// receiver history the model itself no longer has. Also unlike them it never answers from a
    /// momentarily contended lock with an empty list: an empty result here means the context really
    /// is empty, which is what "No conversation to hand over." reports.
    ///
    /// Returns a boxed future because reading the live tree waits on its lock. Empty by default:
    /// a host with no live session has no conversation.
    fn session_context_messages(
        &self,
    ) -> futures::future::BoxFuture<'_, Vec<cyrup_session::AgentMessage>> {
        Box::pin(async { Vec::new() })
    }

    /// pi `ctx.modelRegistry.complete(ctx.model, …)` (`handover.ts:66-72` @v0.16.0): run ONE
    /// [`StandaloneCompletion`] against the session's CURRENT model, through the provider the
    /// session itself streams with, and settle it as an [`cyrup_core::AssistantMessage`].
    ///
    /// The request is standalone: no tools, no prompt cache (`cacheRetention: "none"`), a fresh
    /// provider session id, no reasoning level and no retry — what the call asked for and nothing
    /// the conversation's own turns carry. `cancel` is pi's `signal`: when it fires the call
    /// resolves [`StandaloneCompletionRefusal::Cancelled`].
    ///
    /// Defaults to [`StandaloneCompletionRefusal::NoModel`], never to a fabricated reply: a host
    /// with no live session has no model to complete with, and upstream answers that case with
    /// "No model selected; select a model to generate a handover.".
    fn complete_standalone<'a>(
        &'a self,
        _request: StandaloneCompletion,
        _cancel: CancelToken,
    ) -> futures::future::BoxFuture<
        'a,
        Result<cyrup_core::AssistantMessage, StandaloneCompletionRefusal>,
    > {
        Box::pin(async { Err(StandaloneCompletionRefusal::NoModel) })
    }

    /// pi `ctx.modelRegistry.stream(model, context, options)` and `streamSimple(…)`
    /// (`core/model-registry.ts` @v1.0.4, delegating to `ModelRuntime.stream` /
    /// `ModelRuntime.streamSimple`, `core/model-runtime.ts:691-741`): one model call through the
    /// session's configured providers, with the provider's request auth resolved per call. EXT-086.
    ///
    /// Which verb is [`crate::host::ModelCall::verb`], and the two differ exactly where upstream's
    /// do: only [`crate::host::ModelCallVerb::StreamSimple`] routes a virtual model (reason
    /// `direct`, re-capping `maxTokens` to the routed model and dropping caller headers bound for
    /// another provider, `:717-734`); a `Stream` call on a virtual model settles as pi's
    /// `unroutedStream` error ("must be routed before streaming").
    ///
    /// Like pi's, the returned stream NEVER fails as a call: an unknown model, a provider without
    /// credentials, a routing failure and a transport failure all arrive as one `error` terminal.
    /// No `before_provider_request` / `before_provider_headers` / `after_provider_response` hook
    /// runs for it, matching upstream: those hooks are wired into the AGENT's `onPayload` /
    /// `transformHeaders` / `onResponse` (`core/sdk.ts:296-385` @v1.0.4), never into
    /// `ModelRuntime`, so an extension's own call is not one of the session's requests. Nor is its
    /// usage recorded in the session: pi's totals are read off the session's entries
    /// (`getSessionStats`, `core/agent-session.ts:4168-4181`), which an extension call writes none
    /// of; the settled message carries its own `usage`.
    ///
    /// This is the NATIVE tier's door (a native holds the backend via
    /// `crate::Extension::set_host_services`) and the backend of the WASM tier's
    /// `models.stream` / `models.stream-simple` imports, which add the `modelCalls` capability gate
    /// and the guest-owned [`crate::host::ModelStreams`] table on top.
    ///
    /// The default — a host with no session — answers one error terminal, never a fabricated reply.
    fn model_stream(
        &self,
        call: crate::host::ModelCall,
    ) -> cyrup_core::EventStream<cyrup_provider::StreamEvent> {
        call.errored_stream("this host has no model registry to call through")
    }

    /// pi `ctx.modelRegistry.complete(model, context, options)`, which upstream defines as
    /// `stream(…).result()` (`core/model-runtime.ts:707-713` @v1.0.4): a [`Self::model_stream`]
    /// call with verb `Stream`, folded to the message its terminal carries. A request-time failure
    /// settles as a message with `stopReason` `error` (or `aborted` when
    /// [`crate::host::ModelCall::cancel`] fired), never as an `Err` — upstream's `complete`
    /// resolves those too.
    ///
    /// Provided, so a backend implements [`Self::model_stream`] once and both verbs follow.
    fn model_complete<'a>(
        &'a self,
        call: crate::host::ModelCall,
    ) -> futures::future::BoxFuture<'a, cyrup_core::AssistantMessage> {
        let call = crate::host::ModelCall {
            verb: crate::host::ModelCallVerb::Stream,
            ..call
        };
        let (provider, model_id) = (call.provider.clone(), call.model_id.clone());
        let stream = self.model_stream(call);
        Box::pin(
            async move { crate::host::model_calls::settle(stream, &provider, &model_id).await },
        )
    }

    // --- exec capability (R-08-030); denied by default ---
    /// Run a DIRECT argv (shell:false) command (Pi `execCommand`, exec.ts:34-46). `opts` is the
    /// `ExecOptions` bag (`{cwd, timeoutMs, signalId}`; NO `env` — Pi's real `execCommand` never
    /// accepts an env override, `exec.ts:41-45`); `cancel` carries an already-aborted `signalId`
    /// (the guest is wasm-suspended across this call, so the signal can only have been aborted
    /// beforehand — Pi `signal.aborted`). Denied by default (no ambient authority, R-ARCH-EXT-011).
    fn exec(
        &self,
        _cmd: &str,
        _args: &[String],
        _opts: &Value,
        _cancel: CancelToken,
    ) -> Result<ExecOutput, String> {
        Err("exec capability not granted".into())
    }

    // --- http-client capability (arch-08 §3.2 draft; pi-mcp-adapter-port.md §3.2); gated by the
    // SAME load-time trust check `exec`/`ui` use (no new bool, no per-host allowlist) — denied by
    // default (no ambient network authority, R-ARCH-EXT-011) ---

    /// A bounded HTTP request/response round trip (the WIT `http-client.request`). Denied by default.
    fn http_request(&self, _req: &HttpRequest) -> Result<HttpResponse, String> {
        Err("http-client capability not granted".into())
    }
    /// Start a streaming HTTP request (the WIT `http-client.request-stream`); returns the initiating
    /// response's status+headers TOGETHER with an opaque stream handle the guest drains via
    /// [`Self::http_poll_stream_chunk`] — the host owns the live Rust stream (a guest cannot hold one
    /// across the wasm boundary, arch-08 §5.2). Denied by default.
    fn http_request_stream(&self, _req: &HttpRequest) -> Result<HttpStreamResponse, String> {
        Err("http-client capability not granted".into())
    }
    /// Drain the next chunk of a stream opened via [`Self::http_request_stream`] (the WIT
    /// `http-client.poll-stream-chunk`); `Ok(None)` = EOF. Denied by default.
    fn http_poll_stream_chunk(&self, _handle: u32) -> Result<Option<Vec<u8>>, String> {
        Err("http-client capability not granted".into())
    }
    /// Close (drop/cancel) a stream opened via [`Self::http_request_stream`] (the WIT
    /// `http-client.close-stream`). No-op by default.
    fn http_close_stream(&self, _handle: u32) {}

    // --- proc capability (arch-08 §5.2 request/poll bridge; pi-mcp-adapter-port.md §3.1); gated by
    // the SAME load-time trust check `exec`/`http-client`/`ui` use (no new bool, no per-host
    // allowlist) — denied by default (no ambient process authority, R-ARCH-EXT-011). A long-lived,
    // duplex-pipe child process (MCP stdio transport), distinct from the bounded `exec` grant. ---

    /// Spawn a long-lived child (the WIT `proc.spawn`); returns an opaque handle the guest polls
    /// via [`Self::proc_read_stdout`]/[`Self::proc_poll_exit`]. Denied by default.
    fn proc_spawn(&self, _spec: &ProcSpawnSpec) -> Result<u32, String> {
        Err("proc capability not granted".into())
    }
    /// Write to a spawned child's stdin (the WIT `proc.write-stdin`); returns bytes written.
    /// Denied by default.
    fn proc_write_stdin(&self, _handle: u32, _data: &[u8]) -> Result<u32, String> {
        Err("proc capability not granted".into())
    }
    /// Drain currently-buffered stdout (the WIT `proc.read-stdout`; non-blocking poll, empty = no
    /// data yet, NOT EOF). Denied by default.
    fn proc_read_stdout(&self, _handle: u32, _max_bytes: u32) -> Result<Vec<u8>, String> {
        Err("proc capability not granted".into())
    }
    /// Drain currently-buffered stderr (the WIT `proc.read-stderr`). Denied by default.
    fn proc_read_stderr(&self, _handle: u32, _max_bytes: u32) -> Result<Vec<u8>, String> {
        Err("proc capability not granted".into())
    }
    /// Poll whether a spawned child has exited (the WIT `proc.poll-exit`); `Some(code)` once
    /// terminated. No error channel in the WIT signature; an ungranted/unknown handle degrades to
    /// `None` ("not exited") rather than a hang, matching an always-running-forever illusion for a
    /// capability that was never granted a process to begin with.
    fn proc_poll_exit(&self, _handle: u32) -> Option<i32> {
        None
    }
    /// Terminate a spawned child (SIGTERM then SIGKILL after a grace period; the WIT `proc.kill`).
    /// Denied by default.
    fn proc_kill(&self, _handle: u32) -> Result<(), String> {
        Err("proc capability not granted".into())
    }

    // --- control (arch-08 §6.3). The deadlock guard is applied by live.rs BEFORE this is called for
    // the session-replacement / turn-starting ops; GAP-11 exempts SetModel/SetThinkingLevel (queued
    // from any tier, applied at the store-free turn-boundary drain), so those reach here ungated. ---
    fn control(&self, _op: ControlOp) -> Result<(), String> {
        Err("control capability not available".into())
    }

    // --- base-context state accessors (pi `ExtensionContext`, extensions/types.ts:330-346
    // @v0.83.0). Pi puts
    // these on the BASE context so EVERY handler can read them, not just command handlers; they back
    // both the WIT `ctx-state` imports and the native path's `HostCtx::rich()` (EXT-005). Each
    // defaults to the "no live session attached" answer rather than a confident wrong one. ---

    /// pi `ctx.isIdle()` (types.ts:330 @v0.83.0; EXT-072: `:333` is `signal`'s doc line): whether no
    /// agent run is in flight. The default host has no
    /// agent, so nothing is running — `true`.
    fn is_idle(&self) -> bool {
        true
    }

    /// pi `ctx.hasPendingMessages()` (types.ts:338 @v0.83.0; EXT-072: `:341` is
    /// `getContextUsage`'s doc line): user messages queued for the next turn.
    fn has_pending_messages(&self) -> bool {
        false
    }

    /// pi `ctx.isProjectTrusted()` (types.ts:332 @v0.83.0; EXT-072: `:335` is `abort`'s doc line).
    /// The default host grants no trust.
    fn is_project_trusted(&self) -> bool {
        false
    }

    /// Pi `ctx.getSystemPrompt()` (types.ts:346). `None` when no session backend is attached — the
    /// WIT binding lowers that to the empty string, and the native `HostCtx::rich()` keeps it `None`
    /// so a built-in can tell "unavailable" from "empty prompt".
    fn system_prompt(&self) -> Option<String> {
        None
    }

    /// The BAG that built the string [`Self::system_prompt`] returns — pi
    /// `ctx.getSystemPromptOptions(): BuildSystemPromptOptions` (`extensions/types.ts:355`
    /// @v0.83.0), whose shape is `core/system-prompt.ts:8-25`: `{customPrompt?, selectedTools?,
    /// toolSnippets?, promptGuidelines?, appendSystemPrompt?, cwd, contextFiles?, skills?}`.
    /// Upstream fills it once per build as `_baseSystemPromptOptions`
    /// (`core/agent-session.ts:1044-1053`) and hands it back verbatim at `:2436` (EXT-061).
    ///
    /// `None` = no session backend attached. The CALLER supplies pi's own no-backend answer in that
    /// case — `() => ({ cwd: this.cwd })` (`core/extensions/runner.ts:287`, re-bound at `:350`) —
    /// which is why this is `Option<Value>` and not a bag defaulted here: only the caller knows the
    /// cwd, and a bag defaulted to `{}` would be upstream's value for nothing at all.
    fn system_prompt_options(&self) -> Option<Value> {
        None
    }

    /// pi `buildSystemPrompt(normalizeBuildSystemPromptOptions(options))` (EXT-084) — what a
    /// guest's `render-system-prompt` import answers. Rendering needs no session state beyond the
    /// documentation pointers, which every session builds its prompt with at their defaults, so
    /// the default is the answer on every backend.
    fn render_system_prompt(&self, options: &Value) -> Result<String, String> {
        crate::dispatch::render_system_prompt_options(options)
    }

    /// pi `_buildBoundaryContext(entries, boundary)` (`core/agent-session.ts:999-1022` @v1.1.0;
    /// EXT-078) — what a guest's `preview-boundary` import answers: the `BoundaryContextPreview`
    /// JSON for `entries` (a `SessionBoundaryDraft[]`) at the `boundary` (`"turn_end"` or
    /// `"agent_before_settle"`). Only a session can build one; the default host has none.
    fn preview_boundary(&self, _boundary: &str, _entries: &Value) -> Result<Value, String> {
        Err("no session to preview a boundary on".into())
    }

    /// Persist a custom (non-LLM) entry (R-08-026); returns the new entry id.
    fn append_entry(&self, _custom_type: &str, _data: &Value) -> Result<String, String> {
        Err("append_entry not available".into())
    }

    /// Rename the running session (Pi `setSessionName`, agent-session.ts:2272-2274). No-op by
    /// default (the default host grants no session-mutation authority); the session service routes
    /// this to the live tree's `set_session_name`/`append_session_info`.
    fn set_session_name(&self, _name: &str) {}

    /// Set OR CLEAR an entry's label (pi `setLabel(entryId: string, label: string | undefined)`,
    /// `extensions/types.ts:1314` @v0.83.0, documented "Set or clear a label on an entry. Labels
    /// are user-defined markers for bookmarking/navigation").
    ///
    /// EXT-046: `label` is `Option<&str>` because `None` must CLEAR. The clearing primitive already
    /// existed one layer down (`append_label` takes `Option<&str>`); only these signatures blocked
    /// it, and an empty string is not a substitute — it writes an EMPTY label, leaving a marker the
    /// user cannot remove through the extension that created it. No-op by default; the session
    /// service routes this to the live tree's `append_label`.
    fn set_label(&self, _entry_id: &str, _label: Option<&str>) {}

    /// The models scoped to this session (pi `ctx.scopedModels: readonly ScopedModel[]`,
    /// `extensions/types.ts:326` @v0.83.0 — "Same set the `/scoped-models` command shows. Empty
    /// when no scoping is configured"). A json array; `[]` by default (no session backend, so no
    /// scoping to report). EXT-045.
    fn scoped_models(&self) -> Value {
        json!([])
    }

    /// Whether the RUN this handler is executing inside has been cancelled — the run-scoped analog
    /// of the per-call `host-tool.is-cancelled` poll (EXT-045).
    ///
    /// pi exposes this as `signal: AbortSignal | undefined` on the base `ExtensionContext`
    /// (`extensions/types.ts:334` @v0.83.0, "The current abort signal, or undefined when the agent
    /// is not streaming"). CYRUP-DELTA: an `AbortSignal` is an event target and a component-model
    /// value cannot be one, so the guest polls instead of being woken — see the `is-run-cancelled`
    /// comment in `world.wit`. `false` by default: with no live run there is nothing to cancel,
    /// which is upstream's `undefined` (a guest reading `signal?.aborted` gets `undefined`, not
    /// `true`).
    fn is_run_cancelled(&self) -> bool {
        false
    }

    /// The live session's currently-active tool names (Pi `getActiveToolNames`,
    /// agent-session.ts:813, which the guest's `getActiveTools` binds DIRECTLY to,
    /// agent-session.ts:2281). `None` when no live session backend is attached (the default host has
    /// no agent) — the guest-facing binding then falls back to the guest's own active-tool
    /// bookkeeping. The session service returns `Some(active_tool_names())` so a guest's
    /// `getActiveTools` reflects the REAL agent tool set.
    fn active_tools(&self) -> Option<Vec<String>> {
        None
    }

    /// The live session's FULL registered tool set — every enable-able tool by name, BEFORE any
    /// permission exposure-filtering (Pi `getAllTools`, agent-session.ts:790-799 → the merged
    /// `_toolRegistry`). This is the `getAllTools` analog the permission companion's registry /
    /// unknown-tool gate checks a requested tool name against (pi-permission-system index.ts:2218-2228,
    /// `checkRequestedToolRegistration`) — deliberately DISTINCT from [`Self::active_tools`], which is
    /// the RESTRICTED/exposed subset (Pi `getActiveTools`): a tool that is registered but hidden by the
    /// gate's own `setActiveTools` shaping must still read as registered, or the gate would falsely
    /// block it as unknown. `None` when no live session backend is attached (the default host has no
    /// agent) — the companion then SKIPS the registry gate rather than false-blocking every tool. The
    /// session service returns `Some(<full registry names>)` from its dynamic-tool view
    /// (`DynamicToolState::all`), which is stable per session (pi's `getAllTools` likewise does not
    /// shrink under `setActiveTools`).
    fn all_tool_names(&self) -> Option<Vec<String>> {
        None
    }

    /// Restrict the live session's active tool set by name (Pi `setActiveToolsByName`,
    /// agent-session.ts:840-855, which the guest's `setActiveTools` binds DIRECTLY to,
    /// agent-session.ts:2283). Unknown names are ignored; the change takes effect on the next agent
    /// turn. No-op by default (the default host grants no tool-restriction authority); the session
    /// service routes this to the live agent's tool set + system-prompt rebuild — the SAME method the
    /// host/CLI tool-toggle path uses, so a guest's call has full, real effect.
    ///
    /// **Order.** The call is a write at that moment, as in pi: it replaces the active set, and a
    /// later write replaces it. A tool registered BEFORE the call is governed by it (inactive unless
    /// `names` includes it; active if it does, whatever its `defaultActive`), even when the host has
    /// not merged the registration yet. A tool registered AFTER the call is activated on top of it by
    /// the usual rule for a new registration. Nothing is replayed later, so a restriction cannot undo
    /// a registration or an explicit write that came after it.
    fn set_active_tools(&self, _names: &[String]) {}

    /// The live session's FULL tool set as `ToolInfo` rows — `{name, description, parameters,
    /// promptGuidelines, sourceInfo}` (EXT-038).
    ///
    /// pi's `getAllTools()` maps `this._toolDefinitions` — the MERGED registry including built-ins,
    /// MCP and extension tools — at
    /// `pi/packages/coding-agent/src/core/agent-session.ts:906-914` @v0.83.0; the type is `ToolInfo`
    /// at `extensions/types.ts:1552` and the API doc at `:1323` reads "Get all configured tools with
    /// parameter schema, prompt guidelines, and source metadata."
    ///
    /// Distinct from [`Self::all_tool_names`], which is the same set as bare names for the
    /// permission companion's registry gate. This is the introspection row a plan-mode or
    /// tool-restriction extension reads BEFORE calling [`Self::set_active_tools`] — and cyrup's
    /// version reported extension tools only, so such an extension computed a restriction set that
    /// silently omitted every built-in and then had that restriction honoured.
    ///
    /// `None` when no live session backend is attached; the guest binding then falls back to the
    /// registry's extension-only view, which is at least honest about being a fallback.
    fn all_tools(&self) -> Option<Vec<Value>> {
        None
    }

    /// The live session's slash-command catalog as `SlashCommandInfo` rows — `{name, description,
    /// source, sourceInfo}` (EXT-037).
    ///
    /// pi's `getCommands()` returns `[...extensionCommands, ...templates, ...skills]`, where an
    /// extension command maps to `{name: command.invocationName, description, source: "extension",
    /// sourceInfo}` (`pi/packages/coding-agent/src/core/agent-session.ts:2332-2354` @v0.83.0); the
    /// type is `SlashCommandInfo` (`core/slash-commands.ts:6-11`), declared on the API at
    /// `extensions/types.ts:1329`. Note `invocationName`, not `name`: a second extension registering
    /// `deploy` is invocable only as `deploy:2`, and a guest handed the raw name cannot call it.
    ///
    /// `None` when no live session backend is attached; the guest binding then falls back to the
    /// registry's RESOLVED commands, which at least carry the `name:N` invocation names.
    fn commands(&self) -> Option<Vec<Value>> {
        None
    }
}

/// Recorded extended-UI chrome effects (Pi `ExtensionUIContext` mutators, `extensions/types.ts:131-282` @v0.83.0; EXT-036 corrected `:124-275`). These
/// are observable host-side (tests/diagnostics) and would drive the TUI widget protocol (arch-11).
#[derive(Clone, Debug, Default)]
pub struct UiChrome {
    /// EXT-064 — the OUTER `Option` is "was `set-header` ever called"; the INNER one is pi's
    /// `factory | undefined`, so `Some(None)` is a restore-the-built-in and `Some(Some(""))` an
    /// empty CUSTOM header. Collapsing them is the very state the row was filed for.
    pub header: Option<Option<String>>,
    pub footer: Option<Option<String>>,
    pub title: Option<String>,
    /// `set-editor-text`/`paste-editor-text` writes (text, is_paste).
    pub editor_writes: Vec<(String, bool)>,
    /// `theme-set` requests.
    pub theme_sets: Vec<String>,
    /// `working-start`(Some(label)) / `working-stop`(None) toggles.
    pub working: Vec<Option<String>>,
    /// last `set-tools-expanded` value.
    pub tools_expanded: Option<bool>,
}

/// The default backend: grants nothing (no ambient authority, R-ARCH-EXT-011).
#[derive(Clone, Copy, Debug, Default)]
pub struct DenyServices;
impl HostServices for DenyServices {}

/// [CYRUP-DELTA] The holder of the session's [`HostServices`] that a native extension keeps for the
/// code that runs outside a [`HostCtx`](crate::HostCtx): a background task, a prompt hook, a
/// completion watcher. pi's factory runs once per process and rebinds its context on every
/// `session_start`; cyrup builds the replacement session first, with a `LiveHostServices` of its own,
/// and runs `NativeExtension::set_host_services` again on the SAME extension object
/// (`ExtensionHost::load_native_with_services`). A holder that kept the first backend (a `OnceLock`)
/// sent everything after `/new`, an RPC `new_session` or a second ACP `session/new` to the session that
/// had been replaced: the tool set was shaped on its registry, and a background task's completion was
/// injected into its transcript. The last bind wins, as it does for the holders that were rebindable
/// from the start.
#[derive(Default)]
pub struct HostServicesSlot {
    services: std::sync::RwLock<Option<Arc<dyn HostServices>>>,
}

impl HostServicesSlot {
    /// An empty slot: [`Self::get`] is `None` until the host binds a backend.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind the session's backend, replacing the previous one.
    pub fn bind(&self, services: Arc<dyn HostServices>) {
        // An `Option<Arc>`: a poisoned lock holds no broken invariant.
        *self
            .services
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(services);
    }

    /// The bound backend, if any.
    #[must_use]
    pub fn get(&self) -> Option<Arc<dyn HostServices>> {
        self.services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl std::fmt::Debug for HostServicesSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostServicesSlot")
            .field("bound", &self.get().is_some())
            .finish()
    }
}

/// Canned responses a [`RecordingServices`] returns for the interactive (host→user) capabilities.
#[derive(Clone, Debug)]
pub struct CannedResponses {
    pub confirm: bool,
    pub input: Option<String>,
    pub select: Option<String>,
    pub editor: Option<String>,
    pub custom: Option<String>,
    pub exec: ExecOutput,
    /// The canned answer to `http_request` (default: a bare `200` with an empty body).
    pub http_response: HttpResponse,
    /// The canned status a `http_request_stream` grant returns alongside its handle (default 200;
    /// `HttpStreamResponse.status`).
    pub http_stream_status: u16,
    /// The canned headers a `http_request_stream` grant returns alongside its handle (default empty;
    /// `HttpStreamResponse.headers`).
    pub http_stream_headers: Vec<(String, String)>,
    /// The canned chunks a `http_request_stream` grant yields in order, then EOF (`Ok(None)`).
    pub http_stream_chunks: Vec<Vec<u8>>,
    /// The canned chunks a `proc_spawn` grant yields across repeated `proc_read_stdout` calls (one
    /// chunk per call, then empty forever — an empty read is never a fabricated EOF; see
    /// [`Self::proc_exit_code`]).
    pub proc_stdout_chunks: Vec<Vec<u8>>,
    /// As [`Self::proc_stdout_chunks`], for `proc_read_stderr`.
    pub proc_stderr_chunks: Vec<Vec<u8>>,
    /// The canned answer `proc_poll_exit` returns for every spawned handle (`None` = still
    /// running, the default — a canned process never "exits" on its own).
    pub proc_exit_code: Option<i32>,
    pub current_model: Option<String>,
    pub models: Value,
    pub theme: Option<String>,
    pub themes: Value,
    pub editor_text: String,
    /// Answer returned from a guest `login` flow's `onPrompt` (Pi OAuth). `None` = cancelled.
    pub oauth_prompt: Option<String>,
    /// Id returned from a guest `login` flow's `onSelect`.
    pub oauth_select: Option<String>,
    /// Canned `ctx.isIdle()` (pi types.ts:330 @v0.83.0).
    pub is_idle: bool,
    /// Canned `ctx.hasPendingMessages()` (pi types.ts:338 @v0.83.0).
    pub has_pending_messages: bool,
    /// Canned `ctx.isProjectTrusted()` (pi types.ts:332 @v0.83.0).
    pub is_project_trusted: bool,
    /// Canned `ctx.getSystemPrompt()` (Pi types.ts:346).
    pub system_prompt: Option<String>,
    /// Canned `ctx.getSystemPromptOptions()` (pi `extensions/types.ts:355` @v0.83.0; EXT-061).
    /// `None` = no bag attached, which is what makes the caller fall back to pi's `{cwd}` default.
    pub system_prompt_options: Option<Value>,
    /// EXT-064 — whether a footer data provider is ATTACHED at all, i.e. whether
    /// [`HostServices::footer_data`] answers `Some` (default `true`, this backend being the
    /// in-crate analog of the interactive TUI's). `false` reproduces every headless mode, where pi
    /// has no `FooterDataProvider` to hand out (`interactive-mode.ts:611` @v0.87.1 is its one
    /// construction site).
    pub footer_data_attached: bool,
    /// EXT-064 — the canned `getGitBranch(): string | null`
    /// (`core/footer-data-provider.ts:126-132` @v0.87.1). `None` is upstream's "not in a repo";
    /// `Some("detached")` is its detached-HEAD answer, and it is an ordinary string here because
    /// that is what it is upstream.
    pub footer_git_branch: Option<String>,
    /// EXT-064 — the canned `getAvailableProviderCount(): number` (`:160-162`).
    pub footer_provider_count: u32,
}

impl Default for CannedResponses {
    fn default() -> Self {
        Self {
            confirm: true,
            input: Some(String::new()),
            select: Some(String::new()),
            editor: Some(String::new()),
            custom: None,
            exec: ExecOutput::default(),
            http_response: HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: Vec::new(),
            },
            http_stream_status: 200,
            http_stream_headers: Vec::new(),
            http_stream_chunks: Vec::new(),
            proc_stdout_chunks: Vec::new(),
            proc_stderr_chunks: Vec::new(),
            proc_exit_code: None,
            current_model: None,
            models: json!([]),
            theme: None,
            themes: json!([]),
            editor_text: String::new(),
            oauth_prompt: Some(String::new()),
            oauth_select: None,
            is_idle: true,
            has_pending_messages: false,
            is_project_trusted: false,
            system_prompt: None,
            system_prompt_options: None,
            footer_data_attached: true,
            footer_git_branch: None,
            footer_provider_count: 0,
        }
    }
}

/// A concrete NON-deny backend (arch-08 §3.6): it GRANTS the interactive/exec/control/append
/// capabilities, returning canned responses and RECORDING the effects. This is the in-crate analog
/// of the live cyrup-session/cyrup-tui backend the session injects at runtime — unlike
/// [`DenyServices`], it proves every capability seam end-to-end with real (observable) effects.
#[derive(Default)]
pub struct RecordingServices {
    responses: CannedResponses,
    state: Mutex<RecordingState>,
}

#[derive(Default)]
struct RecordingState {
    control_ops: Vec<ControlOp>,
    exec_calls: Vec<(String, Vec<String>)>,
    /// Whether `cancel.is_cancelled()` was already true at the moment each `exec` call reached the
    /// `HostServices` boundary, in call order — proves a `signalId` that was aborted before the call
    /// actually produced a pre-cancelled token (Pi `options.signal.aborted`, `exec.ts:66-68`), not
    /// just that the id was recorded somewhere.
    exec_call_pre_cancelled: Vec<bool>,
    /// The `(message, kind)` of each fire-and-forget `notify` call, in call order — proves the WIT
    /// `ui.notify` import reaches `HostServices::notify`, not just `GuestState`'s own bookkeeping.
    notify_calls: Vec<(String, NotifyKind)>,
    /// The `(key, text)` of each fire-and-forget `set_status` call, in call order — the same live
    /// proof as `notify_calls`, for the WIT `ui.set-status` import.
    set_status_calls: Vec<(String, Option<String>)>,
    /// EXT-064 — the AUTHORITATIVE extension-status map behind `footer_data`, the analog of pi's
    /// `FooterDataProvider.extensionStatuses`. Written by `set_status` at the same synchronous
    /// point `set_status_calls` is, because upstream's is
    /// (`interactive-mode.ts:2204` @v0.87.1 binds `setStatus` straight to `setExtensionStatus`) —
    /// so a guest that calls `set-status` and then `footer-data` in ONE command sees its own
    /// write. `set_status_calls` is the call LOG and keeps every call including deletions; this is
    /// the resulting STATE, in which `text: None` deletes (`core/footer-data-provider.ts:146-152`).
    footer_extension_statuses: BTreeMap<String, String>,
    /// EXT-064 — how many times `footer_data` reached this backend. Zero for a guest the host
    /// refused at the `capabilities.ui` gate, which is what separates "the host said no" from
    /// "the backend answered None".
    footer_data_reads: usize,
    /// The `message` body of each `confirm` call (L4 review §2.6), in call order.
    confirm_messages: Vec<String>,
    /// The `placeholder` of each `input` call (L4 review §2.7), in call order.
    input_placeholders: Vec<Option<String>>,
    /// Requests recorded via `http_request`/`http_request_stream`.
    http_requests: Vec<HttpRequest>,
    /// Open streaming grants: handle -> cursor into `responses.http_stream_chunks`.
    http_streams: HashMap<u32, usize>,
    next_http_stream_handle: u32,
    /// `(cmd, args)` of each `proc_spawn` grant.
    proc_spawns: Vec<(String, Vec<String>)>,
    /// The `cwd` each `proc_spawn` grant actually received, in call order — used to prove the raw
    /// guest string reaching the WIT boundary was resolved (`~`/`${VAR}` etc.) before it got here.
    proc_spawn_cwds: Vec<Option<PathBuf>>,
    /// `(handle, data)` of each `proc_write_stdin` call.
    proc_writes: Vec<(u32, Vec<u8>)>,
    /// Handles `proc_kill` was called on.
    proc_kills: Vec<u32>,
    next_proc_handle: u32,
    /// Open spawn grants: handle -> cursor into `responses.proc_stdout_chunks`/`proc_stderr_chunks`.
    proc_stdout_cursors: HashMap<u32, usize>,
    proc_stderr_cursors: HashMap<u32, usize>,
    entries: Vec<(String, Value)>,
    next_entry: u64,
    /// The last session name set via `set_session_name` (Pi `setSessionName`).
    session_name: Option<String>,
    /// The `(entry_id, label)` pairs set via `set_label` (Pi `setLabel`).
    labels: Vec<(String, String)>,
}

impl RecordingServices {
    pub fn new(responses: CannedResponses) -> Self {
        Self {
            responses,
            state: Mutex::new(RecordingState::default()),
        }
    }

    /// The control ops requested via the `control` import (command tier).
    pub fn control_ops(&self) -> Vec<ControlOp> {
        self.state
            .lock()
            .map(|g| g.control_ops.clone())
            .unwrap_or_default()
    }

    /// The `(cmd, args)` of each capability-scoped `exec.run`.
    pub fn exec_calls(&self) -> Vec<(String, Vec<String>)> {
        self.state
            .lock()
            .map(|g| g.exec_calls.clone())
            .unwrap_or_default()
    }

    /// Whether `cancel.is_cancelled()` was already true when each `exec` call arrived, in call order.
    pub fn exec_call_pre_cancelled(&self) -> Vec<bool> {
        self.state
            .lock()
            .map(|g| g.exec_call_pre_cancelled.clone())
            .unwrap_or_default()
    }

    /// The requests recorded via `http_request`/`http_request_stream`.
    pub fn http_requests(&self) -> Vec<HttpRequest> {
        self.state
            .lock()
            .map(|g| g.http_requests.clone())
            .unwrap_or_default()
    }

    /// The `(cmd, args)` of each `proc_spawn` grant.
    pub fn proc_spawns(&self) -> Vec<(String, Vec<String>)> {
        self.state
            .lock()
            .map(|g| g.proc_spawns.clone())
            .unwrap_or_default()
    }

    /// The `cwd` each `proc_spawn` grant actually received, in call order.
    pub fn proc_spawn_cwds(&self) -> Vec<Option<PathBuf>> {
        self.state
            .lock()
            .map(|g| g.proc_spawn_cwds.clone())
            .unwrap_or_default()
    }

    /// The `(handle, data)` of each `proc_write_stdin` call.
    pub fn proc_writes(&self) -> Vec<(u32, Vec<u8>)> {
        self.state
            .lock()
            .map(|g| g.proc_writes.clone())
            .unwrap_or_default()
    }

    /// The handles `proc_kill` was called on.
    pub fn proc_kills(&self) -> Vec<u32> {
        self.state
            .lock()
            .map(|g| g.proc_kills.clone())
            .unwrap_or_default()
    }

    /// The persisted custom entries (R-08-026).
    pub fn entries_persisted(&self) -> Vec<(String, Value)> {
        self.state
            .lock()
            .map(|g| g.entries.clone())
            .unwrap_or_default()
    }

    /// The `(entry_id, label)` pairs set via `set_label` (Pi `setLabel`).
    pub fn labels_set(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .map(|g| g.labels.clone())
            .unwrap_or_default()
    }

    /// The `(message, kind)` of each fire-and-forget `notify` call the `HostServices` boundary
    /// itself observed, in call order.
    pub fn notify_calls(&self) -> Vec<(String, NotifyKind)> {
        self.state
            .lock()
            .map(|g| g.notify_calls.clone())
            .unwrap_or_default()
    }

    /// The `(key, text)` of each fire-and-forget `set_status` call the `HostServices` boundary
    /// itself observed, in call order.
    pub fn set_status_calls(&self) -> Vec<(String, Option<String>)> {
        self.state
            .lock()
            .map(|g| g.set_status_calls.clone())
            .unwrap_or_default()
    }

    /// EXT-064 — how many times `footer_data` reached this backend. A guest denied `capabilities.ui`
    /// must leave this at ZERO: that is the difference between the host refusing at the gate and
    /// the backend merely having nothing to report.
    pub fn footer_data_reads(&self) -> usize {
        self.state.lock().map(|g| g.footer_data_reads).unwrap_or(0)
    }

    /// The `message` body of each `confirm` call, in call order (L4 review §2.6 live proof: a guest
    /// `confirm_with(title, message, ..)` call's `message` reaches the host distinct from `title`).
    pub fn confirm_messages(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|g| g.confirm_messages.clone())
            .unwrap_or_default()
    }

    /// The `placeholder` of each `input` call, in call order (L4 review §2.7 live proof: a guest
    /// `input_with(title, placeholder, ..)` call's `placeholder` reaches the host).
    pub fn input_placeholders(&self) -> Vec<Option<String>> {
        self.state
            .lock()
            .map(|g| g.input_placeholders.clone())
            .unwrap_or_default()
    }
}

impl HostServices for RecordingServices {
    fn notify(&self, message: &str, kind: NotifyKind) {
        if let Ok(mut g) = self.state.lock() {
            g.notify_calls.push((message.to_string(), kind));
        }
    }
    fn set_status(&self, key: &str, text: Option<&str>) {
        if let Ok(mut g) = self.state.lock() {
            g.set_status_calls
                .push((key.to_string(), text.map(str::to_string)));
            // EXT-064 — and the provider map, synchronously, exactly as `LiveHostServices` does and
            // for the same reason: pi's `setStatus` is bound straight to
            // `footerDataProvider.setExtensionStatus(key, text)` (`interactive-mode.ts:2204`
            // @v0.87.1), so the write lands before the call returns. `None` deletes the key and any
            // `Some` — the empty string included — stores it, which is where upstream draws the
            // line (`core/footer-data-provider.ts:146-152`).
            match text {
                Some(text) => {
                    g.footer_extension_statuses
                        .insert(key.to_string(), text.to_string());
                }
                None => {
                    g.footer_extension_statuses.remove(key);
                }
            }
        }
    }

    /// EXT-064 — pi's `ReadonlyFooterDataProvider` (`core/footer-data-provider.ts:385-388`
    /// @v0.87.1) as the json object the WIT import promises, composed from the canned branch and
    /// provider count plus the LIVE status map `set_status` above maintains.
    fn footer_data(&self) -> Option<String> {
        let mut g = self.state.lock().ok()?;
        g.footer_data_reads += 1;
        if !self.responses.footer_data_attached {
            return None;
        }
        Some(
            json!({
                "gitBranch": self.responses.footer_git_branch,
                "extensionStatuses": g.footer_extension_statuses,
                "availableProviderCount": self.responses.footer_provider_count,
            })
            .to_string(),
        )
    }

    fn confirm(&self, _prompt: &str, message: &str, _opts: &DialogOptions) -> bool {
        if let Ok(mut g) = self.state.lock() {
            g.confirm_messages.push(message.to_string());
        }
        self.responses.confirm
    }
    fn input(
        &self,
        _prompt: &str,
        placeholder: Option<&str>,
        _opts: &DialogOptions,
    ) -> Option<String> {
        if let Ok(mut g) = self.state.lock() {
            g.input_placeholders.push(placeholder.map(str::to_string));
        }
        self.responses.input.clone()
    }
    fn select(&self, _prompt: &str, _options: &Value, _opts: &DialogOptions) -> Option<String> {
        self.responses.select.clone()
    }
    fn oauth_prompt(
        &self,
        _message: &str,
        _placeholder: Option<&str>,
        _allow_empty: bool,
    ) -> Result<String, String> {
        self.responses
            .oauth_prompt
            .clone()
            .ok_or_else(|| "oauth prompt cancelled".into())
    }
    fn oauth_select(&self, _message: &str, _options: &Value) -> Option<String> {
        self.responses.oauth_select.clone()
    }
    fn editor(&self, _title: &str, _initial: &str) -> Option<String> {
        self.responses.editor.clone()
    }
    fn custom(&self, _spec: &Value) -> Option<String> {
        self.responses.custom.clone()
    }
    fn editor_text(&self) -> String {
        self.responses.editor_text.clone()
    }
    fn theme(&self) -> Option<String> {
        self.responses.theme.clone()
    }
    fn theme_list(&self) -> Value {
        self.responses.themes.clone()
    }
    fn set_theme(&self, _name: &str) -> Result<(), String> {
        Ok(())
    }
    fn models(&self) -> Value {
        self.responses.models.clone()
    }
    fn current_model(&self) -> Option<String> {
        self.responses.current_model.clone()
    }
    fn exec(
        &self,
        cmd: &str,
        args: &[String],
        _opts: &Value,
        cancel: CancelToken,
    ) -> Result<ExecOutput, String> {
        if let Ok(mut g) = self.state.lock() {
            g.exec_calls.push((cmd.to_string(), args.to_vec()));
            g.exec_call_pre_cancelled.push(cancel.is_cancelled());
        }
        Ok(self.responses.exec.clone())
    }
    fn http_request(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        if let Ok(mut g) = self.state.lock() {
            g.http_requests.push(req.clone());
        }
        Ok(self.responses.http_response.clone())
    }
    fn http_request_stream(&self, req: &HttpRequest) -> Result<HttpStreamResponse, String> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| "recording lock poisoned".to_string())?;
        g.http_requests.push(req.clone());
        let handle = g.next_http_stream_handle;
        g.next_http_stream_handle += 1;
        g.http_streams.insert(handle, 0);
        Ok(HttpStreamResponse {
            handle,
            status: self.responses.http_stream_status,
            headers: self.responses.http_stream_headers.clone(),
        })
    }
    fn http_poll_stream_chunk(&self, handle: u32) -> Result<Option<Vec<u8>>, String> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| "recording lock poisoned".to_string())?;
        let cursor = g
            .http_streams
            .get_mut(&handle)
            .ok_or_else(|| format!("no open http stream for handle {handle}"))?;
        match self.responses.http_stream_chunks.get(*cursor) {
            Some(chunk) => {
                let chunk = chunk.clone();
                *cursor += 1;
                Ok(Some(chunk))
            }
            None => Ok(None),
        }
    }
    fn http_close_stream(&self, handle: u32) {
        if let Ok(mut g) = self.state.lock() {
            g.http_streams.remove(&handle);
        }
    }
    fn proc_spawn(&self, spec: &ProcSpawnSpec) -> Result<u32, String> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| "recording lock poisoned".to_string())?;
        g.proc_spawns.push((spec.cmd.clone(), spec.args.clone()));
        g.proc_spawn_cwds.push(spec.cwd.clone());
        let handle = g.next_proc_handle;
        g.next_proc_handle += 1;
        g.proc_stdout_cursors.insert(handle, 0);
        g.proc_stderr_cursors.insert(handle, 0);
        Ok(handle)
    }
    fn proc_write_stdin(&self, handle: u32, data: &[u8]) -> Result<u32, String> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| "recording lock poisoned".to_string())?;
        g.proc_writes.push((handle, data.to_vec()));
        Ok(u32::try_from(data.len()).unwrap_or(u32::MAX))
    }
    fn proc_read_stdout(&self, handle: u32, _max_bytes: u32) -> Result<Vec<u8>, String> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| "recording lock poisoned".to_string())?;
        let cursor = g
            .proc_stdout_cursors
            .get_mut(&handle)
            .ok_or_else(|| format!("no live process for handle {handle}"))?;
        Ok(match self.responses.proc_stdout_chunks.get(*cursor) {
            Some(chunk) => {
                let chunk = chunk.clone();
                *cursor += 1;
                chunk
            }
            None => Vec::new(),
        })
    }
    fn proc_read_stderr(&self, handle: u32, _max_bytes: u32) -> Result<Vec<u8>, String> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| "recording lock poisoned".to_string())?;
        let cursor = g
            .proc_stderr_cursors
            .get_mut(&handle)
            .ok_or_else(|| format!("no live process for handle {handle}"))?;
        Ok(match self.responses.proc_stderr_chunks.get(*cursor) {
            Some(chunk) => {
                let chunk = chunk.clone();
                *cursor += 1;
                chunk
            }
            None => Vec::new(),
        })
    }
    fn proc_poll_exit(&self, _handle: u32) -> Option<i32> {
        self.responses.proc_exit_code
    }
    fn proc_kill(&self, handle: u32) -> Result<(), String> {
        if let Ok(mut g) = self.state.lock() {
            g.proc_kills.push(handle);
        }
        Ok(())
    }
    fn control(&self, op: ControlOp) -> Result<(), String> {
        if let Ok(mut g) = self.state.lock() {
            g.control_ops.push(op);
        }
        Ok(())
    }
    fn is_idle(&self) -> bool {
        self.responses.is_idle
    }
    fn has_pending_messages(&self) -> bool {
        self.responses.has_pending_messages
    }
    fn is_project_trusted(&self) -> bool {
        self.responses.is_project_trusted
    }
    fn system_prompt(&self) -> Option<String> {
        self.responses.system_prompt.clone()
    }
    fn system_prompt_options(&self) -> Option<Value> {
        self.responses.system_prompt_options.clone()
    }
    fn append_entry(&self, custom_type: &str, data: &Value) -> Result<String, String> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| "recording lock poisoned".to_string())?;
        g.next_entry += 1;
        let id = format!("entry-{}", g.next_entry);
        g.entries.push((custom_type.to_string(), data.clone()));
        Ok(id)
    }
    fn session_name(&self) -> Option<String> {
        // Read back whatever `set_session_name` last recorded (proves the rename round-trips).
        self.state.lock().ok().and_then(|g| g.session_name.clone())
    }
    fn set_session_name(&self, name: &str) {
        if let Ok(mut g) = self.state.lock() {
            g.session_name = Some(name.to_string());
        }
    }
    fn set_label(&self, entry_id: &str, label: Option<&str>) {
        if let Ok(mut g) = self.state.lock() {
            // EXT-046: a `None` clear is recorded as an EMPTY string so a test can tell "cleared"
            // from "never touched" (the pair is absent) — the RecordingServices analog of
            // `append_label(id, None)`.
            g.labels
                .push((entry_id.to_string(), label.unwrap_or_default().to_string()));
        }
    }
}

/// Capability-scoped filesystem roots for the `ext-fs` import (preopened dirs; no ambient fs).
///
/// EXT-054/EXT-055: the roots come from the extension's own `capabilities.fs` declaration
/// (`["read:.", "write:.cyrup/todo"]`, [`crate::manifest::Capabilities::parse_fs_grants`]), resolved
/// against the host's project cwd by [`Self::from_grants`] and handed to the guest's
/// [`GuestState`] as DATA. No grants at all => every `ext-fs` call is refused, naming the manifest
/// key that would have granted it. The single-root [`Self::single`]/`GuestState::with_fs` shape is
/// kept for host-internal loads that have no manifest.
#[derive(Clone, Debug, Default)]
pub struct FsCaps {
    /// What a guest-supplied relative path is resolved against. `None` => no fs access at all.
    base: Option<PathBuf>,
    /// Granted subtrees (absolute, under `base`) and whether each permits writes, in declaration
    /// order. Empty => all fs access denied.
    grants: Vec<(PathBuf, bool)>,
}

impl FsCaps {
    /// One read+write root — the pre-EXT-055 shape, kept for host-internal loads with no manifest.
    /// Guest paths resolve directly under `root`, exactly as `FsCaps { root: Some(..) }` did.
    pub fn single(root: PathBuf) -> Self {
        Self {
            base: Some(root.clone()),
            grants: vec![(root, true)],
        }
    }

    /// Build from parsed manifest grants (EXT-054/EXT-055). Guest paths are addressed relative to
    /// `base` — the host's project cwd, [`crate::HostConfig::cwd`] — and each grant authorizes a
    /// subtree of it, so the manifest example `["read:.", "write:.cyrup/todo"]` means exactly what
    /// it reads as: inspect the project, write only inside `.cyrup/todo`. `base` is joined, not
    /// canonicalized: the grant is already proven relative and `..`-free by
    /// [`crate::manifest::Capabilities::parse_fs_grants`], and canonicalizing would fail for a
    /// granted directory the extension is expected to CREATE.
    pub fn from_grants(base: &std::path::Path, grants: &[crate::manifest::FsGrant]) -> Self {
        if grants.is_empty() {
            return Self::default();
        }
        Self {
            base: Some(base.to_path_buf()),
            grants: grants
                .iter()
                .map(|g| (base.join(&g.path), g.write))
                .collect(),
        }
    }

    /// Whether any root is granted at all.
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    /// Resolve `path` for READING under some granted root, rejecting escapes (`..`). Returns the
    /// absolute path or an error string surfaced to the guest as a WIT `result` error (never a host
    /// panic). A `write:` grant implies read on the same subtree.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        self.resolve_mode(path, false)
    }

    /// Resolve `path` for WRITING: only a `write:` grant qualifies, so a `read:`-only extension gets
    /// a typed refusal instead of silently mutating the tree it was granted to inspect.
    pub fn resolve_write(&self, path: &str) -> Result<PathBuf, String> {
        self.resolve_mode(path, true)
    }

    fn resolve_mode(&self, path: &str, need_write: bool) -> Result<PathBuf, String> {
        let Some(base) = self.base.as_ref() else {
            return Err(
                "filesystem capability not granted: `extension.json` declares no `capabilities.fs` \
                 entry (e.g. \"read:.\" or \"write:.cyrup/todo\")"
                    .into(),
            );
        };
        let candidate = PathBuf::from(path);
        // Reject absolute paths and parent-dir escapes (capability scoping, R-ARCH-EXT-011).
        if candidate.is_absolute()
            || candidate
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("path `{path}` escapes the granted capability root"));
        }
        let resolved = base.join(&candidate);
        let allowed = self
            .grants
            .iter()
            .any(|(root, write)| (*write || !need_write) && resolved.starts_with(root));
        if allowed {
            Ok(resolved)
        } else if need_write {
            Err(format!(
                "path `{path}` is not inside a `write:` grant in `capabilities.fs`"
            ))
        } else {
            Err(format!(
                "path `{path}` is not inside any `capabilities.fs` grant"
            ))
        }
    }
}

/// The host-owned inter-extension event bus. MOVED to [`crate::bus`] (EXT-018): it used to live
/// here, inside the `wasm-host` feature gate, which is why the three extensions cyrup ships — all
/// natives — had no `pi.events` at all. Re-exported from this module so existing `crate::host::`
/// paths keep working.
pub use crate::bus::SharedBus;

/// The `before_provider_request` / `after_provider_response` reductions, reachable from inside a
/// guest's `provider-stream` imports (EXT-052).
///
/// pi makes these a HARD contract on `ProviderConfig.streamSimple`
/// (`extensions/types.ts:1452-1457` @v0.84.1): "Implementations must invoke `options.onPayload`
/// before sending the provider request and use any returned replacement payload. They must invoke
/// `options.onResponse` after receiving the response and before consuming its body, matching
/// built-in providers." Without them every request an extension-supplied provider makes is
/// invisible to every other extension — a redaction or audit extension silently stops working the
/// moment the user switches to that provider.
///
/// CYRUP-DELTA: the reduction SKIPS the calling guest. Upstream runs every subscribed handler,
/// including the provider extension's own, because it is all one JS process. Here the caller is
/// suspended inside its own single-instance wasmtime `Store`; re-entering it would deadlock on the
/// store mutex rather than fail. `from` is the calling extension, excluded for exactly that reason.
#[async_trait::async_trait]
pub trait ProviderReduction: Send + Sync {
    /// Reduce the outbound payload through `before_provider_request`, excluding `from`. Returns
    /// the replacement when a handler mutated it, `None` when nothing changed (pi's "use any
    /// returned replacement payload").
    async fn before_provider_request(&self, from: &ExtensionId, payload: Value) -> Option<Value>;
    /// Dispatch `after_provider_response`, excluding `from`. Notify-only.
    async fn after_provider_response(&self, from: &ExtensionId, status: u32, headers: Value);
}

/// The guest tool call executing on an instance (see [`GuestState::bind_tool_call`]).
struct InFlightToolCall {
    call_id: ToolCallId,
    /// What `host-tool.execute-tool` / `callable-tools` act through; `None` when the call runs with
    /// no session to run nested calls (a host without a runner attached).
    context: Option<ExtensionToolContext>,
}

/// Why a guest's `host-tool.execute-tool` or `callable-tools` could not be served at all. A tool
/// that FAILED is never one of these: it comes back as an outcome with `isError` set.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NestedImportRefusal {
    /// The `call-id` the guest passed is not the tool call executing on this instance — a guest
    /// can only call tools on behalf of its own call in flight.
    #[error("call-id `{0}` is not the tool call in flight on this extension")]
    NotInFlight(String),
    /// The call runs with no session attached, so there is nothing to run a nested call (pi: the
    /// tool's `ctx` is `undefined`).
    #[error("no session is attached, so a tool cannot call tools")]
    NoSession,
    /// `args-json` is not JSON.
    #[error("args-json is not valid JSON: {0}")]
    BadArguments(String),
}

/// Host-side state backing one loaded WASM extension's imports (arch-08 §3.5/§3.6). Shared (via
/// `Arc`) between the extension's `Store<HostState>` (so the import Host impls reach it) and the
/// [`crate::host::LiveExtension`] handle (so the loader reads back what `init` registered).
pub struct GuestState {
    pub owner: ExtensionId,
    pub registry: Arc<ExtensionRegistry>,
    pub services: Arc<dyn HostServices>,
    pub fs: FsCaps,
    /// The extension's declared capability grant, copied in as DATA at load time (EXT-054). The
    /// guest cannot reach it and cannot change it; the host reads it in `host/live.rs` before every
    /// `exec`/`proc`/`http-client`/`ui` import runs. Defaults to
    /// [`Capabilities::host_granted`] so a standalone [`GuestState`] (unit tests, the host's own
    /// manifest-less [`crate::ExtensionHost::load_wasm`]) behaves as it did before EXT-054 — every
    /// DISCOVERED extension is narrowed by its own `extension.json` instead.
    caps: Capabilities,
    /// The host's project cwd, copied in as DATA at load time — pi `ctx.cwd`
    /// (`extensions/types.ts:315` @v0.83.0), which sits on the BASE `ExtensionContext` beside
    /// `mode` (:311) and `hasUI` (:313). Backs the `ctx-state.get-cwd` import (EXT-044). Defaults
    /// to the process cwd for a standalone [`GuestState`], exactly as [`crate::HostConfig`] does.
    cwd: PathBuf,
    /// The provider-hook reduction the host installs at load time (EXT-052). `None` on a standalone
    /// [`GuestState`] — then `provider-stream.on-payload` returns no replacement and `on-response`
    /// is dropped, the same degradation every other unattached-backend capability takes.
    provider_reduction: Option<Arc<dyn ProviderReduction>>,
    /// The host's run mode + dialog-capability, i.e. Pi's `ctx.mode` / `ctx.hasUI` base-context
    /// FIELDS (extensions/types.ts:311,313). Unlike the `ctx-state` values above these are not
    /// session state — they are fixed host configuration, so they are copied in from
    /// [`crate::HostConfig`] at load time rather than read off [`HostServices`], exactly as the
    /// native path copies them into `HostCtx` (`native.rs:91-92`). Defaults match
    /// `HostConfig::default()` (`tui` + UI available) so a standalone `GuestState` is not silently
    /// claiming a headless host.
    mode: ExtMode,
    has_ui: bool,
    /// The current dispatch tier; control ops are legal only at [`CtxTier::Command`] (R-08-008).
    tier: Mutex<CtxTier>,
    /// Subscriptions declared via the `subscribe` import. Read LIVE by
    /// `<LiveExtension as Extension>::subscriptions` on every dispatch, so a `subscribe` from a
    /// live handler is honoured on the next event (EXT-058) — never snapshotted after `init`.
    subs: Mutex<Subscriptions>,
    /// The host-wide UI-prompt window this guest's `ui.*` prompts open (EXT-075). `None` for a
    /// guest built outside an [`crate::ExtensionHost`] (tests), which then emits nothing.
    ui_prompts: Option<Arc<crate::ui_prompt::UiPromptTracker>>,
    /// Flags registered via `register-flag` (name -> spec JSON).
    flags: Mutex<HashMap<String, Value>>,
    /// Autocomplete providers added via `add-autocomplete` (command names).
    autocomplete: Mutex<Vec<String>>,
    /// Message renderers registered via `register-message-renderer` (custom types).
    renderers: Mutex<Vec<String>>,
    /// `ui.notify` log — observable host effect (used by tests + diagnostics). Each entry carries
    /// the Pi `type` severity (`info`|`warning`|`error`, types.ts:142 @v0.83.0).
    notifications: Mutex<Vec<(String, NotifyKind)>>,
    /// `ui.set-status` log: keyed status segments (Pi `setStatus(key, text?)`, types.ts:148 @v0.83.0). A
    /// `None` text clears that key (Pi `setStatus(key, undefined)`).
    statuses: Mutex<Vec<(String, Option<String>)>>,
    /// `ui.set-widget` calls in pi's `(key, content, placement)` shape (EXT-047).
    widgets: Mutex<Vec<WidgetEffect>>,
    /// Extended UI chrome effects (header/footer/title/editor/theme/working/tools-expanded).
    chrome: Mutex<UiChrome>,
    /// `bus.emit` topics + payloads this guest emitted (R-08-029). A per-guest observability log kept
    /// for tests/diagnostics; the ACTUAL cross-extension fan-out goes through the shared [`Self::bus`]
    /// (gap-08 §5.3) — this log is no longer the delivery mechanism, only a record of what THIS guest
    /// sent.
    bus_emits: Mutex<Vec<(String, Value)>>,
    /// The model streams this guest opened through `models.stream` / `models.stream-simple`
    /// (EXT-086). Per guest, so a handle is meaningless to any other extension. Its streams are
    /// stopped when this state drops, when the guest traps, and when the host drops — see
    /// [`crate::host::model_calls::ModelStreams`] for why the last needs saying.
    model_streams: crate::host::model_calls::ModelStreams,
    /// The host-owned inter-extension event bus (Pi's single `createEventBus()` instance,
    /// event-bus.ts:12-32). Shared across every loaded guest by [`crate::ExtensionHost`]; a standalone
    /// [`GuestState`] (unit tests) gets a fresh isolated bus. `bus.subscribe`/`bus.emit` route here so
    /// a published event reaches OTHER guests' subscribed handlers (gap-08 §5.3).
    bus: Arc<SharedBus>,
    /// `host-tool.emit-update` chunks emitted during a guest tool's `execute` (call_id, chunk).
    /// Drained to the runtime `ToolUpdateSink` after the execute call settles (Pi `onUpdate`).
    /// Drain BY `call-id` ([`GuestState::take_tool_updates_for`]) and clear on every non-replaying
    /// exit ([`GuestState::clear_tool_updates`]) — this queue is instance-scoped while upstream's
    /// `onUpdate` is call-scoped by the language, so an undrained chunk is a cross-call leak
    /// (EXT-M06).
    tool_updates: Mutex<Vec<(String, Value)>>,
    /// Count of stacked global autocomplete providers (Pi addAutocompleteProvider, host gap #3).
    autocomplete_providers: Mutex<u32>,
    /// OAuth login-flow callbacks the guest invoked during `provider-login` (observable host-side).
    oauth_events: Mutex<Vec<OAuthEvent>>,
    /// `provider-stream.emit-event` events pushed during a guest `streamSimple` (stream_id, event).
    stream_events: Mutex<Vec<(String, Value)>>,
    /// The active-tool restriction set via `ext-tools.set-active-tools` (Pi `setActiveTools`).
    active_tools_restriction: Mutex<Option<Vec<String>>>,
    /// `Some(reason)` once this instance's context has been invalidated (pi's
    /// `runtime.state.staleMessage`, `extensions/loader.ts:177` @v0.84.1). See
    /// [`GuestState::invalidate`].
    stale: Mutex<Option<String>>,
    /// Every `proc.spawn` handle minted FOR THIS GUEST, and every `http-client.request-stream`
    /// handle likewise. See [`GuestState::own_proc_handle`] for why per-guest ownership is
    /// load-bearing rather than bookkeeping.
    proc_handles: Mutex<HashSet<u32>>,
    stream_handles: Mutex<HashSet<u32>>,
    /// Named abort signals dismissed via `ui.abort-signal` (Pi `ExtensionUIDialogOptions.signal`,
    /// sdk gap #2): a dialog opened carrying an aborted signal id returns cancelled; a tool whose
    /// `call-id` matches polls `is-cancelled` true (Pi `ToolDefinition.execute` `signal`, sdk gap #1).
    aborted_signals: Mutex<HashSet<String>>,
    /// The `CancelToken` of the currently-executing guest tool, backing the `host-tool.is-cancelled`
    /// poll (Pi `signal` param). Set before `execute-tool`, cleared after (sdk gap #1).
    tool_cancel: Mutex<Option<CancelToken>>,
    /// The guest tool call executing on this instance, and the context its `host-tool.execute-tool`
    /// and `callable-tools` imports act through ([`InFlightToolCall`]). One call at a time can be in
    /// flight (the instance lock is held for its whole duration), which is what makes binding by
    /// `call-id` enough; set by `LiveExtension::execute_tool` after it holds that lock, and cleared
    /// by its guard on every exit path.
    tool_call_in_flight: Mutex<Option<InFlightToolCall>>,
    /// `host-bash.emit-bash-output` chunks emitted during a guest bash backend's
    /// `bash-operations-exec` — pi's `onData: (data: Buffer) => void`
    /// (`core/tools/bash.ts:75` @v0.84.4). RAW bytes, combined stdout+stderr, keyed by the
    /// `call-id` the host passed in.
    ///
    /// Instance-scoped for the same reason [`GuestState::tool_updates`] is, and drained by the same
    /// rule ([`GuestState::take_bash_output_for`], cleared on every non-replaying exit): the
    /// Component Model cannot carry pi's per-call closure, so the chunk needs a key to be
    /// attributable at all (EXT-M06).
    bash_output: Mutex<Vec<(String, Vec<u8>)>>,
    /// The `call-id` + `CancelToken` of the currently-executing guest bash command, backing the
    /// `host-bash.is-bash-cancelled` poll — pi's `signal?: AbortSignal`
    /// (`core/tools/bash.ts:76` @v0.84.4). Set before `bash-operations-exec`, cleared after.
    bash_cancel: Mutex<Option<(String, CancelToken)>>,
    /// The `route-id` + `CancelToken` of the virtual-model route currently running on this
    /// instance, backing the `host-router.is-route-cancelled` poll — pi's
    /// `ModelRouteRequest.signal?: AbortSignal` (`core/virtual-models.ts:69` @v1.0.4). Set before
    /// `events.route-model`, cleared by `RouteCallBinding`'s `Drop` on every
    /// exit path.
    ///
    /// A SEPARATE slot from [`Self::tool_cancel`] on purpose: that one is cleared by
    /// `ToolCallBinding`'s `Drop`, so a route sharing it would have its token torn down by an
    /// unrelated tool call's unwind.
    route_cancel: Mutex<Option<(String, CancelToken)>>,
    /// The host's live-guest routing table, as a [`std::sync::Weak`]. `None` for a standalone
    /// `GuestState` (unit tests, a host built without the facade), which then has no instance to
    /// route back into.
    ///
    /// Needed because the registration import runs INSIDE `init`, at which point
    /// `Arc<LiveExtension>` does not exist yet (`facade.rs`'s `load_wasm_body` inserts into `live`
    /// only after `LiveExtension::load` has returned), so a
    /// [`crate::host::GuestModelRouter`] cannot capture the instance at registration time and
    /// resolves it per `route()` call instead. See [`crate::facade::LiveMap`] for why it is `Weak`.
    #[cfg(feature = "wasm-host")]
    live: Option<std::sync::Weak<crate::facade::LiveMap>>,
    /// `withSession` callback ids the guest scheduled via a `control.*` op carrying a
    /// `withSessionCallbackId`; the host invokes the `with-session` export for each after the command
    /// body returns (Pi `finishSessionReplacement`, agent-session-runtime.ts:184; sdk gap #3).
    pending_with_session: Mutex<Vec<String>>,
    /// Wall-clock ESTIMATE of when the currently-armed `wasmtime::Store::set_epoch_deadline` will be
    /// reached — our own mirror of wasmtime's epoch bookkeeping, since `Store`/`Engine` expose NO
    /// public getter for either the live epoch counter or the armed deadline (verified against
    /// wasmtime 46.0.1's `store.rs`/`engine.rs`: `current_epoch`/`get_epoch_deadline` are both
    /// `pub(crate)`). Computed as `Instant::now() + ticks * epoch::DEFAULT_TICK` and (re)armed by
    /// [`Self::arm_epoch_deadline_estimate`] every time the host calls `set_epoch_deadline` — see
    /// [`Self::take_dialog_extra_ticks`]'s doc for why this is needed to compute forgiveness
    /// correctly instead of doubling it.
    deadline_estimate: Mutex<Option<std::time::Instant>>,
    /// Wall-clock instant the FIRST `ui.{confirm,select,input,editor}` call in the current
    /// forgiveness batch began blocking (`None` between batches) — anchors the "how much budget was
    /// still unused when the guest chose to block" computation to when it ACTUALLY stopped consuming
    /// budget, not to whichever (possibly later, if several dialogs chain back-to-back with no
    /// intervening checkpoint) dialog happened to resolve last. Set by [`Self::note_dialog_wait`],
    /// consumed + reset by [`Self::take_dialog_extra_ticks`] — and ALSO reset by every fresh dispatch
    /// boundary via [`Self::arm_epoch_deadline_estimate`], so a dialog that resolved quickly (never
    /// tripping `epoch_deadline_callback`, so `take_dialog_extra_ticks` never ran) can't leave a stale
    /// anchor that a LATER, unrelated dispatch's genuine runaway would exploit for outsized forgiveness.
    first_wait_started: Mutex<Option<std::time::Instant>>,
    /// Wall-clock instant [`Self::note_dialog_wait`] most recently confirmed a dialog call had JUST
    /// returned (`None` between batches). This closes the SAME-dispatch sibling of the stale-anchor
    /// bug `first_wait_started`'s doc describes for the CROSS-dispatch case: a dialog that resolves
    /// comfortably inside its OWN budget leaves `first_wait_started` set (no dispatch boundary and no
    /// `epoch_deadline_callback` have run yet to clear it) — if the guest then burns cpu on wholly
    /// UNRELATED work for the rest of the SAME dispatch with no further host call at all, the eventual
    /// trap would read that ancient timestamp as "still owed" and grant forgiveness computed from a
    /// wait that already finished, potentially re-granting close to a full fresh budget for zero
    /// actual waiting. A genuinely live back-to-back dialog batch (several `ui.*` calls chained with
    /// no intervening checkpoint — [`Self::first_wait_started`]'s doc) keeps this touched on every
    /// call, so the gap [`Self::take_dialog_extra_ticks`] observes between the last touch and "now"
    /// stays near-zero (just scheduler/checkpoint latency); only an anchor left stale by real,
    /// untracked cpu execution opens up a gap wider than [`STALE_WAIT_TOUCH_GAP`].
    last_wait_touch: Mutex<Option<std::time::Instant>>,
}

/// Notification severity (Pi `notify` `type`: `"info" | "warning" | "error"`, types.ts:142 @v0.83.0).
/// `info` is Pi's default when the guest omits the argument.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotifyKind {
    #[default]
    Info,
    Warning,
    Error,
}

/// Where an extension widget is drawn (Pi `WidgetPlacement = "aboveEditor" | "belowEditor"`,
/// `extensions/types.ts:104` @v0.83.0). `AboveEditor` is upstream's default
/// (`ExtensionWidgetOptions.placement`, `:107-110`: "Defaults to \"aboveEditor\"").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WidgetPlacement {
    #[default]
    AboveEditor,
    BelowEditor,
}

impl WidgetPlacement {
    /// Parse pi's `ExtensionWidgetOptions` bag. An absent, malformed or unknown `placement` falls
    /// back to the documented default rather than erroring — upstream's optional field.
    pub fn from_opts(opts: &Value) -> Self {
        match opts.get("placement").and_then(Value::as_str) {
            Some("belowEditor") => Self::BelowEditor,
            _ => Self::AboveEditor,
        }
    }

    /// The upstream wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AboveEditor => "aboveEditor",
            Self::BelowEditor => "belowEditor",
        }
    }
}

/// One recorded `ui.set-widget` call in pi's shape (EXT-047).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WidgetEffect {
    /// pi's `key` — the map key. One widget per key.
    pub key: String,
    /// pi's `content: string[] | undefined`; `None` REMOVES this key's widget.
    pub lines: Option<Vec<String>>,
    pub placement: WidgetPlacement,
}

/// An OAuth login-flow callback the guest invoked during `provider-login` (Pi `OAuthLoginCallbacks`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthEvent {
    Auth {
        url: String,
        instructions: Option<String>,
    },
    DeviceCode {
        user_code: String,
        verification_uri: String,
    },
    Prompt {
        message: String,
    },
    Progress {
        message: String,
    },
    Select {
        message: String,
    },
}

impl GuestState {
    pub fn new(owner: ExtensionId, registry: Arc<ExtensionRegistry>) -> Self {
        Self::with_services(owner, registry, Arc::new(DenyServices))
    }

    pub fn with_services(
        owner: ExtensionId,
        registry: Arc<ExtensionRegistry>,
        services: Arc<dyn HostServices>,
    ) -> Self {
        Self {
            owner,
            registry,
            services,
            fs: FsCaps::default(),
            caps: Capabilities::host_granted(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            provider_reduction: None,
            mode: ExtMode::default(),
            has_ui: true,
            tier: Mutex::new(CtxTier::Command), // init runs at command tier (load time)
            subs: Mutex::new(Subscriptions::empty()),
            ui_prompts: None,
            flags: Mutex::new(HashMap::new()),
            autocomplete: Mutex::new(Vec::new()),
            renderers: Mutex::new(Vec::new()),
            notifications: Mutex::new(Vec::new()),
            statuses: Mutex::new(Vec::new()),
            widgets: Mutex::new(Vec::new()),
            chrome: Mutex::new(UiChrome::default()),
            bus_emits: Mutex::new(Vec::new()),
            model_streams: crate::host::model_calls::ModelStreams::new(),
            bus: Arc::new(SharedBus::new()),
            tool_updates: Mutex::new(Vec::new()),
            autocomplete_providers: Mutex::new(0),
            oauth_events: Mutex::new(Vec::new()),
            stream_events: Mutex::new(Vec::new()),
            active_tools_restriction: Mutex::new(None),
            stale: Mutex::new(None),
            proc_handles: Mutex::new(HashSet::new()),
            stream_handles: Mutex::new(HashSet::new()),
            aborted_signals: Mutex::new(HashSet::new()),
            tool_cancel: Mutex::new(None),
            tool_call_in_flight: Mutex::new(None),
            bash_output: Mutex::new(Vec::new()),
            bash_cancel: Mutex::new(None),
            route_cancel: Mutex::new(None),
            #[cfg(feature = "wasm-host")]
            live: None,
            pending_with_session: Mutex::new(Vec::new()),
            deadline_estimate: Mutex::new(None),
            first_wait_started: Mutex::new(None),
            last_wait_touch: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn with_fs(mut self, root: PathBuf) -> Self {
        self.fs = FsCaps::single(root);
        self
    }

    /// Seed the manifest capability grant (EXT-054/EXT-055). Called by
    /// [`crate::ExtensionHost::load_wasm_with_caps`] BEFORE `init`, so the very first guest call
    /// already runs under the declared restriction. `base` is the host's project cwd, which the
    /// `capabilities.fs` roots are resolved against.
    ///
    /// The grant crosses as data and is enforced host-side — a guest has no import that reads or
    /// changes it (ADR-0002, batch-17 instruction).
    #[must_use]
    pub fn with_capabilities(
        mut self,
        caps: Capabilities,
        grants: &[crate::manifest::FsGrant],
        base: &std::path::Path,
    ) -> Self {
        self.fs = FsCaps::from_grants(base, grants);
        self.caps = caps;
        self
    }

    /// The declared grant (read-only).
    pub fn caps(&self) -> &Capabilities {
        &self.caps
    }

    /// Host-side gate for the `exec` + `proc` imports (EXT-054). The `proc` interface is process
    /// execution by another name — `world.wit`'s own comment ties it to the SAME gate `exec` uses —
    /// so one bit governs both.
    pub fn require_exec(&self) -> Result<(), String> {
        if self.caps.exec {
            Ok(())
        } else {
            Err(DENIED_EXEC.into())
        }
    }

    /// Host-side gate for the `http-client` imports (EXT-054).
    pub fn require_net(&self) -> Result<(), String> {
        if self.caps.net {
            Ok(())
        } else {
            Err(DENIED_NET.into())
        }
    }

    /// Host-side gate for the `ui` imports (EXT-054). Most of `interface ui` is fire-and-forget or
    /// returns a bare value rather than a `result`, so a refusal there degrades to exactly what an
    /// untrusted extension already sees — [`DenyServices`]' no-op/`false`/`none` — rather than to a
    /// typed error the WIT signature has no room for. `theme-set` is the one `result`-returning
    /// member and does carry the message.
    pub fn require_ui(&self) -> Result<(), String> {
        if self.caps.ui {
            Ok(())
        } else {
            Err(DENIED_UI.into())
        }
    }

    /// This guest's open model streams (EXT-086) — see [`crate::host::model_calls::ModelStreams`].
    pub fn model_streams(&self) -> &crate::host::model_calls::ModelStreams {
        &self.model_streams
    }

    /// Host-side gate for the model-CALL imports of `interface models` (EXT-086): `complete`,
    /// `stream`, `stream-simple`, `poll-stream` and `close-stream`. A call spends the user's money
    /// and sends what the guest puts in its context to a provider under the user's credential, which
    /// is a different authority from reading the catalog, so the read-only `models.*` imports stay
    /// ungated.
    pub fn require_model_calls(&self) -> Result<(), String> {
        if self.caps.model_calls {
            Ok(())
        } else {
            Err(DENIED_MODEL_CALLS.into())
        }
    }

    /// Record that `handle` was minted for THIS guest by `proc.spawn`.
    ///
    /// # Why handles need an owner (the second half of EXT-054)
    ///
    /// `capabilities.exec`/`net` decide whether a guest may open a child process or an HTTP stream.
    /// They say nothing about WHOSE child or WHOSE stream, and the engines that mint the handles —
    /// [`crate::caps::proc::ProcCaps`] / [`crate::caps::http::HttpCaps`] — are **one per session**,
    /// living on the single `LiveHostServices` that every loaded guest shares
    /// (`cyrup-session-svc/src/host_services.rs`), with handles allocated from one `AtomicU32`
    /// counter. Without this set, a `u32` was ambient authority: extension B could
    /// `proc.read-stdout(1)` extension A's child (its output, including anything A's subprocess
    /// prints — tokens, file contents), `proc.write-stdin(1)` INTO it, `proc.kill(1)` it, or
    /// `http-client.poll-stream-chunk(1)` A's response body, purely by counting from 1. Both guests
    /// need the relevant grant, so this is not a grant bypass; it is a bypass of the ISOLATION the
    /// grant model implies, and it is the exact shape of EXT-054 — a per-extension sandbox that is
    /// declared and then not enforced across a boundary nobody looked at.
    ///
    /// pi has no analog in either direction: extensions there are ordinary JS in the agent's own
    /// process with unrestricted `node:child_process`, so upstream has neither the handle table nor
    /// the isolation it needs. That makes the invariant cyrup's own to state, exactly as EXT-054's
    /// was: **a capability handle belongs to the extension that opened it.**
    pub fn own_proc_handle(&self, handle: u32) {
        if let Ok(mut g) = self.proc_handles.lock() {
            g.insert(handle);
        }
    }

    /// Refuse a `proc.*` handle this guest did not open (see [`Self::own_proc_handle`]).
    ///
    /// The message deliberately does NOT distinguish "belongs to another extension" from "never
    /// existed": telling a guest which handles are live elsewhere is the same information leak in a
    /// smaller package.
    pub fn require_proc_handle(&self, handle: u32) -> Result<(), String> {
        match self.proc_handles.lock() {
            Ok(g) if g.contains(&handle) => Ok(()),
            _ => Err(format!(
                "proc handle {handle} is not open for this extension"
            )),
        }
    }

    /// Record that `handle` was minted for THIS guest by `http-client.request-stream`.
    pub fn own_stream_handle(&self, handle: u32) {
        if let Ok(mut g) = self.stream_handles.lock() {
            g.insert(handle);
        }
    }

    /// Refuse an `http-client` stream handle this guest did not open.
    pub fn require_stream_handle(&self, handle: u32) -> Result<(), String> {
        match self.stream_handles.lock() {
            Ok(g) if g.contains(&handle) => Ok(()),
            _ => Err(format!(
                "http stream handle {handle} is not open for this extension"
            )),
        }
    }

    /// Forget a stream handle after `http-client.close-stream` — the engine drops the entry, so
    /// keeping the id would let a LATER handle with the same number (the counter is monotonic, so
    /// this cannot actually recur) look owned. Kept symmetrical rather than clever.
    ///
    /// `proc` handles are deliberately NOT released on `kill`: [`crate::caps::proc::ProcCaps`]
    /// documents that `kill` terminates without evicting, precisely so the guest can still
    /// `poll-exit` and drain trailing output afterwards.
    pub fn release_stream_handle(&self, handle: u32) {
        if let Ok(mut g) = self.stream_handles.lock() {
            g.remove(&handle);
        }
    }

    /// Copy the host's run mode + dialog capability in from [`crate::HostConfig`] (Pi `ctx.mode` /
    /// `ctx.hasUI`, extensions/types.ts:311,313). Called by [`crate::ExtensionHost::load_wasm`]
    /// before `init`, so a guest reads the SAME pair the native built-ins get through `HostCtx`
    /// instead of the standalone default.
    #[must_use]
    pub fn with_host_mode(mut self, mode: ExtMode, has_ui: bool, cwd: PathBuf) -> Self {
        self.mode = mode;
        self.has_ui = has_ui;
        // EXT-044: `cwd` travels with the other two members of the same upstream sentence. It used
        // to be dropped here, so `ctx-state` had no path-shaped verb at all and a guest could not
        // resolve a single relative path — while cyrup's own native tier read it off `HostCtx.cwd`.
        self.cwd = cwd;
        self
    }

    /// pi `ctx.cwd` (`extensions/types.ts:315` @v0.83.0): what the `ctx-state.get-cwd` import
    /// answers (EXT-044).
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// Install the provider-hook reduction (EXT-052). Called by
    /// [`crate::ExtensionHost::load_wasm_with_caps`] before `init`, so a guest provider's
    /// `on-payload`/`on-response` reach the same `before_provider_request` /
    /// `after_provider_response` reductions the built-in provider path uses.
    #[must_use]
    pub fn with_provider_reduction(mut self, hooks: Arc<dyn ProviderReduction>) -> Self {
        self.provider_reduction = Some(hooks);
        self
    }

    /// The installed provider-hook reduction, if any (EXT-052).
    pub fn provider_reduction(&self) -> Option<Arc<dyn ProviderReduction>> {
        self.provider_reduction.clone()
    }

    /// The host's run mode (Pi `ctx.mode`, types.ts:311): what the `ctx-state.get-mode` import
    /// answers.
    pub fn mode(&self) -> ExtMode {
        self.mode
    }

    /// Whether dialog-capable UI is available (Pi `ctx.hasUI`, types.ts:313 — "true in TUI and RPC
    /// modes"): what the `ctx-state.has-ui` import answers.
    pub fn has_ui(&self) -> bool {
        self.has_ui
    }

    /// Wire this guest onto the host-owned shared bus (Pi's single `createEventBus()` threaded to
    /// every extension, loader.ts:492,499). Called by [`crate::ExtensionHost::load_wasm`] before
    /// `init` so the guest's `bus.subscribe` declarations land in the SHARED bus (gap-08 §5.3).
    #[must_use]
    pub fn with_bus(mut self, bus: Arc<SharedBus>) -> Self {
        self.bus = bus;
        self
    }

    /// Share the host's UI-prompt window (EXT-075). Called by the facade before `init`.
    #[must_use]
    pub fn with_ui_prompts(mut self, tracker: Arc<crate::ui_prompt::UiPromptTracker>) -> Self {
        self.ui_prompts = Some(tracker);
        self
    }

    /// Hand this guest a late-resolving handle to the host's live-instance table, so a virtual
    /// model it registers during `init` can be routed through its own instance afterwards. Called
    /// by the facade before `init` with `Arc::downgrade(&self.live)`; see the [`Self::live`] field
    /// and [`crate::facade::LiveMap`] for why it is a [`std::sync::Weak`].
    #[cfg(feature = "wasm-host")]
    #[must_use]
    pub fn with_live_map(mut self, live: std::sync::Weak<crate::facade::LiveMap>) -> Self {
        self.live = Some(live);
        self
    }

    /// The live-instance table handle installed by [`Self::with_live_map`], if any.
    #[cfg(feature = "wasm-host")]
    #[must_use]
    pub fn live_map(&self) -> Option<std::sync::Weak<crate::facade::LiveMap>> {
        self.live.clone()
    }

    /// Open the UI-prompt window for one of this guest's blocking `ui.*` prompts (pi
    /// `withUIPrompt`, `core/extensions/runner.ts:539-566` @v0.87.1). This guest is the prompter, so
    /// it is held out of the delivery (see [`crate::ui_prompt`]).
    pub fn begin_ui_prompt(
        &self,
        kind: crate::ui_prompt::UiPromptKind,
        title: Option<&str>,
    ) -> Option<crate::ui_prompt::UiPromptGuard> {
        self.ui_prompts
            .as_ref()
            .map(|t| t.begin(kind, title, Some(self.owner.clone())))
    }

    /// The shared bus this guest is wired to (host uses it to find subscribers + drain emits).
    pub fn bus(&self) -> &Arc<SharedBus> {
        &self.bus
    }

    /// Record a `bus.subscribe(topic)` declaration into the shared bus (Pi `pi.events.on`).
    pub fn bus_subscribe(&self, topic: String) {
        if !self.assert_active("bus.subscribe") {
            return;
        }
        self.bus.subscribe(self.owner.clone(), topic);
    }

    /// Drop this guest's subscription to `topic` (EXT-050; the unsubscribe closure pi's `on()`
    /// returns, `core/event-bus.ts:18-27`, tracked by the loader since v0.84.1).
    pub fn bus_unsubscribe(&self, topic: &str) {
        self.bus.unsubscribe(&self.owner, topic);
    }

    /// Mark this guest's context STALE — the port of pi's `runtime.invalidate(message?)`
    /// (`extensions/loader.ts:208-214` @v0.84.1), which sets a one-shot `staleMessage` and then runs
    /// every tracked event-bus unsubscribe and clears the set.
    ///
    /// Called when the instance's session is torn down ([`crate::ExtensionHost::invalidate_live`],
    /// from `AgentSession::dispose_with`), cyrup's structural equivalent of the session replacement
    /// / reload pi invalidates on. Both
    /// halves are ported: the flag, and the subscription teardown — which here is
    /// [`SharedBus::unsubscribe_all`] for this owner rather than a set of closures, because cyrup's
    /// bus keys subscriptions by `(owner, topic)` instead of handing back an unsubscribe function.
    ///
    /// Idempotent, exactly as upstream's `if (state.staleMessage) return;` is: the FIRST reason wins,
    /// so a later, vaguer invalidation cannot overwrite a specific one.
    pub fn invalidate(&self, message: Option<String>) {
        if let Ok(mut g) = self.stale.lock() {
            if g.is_some() {
                return;
            }
            // pi's default text, `extensions/loader.ts:210-212` @v0.84.1, trimmed to the clauses that
            // have a cyrup meaning: cyrup guests hold no capturable `ctx` OBJECT (every import reads
            // ambient store state), so upstream's "do not use a captured pi or command ctx" advice is
            // about a JS closure hazard that does not exist here — what survives is the fact itself.
            *g = Some(message.unwrap_or_else(|| {
                "This extension instance is stale after a session replacement or reload."
                    .to_string()
            }));
        }
        self.bus.unsubscribe_all(&self.owner);
    }

    /// The stale reason, if [`Self::invalidate`] has run (pi's `state.staleMessage`).
    pub fn stale_reason(&self) -> Option<String> {
        self.stale.lock().ok().and_then(|g| g.clone())
    }

    /// pi's `runtime.assertActive()` (`extensions/loader.ts:180-184` @v0.84.1), which the v0.84.1
    /// `events` wrapper calls before BOTH `emit` and `on`
    /// (`loader.ts:413-421`). Returns whether the call may proceed.
    ///
    /// CYRUP-DELTA on the failure MODE only, not on the check: upstream THROWS, and the throw
    /// reaches the extension because `pi.events` is a plain JS object call. `interface bus`'s
    /// `emit`/`subscribe` are declared `func(...)` with no `result` (`world.wit`), so there is no
    /// error channel to raise into and re-signing them would break every built guest at link time
    /// (`HOST_WORLD`'s bump rule, `manifest.rs`). A refused call is therefore dropped with a
    /// `tracing::warn!` instead — the same degradation the rest of the result-less import surface
    /// takes (see [`GuestState::require_ui`]).
    fn assert_active(&self, what: &str) -> bool {
        match self.stale_reason() {
            None => true,
            Some(reason) => {
                tracing::warn!(
                    extension = %self.owner, call = what, %reason,
                    "refused a capability call from a stale extension instance"
                );
                false
            }
        }
    }

    /// Set the dispatch tier (the loader sets `Event` before dispatching an event handler, keeps
    /// `Command` for init/command handlers). A poisoned lock degrades to a no-op (never a panic).
    pub fn set_tier(&self, tier: CtxTier) {
        if let Ok(mut g) = self.tier.lock() {
            *g = tier;
        }
    }

    pub fn tier(&self) -> CtxTier {
        self.tier.lock().map(|g| *g).unwrap_or(CtxTier::Event)
    }

    /// Deadlock guard (R-08-008): the session-replacement control ops
    /// (new-session/switch/fork/navigate/reload/compact/wait-idle) require the command tier.
    ///
    /// EXEMPT, and live.rs does not call this for any of them:
    /// * GAP-11 — `set_model`/`set_thinking_level`, pure agent-state mutations pi allows from any
    ///   handler (`loader.ts:342-354`).
    /// * EXT-087 — `send-message`/`send-user-message`. Upstream's bodies are
    ///   `assertActive(); runtime.sendMessage(...)` and `assertActive(); runtime.sendUserMessage(...)`
    ///   (`core/extensions/loader.ts:351-354` and `:356-358` @v0.87.1) with NO tier check at all, so
    ///   an `agent_settled` handler queueing the next message is ordinary upstream usage. They queue
    ///   unconditionally and apply at the post-settle drain in `cyrup-session-svc`'s
    ///   `AgentSession::settle_run`.
    ///
    /// Everything exempt queues unconditionally and applies at a store-free drain, never inside a
    /// suspended event-hook store.
    pub fn require_command_tier(&self) -> Result<(), String> {
        if self.tier() == CtxTier::Command {
            Ok(())
        } else {
            Err("deadlock guard: session-mutating control op from an event handler".into())
        }
    }

    pub fn add_subscription(&self, kind: EventKind) {
        if let Ok(mut g) = self.subs.lock() {
            g.add(kind);
        }
    }

    /// Clear `kind` from this guest's live bitset (the `unsubscribe` import, EXT-080). The
    /// dispatcher reads the bitset per dispatch and snapshots its subscribers before calling any of
    /// them, so a removal made inside a handler applies from the NEXT dispatch — pi's
    /// `snapshotEventHandlers` rule (`core/extensions/runner.ts:265-267` @v0.87.1).
    pub fn remove_subscription(&self, kind: EventKind) {
        if let Ok(mut g) = self.subs.lock() {
            g.remove(kind);
        }
    }

    pub fn subscriptions(&self) -> Subscriptions {
        self.subs
            .lock()
            .map(|g| *g)
            .unwrap_or_else(|_| Subscriptions::empty())
    }

    pub fn set_flag(&self, name: String, spec: Value) {
        if let Ok(mut g) = self.flags.lock() {
            g.insert(name, spec);
        }
    }

    /// Resolve a flag's VALUE (Pi `getFlag`, loader.ts:256-262): returns the registered flag's
    /// resolved value (its `default`, the analog of Pi `runtime.flagValues.get(name)` seeded from
    /// `options.default`), serialized as JSON — NOT the whole `{type,default,description}` spec.
    /// `None` when the flag is unregistered OR was registered without a default (Pi: `flagValues`
    /// only gets an entry when `options.default !== undefined`, loader.ts:259).
    pub fn get_flag(&self, name: &str) -> Option<String> {
        let g = self.flags.lock().ok()?;
        // Pi's gate (`getFlag`, loader.ts:282): return `undefined` unless THIS extension registered
        // the flag. The per-guest `flags` map IS that `extension.flags.has(name)` check.
        let spec = g.get(name)?;
        // Pi `runtime.flagValues.get(name)` (loader.ts:283): the CLI override wins over the
        // registered default. The two steps are shared with `HostServices::flag_value`.
        resolve_flag_value(&self.registry, name, spec).map(|value| value.to_string())
    }

    pub fn add_autocomplete(&self, command: String) {
        if let Ok(mut g) = self.autocomplete.lock() {
            g.push(command);
        }
    }

    pub fn autocomplete_commands(&self) -> Vec<String> {
        self.autocomplete
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn add_renderer(&self, custom_type: String) {
        if let Ok(mut g) = self.renderers.lock() {
            g.push(custom_type);
        }
    }

    pub fn renderers(&self) -> Vec<String> {
        self.renderers.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn notify(&self, message: String, kind: NotifyKind) {
        if let Ok(mut g) = self.notifications.lock() {
            g.push((message, kind));
        }
    }

    /// Recorded notification messages (severity-agnostic; back-compat for message-text assertions).
    pub fn notifications(&self) -> Vec<String> {
        self.notifications
            .lock()
            .map(|g| g.iter().map(|(m, _)| m.clone()).collect())
            .unwrap_or_default()
    }

    /// Recorded notifications with their Pi `type` severity (types.ts:142 @v0.83.0).
    pub fn notifications_with_kind(&self) -> Vec<(String, NotifyKind)> {
        self.notifications
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Record a keyed status update (Pi `setStatus(key, text?)`, types.ts:148 @v0.83.0). A `None` `text`
    /// clears that key.
    pub fn set_status(&self, key: String, text: Option<String>) {
        if let Ok(mut g) = self.statuses.lock() {
            g.push((key, text));
        }
    }

    /// Recorded status segments as `(key, text)` pairs (`text` `None` = a clear of that key).
    pub fn statuses(&self) -> Vec<(String, Option<String>)> {
        self.statuses.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// The current resolved value of keyed status segment `key` after replaying the recorded
    /// `setStatus` calls (Pi keeps a per-key map; a `None` text clears the key). `None` means the
    /// key is unset/cleared.
    pub fn status_for(&self, key: &str) -> Option<String> {
        self.statuses.lock().ok().and_then(|g| {
            g.iter()
                .rfind(|(k, _)| k == key)
                .and_then(|(_, t)| t.clone())
        })
    }

    pub fn set_widget(&self, effect: WidgetEffect) {
        if let Ok(mut g) = self.widgets.lock() {
            g.push(effect);
        }
    }

    /// Every recorded `ui.set-widget` call, in call order (tests/diagnostics).
    pub fn widgets(&self) -> Vec<WidgetEffect> {
        self.widgets.lock().map(|g| g.clone()).unwrap_or_default()
    }

    // --- extended UI chrome (Pi ExtensionUIContext mutators) ---

    fn with_chrome<R>(&self, f: impl FnOnce(&mut UiChrome) -> R) -> Option<R> {
        self.chrome.lock().ok().map(|mut g| f(&mut g))
    }

    /// Snapshot of the recorded chrome effects (tests/diagnostics).
    pub fn chrome(&self) -> UiChrome {
        self.chrome.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// EXT-064 — the RECORDED value is the `Option` itself, so a test can tell an empty custom
    /// header (`Some(Some(""))`) from a restore (`Some(None)`) from "never set" (`None`).
    pub fn set_header(&self, content: Option<String>) {
        self.with_chrome(|c| c.header = Some(content));
    }
    pub fn set_footer(&self, content: Option<String>) {
        self.with_chrome(|c| c.footer = Some(content));
    }
    pub fn set_title(&self, title: String) {
        self.with_chrome(|c| c.title = Some(title));
    }
    pub fn editor_write(&self, text: String, is_paste: bool) {
        self.with_chrome(|c| c.editor_writes.push((text, is_paste)));
    }
    pub fn theme_set(&self, name: String) {
        self.with_chrome(|c| c.theme_sets.push(name));
    }
    pub fn working(&self, label: Option<String>) {
        self.with_chrome(|c| c.working.push(label));
    }
    pub fn set_tools_expanded(&self, expanded: bool) {
        self.with_chrome(|c| c.tools_expanded = Some(expanded));
    }

    pub fn bus_emit(&self, topic: String, payload: Value) {
        // pi's `events.emit` runs `runtime.assertActive()` first (`extensions/loader.ts:414-417`
        // @v0.84.1) — a stale instance may not publish, or it would be delivered to the FRESH set
        // that replaced it. See `GuestState::assert_active` for why a refusal here is a dropped call
        // rather than a raised error.
        if !self.assert_active("bus.emit") {
            return;
        }
        // Per-guest observability log (tests/diagnostics) — a record of what THIS guest sent.
        if let Ok(mut g) = self.bus_emits.lock() {
            g.push((topic.clone(), payload.clone()));
        }
        // The real cross-extension fan-out: enqueue on the SHARED bus so the host can deliver this to
        // every OTHER guest that subscribed the topic (gap-08 §5.3). Previously this method ONLY wrote
        // the private log above, so a published event reached nothing — the dead-but-advertised defect.
        self.bus.emit(topic, payload);
    }

    pub fn bus_emits(&self) -> Vec<(String, Value)> {
        self.bus_emits.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn push_tool_update(&self, call_id: String, chunk: Value) {
        if let Ok(mut g) = self.tool_updates.lock() {
            g.push((call_id, chunk));
        }
    }

    /// Drain the streamed updates belonging to ONE settled tool execution, keyed by its `call-id`.
    ///
    /// EXT-M06 — pi's `onUpdate` is a CLOSURE passed as a field of `ToolDefinition.execute`'s second
    /// argument (`packages/coding-agent/src/core/extensions/types.ts:484` @v0.83.0), so a chunk
    /// physically cannot reach another call's sink: the callback IS the call. cyrup cannot send a
    /// closure through the Component Model, so `host-tool.emit-update(call-id, chunk)` writes into
    /// this INSTANCE-scoped queue and [`crate::host::LiveExtension::execute_tool`] replays it after
    /// the call settles — which re-introduces exactly the cross-call channel the language ruled out
    /// upstream. Draining unconditionally (the old `take_tool_updates`) handed every queued chunk to
    /// whichever call happened to drain next.
    ///
    /// Chunks carrying any OTHER `call-id` are dropped here rather than left queued: only one tool
    /// call can be in flight per instance (`execute_tool` holds the `LiveInner` mutex for its whole
    /// duration, and a guest can only reach `emit-update` while it holds the store), so a foreign id
    /// is an abandoned call's residue or an `emit-update` from a handler that is not a tool call at
    /// all. Leaving them queued would grow the buffer for the life of the instance.
    pub fn take_tool_updates_for(&self, call_id: &str) -> Vec<Value> {
        let Ok(mut g) = self.tool_updates.lock() else {
            return Vec::new();
        };
        let mut mine = Vec::new();
        let mut foreign = 0usize;
        for (cid, chunk) in std::mem::take(&mut *g) {
            if cid == call_id {
                mine.push(chunk);
            } else {
                foreign += 1;
            }
        }
        drop(g);
        if foreign > 0 {
            tracing::warn!(
                extension = %self.owner, call_id, foreign,
                "discarded queued `host-tool.emit-update` chunk(s) addressed to another call-id"
            );
        }
        mine
    }

    /// Discard every queued `emit-update` chunk. The teardown half of [`Self::take_tool_updates_for`]
    /// (EXT-M06), run by `execute_tool`'s drop guard on the exit paths that never reach a replay —
    /// a cancelled call and, the one a JS port cannot think of, the `execute_tool` future being
    /// DROPPED at its await point. Returns how many were discarded (diagnostics/tests).
    pub fn clear_tool_updates(&self) -> usize {
        self.tool_updates
            .lock()
            .map(|mut g| std::mem::take(&mut *g).len())
            .unwrap_or(0)
    }

    /// How many `emit-update` chunks are queued (tests/diagnostics; never consumed by the host).
    pub fn queued_tool_update_count(&self) -> usize {
        self.tool_updates.lock().map(|g| g.len()).unwrap_or(0)
    }

    // --- global autocomplete provider stacking (Pi addAutocompleteProvider, host gap #3) ---

    pub fn add_autocomplete_provider(&self) {
        if let Ok(mut g) = self.autocomplete_providers.lock() {
            *g += 1;
        }
    }

    /// How many global autocomplete providers the guest stacked (drives the host fold).
    pub fn autocomplete_provider_count(&self) -> u32 {
        self.autocomplete_providers.lock().map(|g| *g).unwrap_or(0)
    }

    // --- OAuth login-flow callbacks (Pi OAuthLoginCallbacks, host gap #1) ---

    pub fn record_oauth_event(&self, ev: OAuthEvent) {
        if let Ok(mut g) = self.oauth_events.lock() {
            g.push(ev);
        }
    }

    /// The OAuth login callbacks the guest invoked during `provider-login` (tests/diagnostics).
    pub fn oauth_events(&self) -> Vec<OAuthEvent> {
        self.oauth_events
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    // --- provider streamSimple events (Pi createAssistantMessageEventStream, host gap #1) ---

    pub fn push_stream_event(&self, stream_id: String, event: Value) {
        if let Ok(mut g) = self.stream_events.lock() {
            g.push((stream_id, event));
        }
    }

    /// The assistant-message stream events a guest `streamSimple` pushed (stream_id, event).
    pub fn stream_events(&self) -> Vec<(String, Value)> {
        self.stream_events
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    // --- active-tool restriction (Pi setActiveTools, host gap-08-sdk #7) ---

    pub fn set_active_tools_restriction(&self, names: Vec<String>) {
        if let Ok(mut g) = self.active_tools_restriction.lock() {
            *g = Some(names);
        }
    }

    /// The active-tool restriction the guest set, if any (the merge is applied host-side).
    pub fn active_tools_restriction(&self) -> Option<Vec<String>> {
        self.active_tools_restriction
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    // --- named abort signals (Pi ExtensionUIDialogOptions.signal / execute signal; sdk gap #1/#2) ---

    /// Mark a named signal aborted (Pi `signal.abort()`): the guest called `ui.abort-signal`.
    /// Bounded by [`MAX_ABORTED_SIGNALS`] (its doc explains why no Pi-derived exact value exists):
    /// once at the cap, a NEW distinct id is silently dropped rather than tracked — an id already
    /// present is unaffected (this bounds DISTINCT ids, not re-inserts of the same one).
    pub fn abort_signal(&self, id: String) {
        if let Ok(mut g) = self.aborted_signals.lock()
            && (g.contains(&id) || g.len() < MAX_ABORTED_SIGNALS)
        {
            g.insert(id);
        }
    }

    /// Whether a named signal id has been aborted (drives dialog dismissal + tool cancellation).
    pub fn is_signal_aborted(&self, id: &str) -> bool {
        self.aborted_signals
            .lock()
            .map(|g| g.contains(id))
            .unwrap_or(false)
    }

    /// The set of aborted signal ids (tests/diagnostics).
    pub fn aborted_signals(&self) -> Vec<String> {
        self.aborted_signals
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Whether a dialog opened with `opts` is already dismissed by a programmatic signal (sdk gap #2).
    pub fn dialog_dismissed(&self, opts: &DialogOptions) -> bool {
        opts.signal_id
            .as_deref()
            .is_some_and(|id| self.is_signal_aborted(id))
    }

    /// (Re)arm [`Self::deadline_estimate`] to `Instant::now() + ticks * epoch::DEFAULT_TICK` — call
    /// this EVERY time the host calls `store.set_epoch_deadline(ticks)` (every dispatch entry point
    /// in `live.rs`, plus every forgiveness grant via [`Self::take_dialog_extra_ticks`]) so the
    /// estimate never drifts out of sync with wasmtime's real (unreadable) internal deadline.
    ///
    /// ALSO clears any stale [`Self::first_wait_started`] anchor. Every call site except the
    /// self-re-arm inside [`Self::take_dialog_extra_ticks`] marks a brand-new dispatch boundary (it
    /// is always paired 1:1 with a real `store.set_epoch_deadline` in `live.rs`) — a dialog wait that
    /// resolved comfortably inside its OWN dispatch's budget never trips `epoch_deadline_callback`,
    /// so `take_dialog_extra_ticks` (the only other thing that clears the anchor) never runs, and
    /// without this the anchor would sit there indefinitely. A LATER, wholly unrelated dispatch that
    /// then genuinely runs long would read that ancient timestamp as "still owed" and be granted
    /// forgiveness computed from a deadline that has nothing to do with it — potentially far exceeding
    /// its own per-dispatch budget and defeating the epoch trap entirely. Clearing here bounds the
    /// anchor to at most the CURRENT dispatch (the self-re-arm inside `take_dialog_extra_ticks` is a
    /// no-op against this field: it always runs immediately after that function's own `.take()`, so
    /// the field is already `None`).
    pub fn arm_epoch_deadline_estimate(&self, ticks: u64) {
        let ticks_u32 = u32::try_from(ticks).unwrap_or(u32::MAX);
        let budget = crate::host::epoch::DEFAULT_TICK
            .checked_mul(ticks_u32)
            .unwrap_or(std::time::Duration::MAX);
        let deadline = std::time::Instant::now().checked_add(budget);
        if let Ok(mut g) = self.deadline_estimate.lock() {
            *g = deadline;
        }
        if let Ok(mut g) = self.first_wait_started.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.last_wait_touch.lock() {
            *g = None;
        }
    }

    /// Record that a `ui.{confirm,select,input,editor}` call is about to block on a human answer,
    /// starting at `started` (real wall-clock `Instant`). Only the FIRST call of a back-to-back batch
    /// (no intervening successful checkpoint) is kept — see [`Self::first_wait_started`]'s doc. ALSO
    /// touches [`Self::last_wait_touch`] on EVERY call (not just the first) — [`Self::take_dialog_extra_ticks`]
    /// uses that to tell a still-live batch apart from a stale anchor left by an already-finished wait
    /// (see [`Self::last_wait_touch`]'s doc for the same-dispatch bug class this closes).
    pub fn note_dialog_wait(&self, started: std::time::Instant) {
        if let Ok(mut g) = self.first_wait_started.lock()
            && g.is_none()
        {
            *g = Some(started);
        }
        if let Ok(mut g) = self.last_wait_touch.lock() {
            *g = Some(std::time::Instant::now());
        }
    }

    /// Whether [`Self::note_dialog_wait`] was called since the last
    /// [`Self::arm_epoch_deadline_estimate`]. It does not depend on how much time went by.
    #[cfg(test)]
    pub(crate) fn has_recorded_dialog_wait(&self) -> bool {
        self.first_wait_started.lock().is_ok_and(|g| g.is_some())
    }

    /// Atomically take (reset) the wait batch recorded by [`Self::note_dialog_wait`] and compute how
    /// many epoch ticks to forgive — the `epoch_deadline_callback` (`live.rs`) calls this exactly
    /// once per deadline-reached event.
    ///
    /// Returns the REMAINING (unused) budget the store still had, in ticks, at the moment the guest
    /// entered its dialog wait — NOT the wait duration itself. This is the fix for the CRITICAL
    /// double-forgiveness bug: `wasmtime::UpdateDeadline::Continue(delta)` extends the deadline from
    /// the CURRENT epoch (`Store::set_epoch_deadline`, wasmtime 46.0.1 `store.rs:2366-2375`:
    /// `epoch_deadline = current_epoch + delta`), and by the time this callback fires, `current_epoch`
    /// has ALREADY advanced by (approximately) the full wait duration — so passing the wait duration
    /// itself as `delta` double-counts it (`current_epoch(≈old_deadline+wait) + wait ≈
    /// old_deadline + 2*wait`, roughly DOUBLE the intended forgiveness). Passing the pre-wait
    /// REMAINING budget instead gives `current_epoch(≈old_deadline+wait) + remaining ≈
    /// old_deadline + wait` — extended by EXACTLY the wait, as originally intended — and is
    /// inherently bounded by the per-dispatch tick budget (remaining can never exceed what was
    /// originally granted), so it cannot be exploited by chaining many quick dialogs to accumulate
    /// unbounded compute time the way a flat "always grant a fresh full budget" policy could.
    ///
    /// A recorded wait that is still LIVE (see [`Self::last_wait_touch`]) NEVER produces zero
    /// forgiveness (floor of 1 tick): the whole point of this mechanism (`845f707`) is that a genuine
    /// dialog wait must never trap — a trap here permanently wedges the instance (component-model
    /// reentrance bookkeeping never sees a clean completion). A recorded wait that has gone STALE
    /// (already finished, with real untracked guest execution since) is treated as no wait at all —
    /// zero forgiveness, a real trap — which is exactly correct: nothing is actually being waited on.
    pub fn take_dialog_extra_ticks(&self) -> u64 {
        let Some(first_started) = self
            .first_wait_started
            .lock()
            .ok()
            .and_then(|mut g| g.take())
        else {
            return 0;
        };
        // Same-dispatch stale-anchor guard (see [`Self::last_wait_touch`]'s doc): `first_started` only
        // proves SOME wait began at that instant, not that it is the wait actually causing THIS trap —
        // a wait that resolved well inside its own budget leaves `first_started` sitting there, and
        // without this check a later, wholly UNRELATED cpu-bound stretch of the same dispatch (no
        // further host call at all) would be handed forgiveness computed from that ancient, irrelevant
        // timestamp. A genuinely live wait (this one, or the tail of a back-to-back batch) always has
        // `note_dialog_wait` touch `last_wait_touch` within microseconds of this callback running, so
        // require that gap to be small; anything wider means real, untracked guest execution happened
        // in between, and this is treated exactly like "no recorded wait" (0 forgiveness ⇒ a real
        // trap, matching a genuine runaway/looping guest).
        let touch_is_fresh = self
            .last_wait_touch
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .is_some_and(|touched| {
                std::time::Instant::now().saturating_duration_since(touched) <= STALE_WAIT_TOUCH_GAP
            });
        if !touch_is_fresh {
            return 0;
        }
        let deadline = self.deadline_estimate.lock().ok().and_then(|g| *g);
        let remaining_ticks = deadline
            .map(|d| {
                let remaining = d.saturating_duration_since(first_started);
                let tick_ms = crate::host::epoch::DEFAULT_TICK.as_millis().max(1);
                u64::try_from(remaining.as_millis().div_ceil(tick_ms)).unwrap_or(u64::MAX)
            })
            .unwrap_or(0)
            .max(1);
        // Re-arm for the NEXT forgiveness round (chained dialogs within the same dispatch): the fresh
        // deadline this grant produces is (approximately) `Instant::now() + remaining_ticks`.
        self.arm_epoch_deadline_estimate(remaining_ticks);
        remaining_ticks
    }

    /// Bind the currently-executing tool's `CancelToken` for the `is-cancelled` poll (sdk gap #1).
    pub fn set_tool_cancel(&self, token: Option<CancelToken>) {
        if let Ok(mut g) = self.tool_cancel.lock() {
            *g = token;
        }
    }

    /// The tool `signal` poll (Pi `signal.aborted`): true if the active tool's `CancelToken` is
    /// cancelled OR a named signal matching this `call_id` was aborted (sdk gap #1).
    pub fn tool_is_cancelled(&self, call_id: &str) -> bool {
        let token_cancelled = self
            .tool_cancel
            .lock()
            .map(|g| g.as_ref().is_some_and(|t| t.is_cancelled()))
            .unwrap_or(false);
        token_cancelled || self.is_signal_aborted(call_id)
    }

    // --- nested tool calls (CODE-006; pi `ExtensionToolContext.executeTool` / `.tools`) ---

    /// Record the guest tool call now executing on this instance and the context its nested-call
    /// imports act through (`None` when the call runs outside a session).
    pub fn bind_tool_call(&self, call_id: ToolCallId, context: Option<ExtensionToolContext>) {
        if let Ok(mut g) = self.tool_call_in_flight.lock() {
            *g = Some(InFlightToolCall { call_id, context });
        }
    }

    /// Forget the in-flight tool call; the teardown of [`Self::bind_tool_call`].
    pub fn unbind_tool_call(&self) {
        if let Ok(mut g) = self.tool_call_in_flight.lock() {
            *g = None;
        }
    }

    /// The id of the tool call executing on this instance, if one is.
    pub fn tool_call_in_flight(&self) -> Option<ToolCallId> {
        self.tool_call_in_flight
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.call_id.clone()))
    }

    /// The in-flight tool call, when `call_id` is it or a call made, at any depth, by it — the
    /// calls a nested id `<caller>/<n>` is derived from. Such a call can only be waiting for this
    /// instance on behalf of the very call that holds it.
    pub fn in_flight_ancestor_of(&self, call_id: &ToolCallId) -> Option<ToolCallId> {
        let held = self.tool_call_in_flight()?;
        let id = call_id.as_str();
        let held_s = held.as_str();
        let descends = id == held_s
            || id
                .strip_prefix(held_s)
                .is_some_and(|rest| rest.starts_with('/'));
        descends.then_some(held)
    }

    /// The context `call_id`'s nested-call imports act through, or the named reason there is none.
    pub fn nested_context_for(
        &self,
        call_id: &str,
    ) -> Result<ExtensionToolContext, NestedImportRefusal> {
        let g = self
            .tool_call_in_flight
            .lock()
            .map_err(|_| NestedImportRefusal::NotInFlight(call_id.to_string()))?;
        let Some(in_flight) = g.as_ref().filter(|c| c.call_id.as_str() == call_id) else {
            return Err(NestedImportRefusal::NotInFlight(call_id.to_string()));
        };
        in_flight
            .context
            .clone()
            .ok_or(NestedImportRefusal::NoSession)
    }

    // --- guest-supplied bash backend (DRIFT-004; pi `BashOperations.exec`'s two closure options) ---

    /// Queue one `host-bash.emit-bash-output` chunk (pi `onData(data)`), keyed by `call-id`.
    pub fn push_bash_output(&self, call_id: String, chunk: Vec<u8>) {
        if let Ok(mut g) = self.bash_output.lock() {
            g.push((call_id, chunk));
        }
    }

    /// Drain the output belonging to ONE settled `bash-operations-exec`, keyed by its `call-id`.
    /// Chunks addressed to any other id are DROPPED, not left queued — the same rule, for the same
    /// reason, as [`Self::take_tool_updates_for`]: only one guest bash command can be in flight per
    /// instance (the caller holds the store for its whole duration), so a foreign id is an
    /// abandoned call's residue and leaving it queued would grow for the life of the instance.
    pub fn take_bash_output_for(&self, call_id: &str) -> Vec<Vec<u8>> {
        let Ok(mut g) = self.bash_output.lock() else {
            return Vec::new();
        };
        let mut mine = Vec::new();
        let mut foreign = 0usize;
        for (cid, chunk) in std::mem::take(&mut *g) {
            if cid == call_id {
                mine.push(chunk);
            } else {
                foreign += 1;
            }
        }
        drop(g);
        if foreign > 0 {
            tracing::warn!(
                extension = %self.owner, call_id, foreign,
                "discarded queued `host-bash.emit-bash-output` chunk(s) addressed to another call-id"
            );
        }
        mine
    }

    /// Discard every queued bash-output chunk — the teardown half of
    /// [`Self::take_bash_output_for`], run by the drop guard on the exit paths that never reach a
    /// replay (a cancelled command, or the exec future being dropped at its await point). Returns
    /// how many were discarded (diagnostics/tests).
    pub fn clear_bash_output(&self) -> usize {
        self.bash_output
            .lock()
            .map(|mut g| std::mem::take(&mut *g).len())
            .unwrap_or(0)
    }

    /// Bind the currently-executing guest bash command's `call-id` + `CancelToken` for the
    /// `is-bash-cancelled` poll (pi's `signal`). `None` clears the binding.
    pub fn set_bash_cancel(&self, binding: Option<(String, CancelToken)>) {
        if let Ok(mut g) = self.bash_cancel.lock() {
            *g = binding;
        }
    }

    /// The bash `signal` poll (pi `signal.aborted`): true only for the LIVE `call_id`, so a stale
    /// or forged id can never report another command's cancellation.
    pub fn bash_is_cancelled(&self, call_id: &str) -> bool {
        self.bash_cancel
            .lock()
            .map(|g| {
                g.as_ref()
                    .is_some_and(|(id, t)| id == call_id && t.is_cancelled())
            })
            .unwrap_or(false)
    }

    /// Bind the currently-executing virtual-model route's `route-id` + `CancelToken` for the
    /// `host-router.is-route-cancelled` poll (pi's `ModelRouteRequest.signal`). `None` clears the
    /// binding — which is `RouteCallBinding`'s whole job.
    pub fn set_route_cancel(&self, binding: Option<(String, CancelToken)>) {
        if let Ok(mut g) = self.route_cancel.lock() {
            *g = binding;
        }
    }

    /// The route `signal` poll (pi `signal.aborted`): true only for the LIVE `route_id`, so a
    /// stale poll from a later handler — or a forged id — can never report another route's
    /// cancellation (EXT-M06's rule, applied to this seam).
    pub fn route_is_cancelled(&self, route_id: &str) -> bool {
        self.route_cancel
            .lock()
            .map(|g| {
                g.as_ref()
                    .is_some_and(|(id, t)| id == route_id && t.is_cancelled())
            })
            .unwrap_or(false)
    }

    // --- withSession re-binding callbacks (Pi finishSessionReplacement; sdk gap #3) ---

    /// Schedule a guest `with-session` callback id to run after the current command body returns.
    pub fn push_pending_with_session(&self, id: String) {
        if let Ok(mut g) = self.pending_with_session.lock() {
            g.push(id);
        }
    }

    /// Drain the scheduled `with-session` callback ids (the loader invokes the export for each).
    pub fn take_pending_with_session(&self) -> Vec<String> {
        self.pending_with_session
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    /// A backend that only says which session it belongs to.
    struct SessionOf(&'static str);
    impl HostServices for SessionOf {
        fn session_id(&self) -> Option<String> {
            Some(self.0.to_string())
        }
    }

    /// A session replacement binds the replacement's backend to the same extension object, and what
    /// the extension reaches outside a `HostCtx` has to be the live session's. The slot is empty until
    /// the host binds, and the last bind wins; a holder that kept the first one (a `OnceLock`) sent
    /// everything after `/new` to the session that had been replaced.
    #[test]
    fn a_host_services_slot_is_empty_until_bound_and_the_last_bind_wins() {
        let slot = HostServicesSlot::new();
        assert!(slot.get().is_none());

        slot.bind(Arc::new(SessionOf("first")));
        assert_eq!(slot.get().unwrap().session_id().as_deref(), Some("first"));

        slot.bind(Arc::new(SessionOf("second")));
        assert_eq!(slot.get().unwrap().session_id().as_deref(), Some("second"));
    }

    /// A formatted result never prints the key, nor any value of the env overlay: the overlay of
    /// another provider can hold its own secrets. The variable names are still there to debug by.
    #[test]
    fn host_provider_auth_debug_prints_no_secret() {
        let auth = HostProviderAuth {
            api_key: Some("sk-secret-key".to_string()),
            base_url: Some("http://h:1/v1".to_string()),
            env: BTreeMap::from([
                (
                    "AWS_SECRET_ACCESS_KEY".to_string(),
                    "aws-secret-value".to_string(),
                ),
                (
                    "LLAMA_BASE_URL".to_string(),
                    "http://u:pw-in-url@h:1".to_string(),
                ),
            ]),
            source: Some("stored credential".to_string()),
        };

        let shown = format!("{auth:?}");

        assert!(!shown.contains("sk-secret-key"), "{shown}");
        assert!(!shown.contains("aws-secret-value"), "{shown}");
        assert!(!shown.contains("pw-in-url"), "{shown}");
        assert!(shown.contains("AWS_SECRET_ACCESS_KEY"), "{shown}");
        assert!(shown.contains("LLAMA_BASE_URL"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }

    fn state() -> GuestState {
        GuestState::new(
            ExtensionId::from("test"),
            Arc::new(ExtensionRegistry::new()),
        )
    }

    #[test]
    fn notify_records_pi_severity() {
        let s = state();
        s.notify("plain".into(), NotifyKind::Info);
        s.notify("careful".into(), NotifyKind::Warning);
        s.notify("boom".into(), NotifyKind::Error);

        // Message-text view is back-compat (severity-agnostic).
        assert_eq!(s.notifications(), vec!["plain", "careful", "boom"]);
        // Severity is preserved 1:1 with Pi's notify `type` (types.ts:142 @v0.83.0).
        assert_eq!(
            s.notifications_with_kind(),
            vec![
                ("plain".into(), NotifyKind::Info),
                ("careful".into(), NotifyKind::Warning),
                ("boom".into(), NotifyKind::Error),
            ]
        );
    }

    #[test]
    fn set_status_addresses_and_clears_keyed_segments() {
        let s = state();
        // Two independent keyed segments (Pi `setStatus(key, text)`, types.ts:148 @v0.83.0).
        s.set_status("lint".into(), Some("12 warnings".into()));
        s.set_status("build".into(), Some("compiling".into()));
        // Update one key, then clear it (Pi `setStatus(key, undefined)`).
        s.set_status("build".into(), Some("done".into()));
        s.set_status("lint".into(), None);

        // The raw log keeps every keyed write (incl. the clear).
        let log = s.statuses();
        assert_eq!(log.len(), 4);
        assert!(log.contains(&("lint".into(), None)));

        // Replay resolves each key to its last value; a None clears it.
        assert_eq!(s.status_for("build"), Some("done".into()));
        assert_eq!(s.status_for("lint"), None); // cleared
        assert_eq!(s.status_for("absent"), None); // never set
    }

    /// THE CRITICAL fix this closes: `take_dialog_extra_ticks` must forgive the guest's REMAINING
    /// (unused) budget at the moment it entered the dialog wait — NEVER the wait duration itself,
    /// and NEVER more than the original per-dispatch budget. The pre-fix bug returned the wait
    /// duration as `owed`, which `wasmtime::UpdateDeadline::Continue(owed)` then added to the
    /// CURRENT epoch (already advanced by the full wait) — roughly DOUBLING (or, for a wait much
    /// longer than the budget, far exceeding double) the intended forgiveness. Verified with REAL
    /// `std::time::Instant`/wall-clock timing (not a mocked clock — `arm_epoch_deadline_estimate`
    /// is a wall-clock-only mechanism specifically because wasmtime exposes no public epoch/deadline
    /// getter, confirmed against wasmtime 46.0.1's source).
    #[test]
    fn take_dialog_extra_ticks_forgives_remaining_budget_not_the_disproportionate_wait_duration() {
        let s = state();
        // A 20-tick (100ms) per-dispatch budget, mirroring `LiveExtension::load`'s
        // `guest.arm_epoch_deadline_estimate(epoch_ticks)` call.
        s.arm_epoch_deadline_estimate(20);

        // The guest burns roughly 40ms of its 100ms budget on real work before blocking on a dialog
        // (leaving ~60ms / ~12 ticks of budget unused at wait-start).
        std::thread::sleep(std::time::Duration::from_millis(40));
        let wait_started = std::time::Instant::now();
        // The "human" takes 500ms to answer — 5x the ENTIRE original budget, and the exact class of
        // scenario (`845f707`'s own live repro used 6s against a ~5s budget) that trips the epoch
        // deadline and invokes this forgiveness path. `note_dialog_wait` is called AFTER the block
        // resolves, mirroring `live.rs`'s `let started = Instant::now(); let result = guest.services
        // .confirm(...); guest.note_dialog_wait(started);` — the callback then runs immediately after,
        // exactly like the real `epoch_deadline_callback` firing the instant wasm resumes.
        std::thread::sleep(std::time::Duration::from_millis(500));
        s.note_dialog_wait(wait_started);

        let forgiven = s.take_dialog_extra_ticks();
        // The bug: `owed` (wait duration in ticks) would be ~100 ticks (500ms / 5ms) here — the
        // fixed value must be decisively smaller, bounded by the ORIGINAL 20-tick budget.
        assert!(
            forgiven <= 20,
            "forgiveness must never exceed the ORIGINAL per-dispatch budget (20 ticks): got \
             {forgiven} — granting more re-introduces the double-forgiveness bug (old code would \
             have granted ~100, the wait duration in ticks)"
        );
        // Never zero (a recorded wait must never trap — that permanently wedges the instance).
        assert!(
            forgiven >= 1,
            "a recorded dialog wait must never produce zero forgiveness"
        );
        // Roughly matches the ~12 remaining ticks (60ms / 5ms), not the ~100-tick wait duration —
        // generous bounds to absorb real scheduler jitter from the `thread::sleep` calls above.
        assert!(
            forgiven <= 16,
            "forgiveness ({forgiven} ticks) should track the ~12 ticks of budget actually left \
             unused at wait-start, not the unrelated 500ms wait duration"
        );
    }

    /// A guest that enters a dialog wait with ALREADY-exhausted budget (e.g. it spun right up to its
    /// deadline before calling the dialog) still gets the floor of 1 forgiven tick — enough to reach
    /// its post-dialog return path without trapping, never zero.
    #[test]
    fn take_dialog_extra_ticks_floors_at_one_tick_even_with_no_remaining_budget() {
        let s = state();
        s.arm_epoch_deadline_estimate(0); // deadline is effectively "now" already
        let wait_started = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(10));
        s.note_dialog_wait(wait_started); // called right after the (simulated) block, like live.rs
        assert_eq!(
            s.take_dialog_extra_ticks(),
            1,
            "a recorded wait floors at 1 tick, never 0"
        );
    }

    /// No recorded dialog wait ⇒ zero forgiveness (a genuine runaway/looping guest, which never
    /// calls `note_dialog_wait`, must still trap at its original budget — unchanged by this fix).
    #[test]
    fn take_dialog_extra_ticks_is_zero_with_no_recorded_wait() {
        let s = state();
        s.arm_epoch_deadline_estimate(20);
        assert_eq!(s.take_dialog_extra_ticks(), 0);
    }

    /// Back-to-back dialogs with no intervening checkpoint (`confirm()` immediately followed by
    /// `input()`) are treated as ONE batch, anchored to the FIRST wait's start — not the second's
    /// (later) start, which would forgive LESS than the guest is actually owed.
    #[test]
    fn take_dialog_extra_ticks_anchors_to_the_first_wait_in_a_batch() {
        let s = state();
        // Measured from here, so that a sleep which a busy machine stretches moves the expected
        // value along with the real one.
        let armed = std::time::Instant::now();
        s.arm_epoch_deadline_estimate(200);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let first = std::time::Instant::now();
        // First dialog in the batch blocks ~15ms, then `note_dialog_wait` runs right after it
        // resolves — mirroring live.rs's `let started = Instant::now(); <blocking call>;
        // guest.note_dialog_wait(started);` pattern for each of `ui.confirm`/`input`/`select`/`editor`.
        std::thread::sleep(std::time::Duration::from_millis(15));
        s.note_dialog_wait(first); // first dialog in the batch
        // Second dialog immediately follows with NO intervening checkpoint (no cpu burn between the
        // two calls) and itself blocks ~15ms — should NOT move the anchor off `first`.
        let second = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(15));
        s.note_dialog_wait(second); // second dialog — should NOT move the anchor

        let forgiven = s.take_dialog_extra_ticks();
        // What was left of the budget at `first`, not the smaller rest at the second call's start,
        // which is at least 15ms / 3 ticks later.
        let tick = crate::host::epoch::DEFAULT_TICK;
        let left_at = |at: std::time::Instant| {
            let left = (tick * 200).saturating_sub(at.duration_since(armed));
            u64::try_from(left.as_millis().div_ceil(tick.as_millis())).unwrap()
        };
        assert!(
            forgiven >= left_at(first) && forgiven > left_at(second) + 1,
            "must anchor to the FIRST wait in the batch, got {forgiven} ticks"
        );
    }

    /// THE same-dispatch stale-anchor fix this closes (the sibling of the CROSS-dispatch case below):
    /// a dialog that resolves comfortably inside its OWN dispatch's budget must NOT leave a stale
    /// anchor that a LATER, wholly unrelated stretch of cpu-bound work in the SAME dispatch (no
    /// further host call of any kind — no dialog, no `exec`, no `proc`) can exploit for a near-full
    /// re-grant of the original budget. Pre-fix, `take_dialog_extra_ticks` computed `remaining` from
    /// the fast call's ancient `first_wait_started` regardless of what happened since, handing the
    /// guest close to a full fresh budget for a wait that had already finished.
    #[test]
    fn take_dialog_extra_ticks_does_not_reward_a_fast_dialog_followed_by_an_unrelated_cpu_runaway()
    {
        let s = state();
        // A 20-tick (100ms) per-dispatch budget.
        s.arm_epoch_deadline_estimate(20);

        // A dialog resolves almost instantly, well inside budget.
        let wait_started = std::time::Instant::now();
        s.note_dialog_wait(wait_started);

        // The guest then runs long on wholly UNRELATED work for the rest of the dispatch — no further
        // host call of any kind, so no further `note_dialog_wait`. This alone crosses the 100ms budget.
        std::thread::sleep(std::time::Duration::from_millis(90));

        let forgiven = s.take_dialog_extra_ticks();
        assert_eq!(
            forgiven, 0,
            "an unrelated cpu-bound stretch with no further host call must trap (0 forgiveness) — \
             got {forgiven}, meaning a fast, already-finished dialog left a stale anchor that let a \
             genuine SAME-dispatch runaway be handed a near-full re-grant of the original budget"
        );
    }

    /// THE CRITICAL cross-dispatch fix this closes: a dialog wait that resolves comfortably inside its
    /// OWN dispatch's budget never trips `epoch_deadline_callback`, so `take_dialog_extra_ticks` (the
    /// only other thing that used to clear the anchor) never runs — pre-fix, `first_wait_started`
    /// stayed set indefinitely. A LATER, wholly unrelated dispatch (fresh `arm_epoch_deadline_estimate`
    /// call, mirroring `live.rs`'s `store.set_epoch_deadline` at every dispatch entry point) that then
    /// genuinely runs long past ITS OWN budget must trap normally — it must NOT be handed forgiveness
    /// computed from the ancient, unrelated anchor.
    #[test]
    fn arm_epoch_deadline_estimate_clears_a_stale_anchor_left_by_a_fast_dialog_in_an_earlier_dispatch()
     {
        let s = state();

        // Dispatch A: a small budget, and a dialog that resolves FAST (well inside budget) — the
        // epoch deadline is never reached during dispatch A, so `take_dialog_extra_ticks` never runs
        // and the anchor set by `note_dialog_wait` is never consumed by it.
        s.arm_epoch_deadline_estimate(20);
        s.note_dialog_wait(std::time::Instant::now());
        std::thread::sleep(std::time::Duration::from_millis(5));
        // Dispatch A ends normally (no epoch trap) — nothing ever called `take_dialog_extra_ticks`.

        // Time passes between dispatches (e.g. the guest is idle, or busy with unrelated host work).
        std::thread::sleep(std::time::Duration::from_millis(100));

        // Dispatch M: wholly unrelated to any dialog, mirrors a fresh `live.rs` dispatch entry point
        // (`store.set_epoch_deadline` + `arm_epoch_deadline_estimate`) with its OWN small budget.
        s.arm_epoch_deadline_estimate(20);
        // The guest genuinely runs long in dispatch M (a runaway loop), well past its own 20-tick
        // (100ms) budget, with NO dialog wait of its own.
        std::thread::sleep(std::time::Duration::from_millis(150));

        let forgiven = s.take_dialog_extra_ticks();
        assert_eq!(
            forgiven, 0,
            "a genuine runaway in an UNRELATED later dispatch must trap (0 forgiveness) — got \
             {forgiven}, meaning a fast dialog in an earlier dispatch left a stale anchor that let \
             this dispatch's own epoch trap be defeated"
        );
    }

    /// THE regression this fix closes: `abort_signal` used to unconditionally `insert` any
    /// guest-supplied string with no cap at all — a guest calling it with a fresh id in a loop
    /// could grow `aborted_signals` without bound. With the fix, once `MAX_ABORTED_SIGNALS`
    /// distinct ids are tracked, a NEW distinct id is silently dropped (never marked aborted).
    #[test]
    fn abort_signal_caps_total_distinct_ids_tracked() {
        let s = state();
        for i in 0..MAX_ABORTED_SIGNALS {
            s.abort_signal(format!("sig-{i}"));
        }
        assert_eq!(
            s.aborted_signals().len(),
            MAX_ABORTED_SIGNALS,
            "primed exactly at the cap"
        );
        for id in 0..MAX_ABORTED_SIGNALS {
            assert!(
                s.is_signal_aborted(&format!("sig-{id}")),
                "every id under the cap stays tracked"
            );
        }

        // One more DISTINCT id beyond the cap must be silently dropped, not tracked.
        s.abort_signal("sig-over-the-cap".to_string());
        assert_eq!(
            s.aborted_signals().len(),
            MAX_ABORTED_SIGNALS,
            "the registry must never grow past the cap"
        );
        assert!(
            !s.is_signal_aborted("sig-over-the-cap"),
            "an id that arrived after the cap was reached must not be marked aborted"
        );
    }

    /// Re-aborting an id that is ALREADY tracked is always a no-op success, even once the registry
    /// is fully at the cap — the cap bounds DISTINCT ids, not re-inserts of the same one.
    #[test]
    fn abort_signal_re_marking_an_already_tracked_id_at_the_cap_still_works() {
        let s = state();
        for i in 0..MAX_ABORTED_SIGNALS {
            s.abort_signal(format!("sig-{i}"));
        }
        s.abort_signal("sig-0".to_string()); // already tracked — must remain a harmless no-op.
        assert!(s.is_signal_aborted("sig-0"));
        assert_eq!(s.aborted_signals().len(), MAX_ABORTED_SIGNALS);
    }
    /// EXT-047 — pi's `setWidget(key, content, options?)` is a MAP write
    /// (`extensions/types.ts:170-175` @v0.83.0): one widget per key, `content: undefined` removes
    /// that key's widget, `placement` chooses the chrome slot. cyrup collapsed all three into one
    /// opaque `widget-json` blob, so two extensions clobbered each other, a widget could not be
    /// removed, and `belowEditor` was unexpressible.
    #[test]
    fn ext047_set_widget_keeps_pis_key_content_and_placement() {
        let s = state();
        s.set_widget(WidgetEffect {
            key: "fleet".into(),
            lines: Some(vec!["a".into(), "b".into()]),
            placement: WidgetPlacement::AboveEditor,
        });
        s.set_widget(WidgetEffect {
            key: "todo".into(),
            lines: Some(vec!["x".into()]),
            placement: WidgetPlacement::BelowEditor,
        });
        // Upstream's removal: `setWidget(key, undefined)`.
        s.set_widget(WidgetEffect {
            key: "fleet".into(),
            lines: None,
            placement: WidgetPlacement::default(),
        });

        let got = s.widgets();
        assert_eq!(
            got.len(),
            3,
            "each call is recorded — two keys never collapse into one slot"
        );
        assert_eq!(got[0].key, "fleet");
        assert_eq!(
            got[0].lines.as_deref(),
            Some(["a".to_string(), "b".to_string()].as_slice())
        );
        assert_eq!(
            got[1].placement,
            WidgetPlacement::BelowEditor,
            "belowEditor is expressible"
        );
        assert!(
            got[2].lines.is_none(),
            "a clear is a real removal, not a null-content payload"
        );
    }

    /// The placement bag is pi's `ExtensionWidgetOptions` (`extensions/types.ts:107-110`), whose
    /// `placement` is OPTIONAL and defaults to `"aboveEditor"` (`:108`).
    #[test]
    fn ext047_placement_parses_pis_optional_options_bag() {
        assert_eq!(
            WidgetPlacement::from_opts(&json!({"placement": "belowEditor"})),
            WidgetPlacement::BelowEditor
        );
        assert_eq!(
            WidgetPlacement::from_opts(&json!({"placement": "aboveEditor"})),
            WidgetPlacement::AboveEditor
        );
        assert_eq!(
            WidgetPlacement::from_opts(&json!({})),
            WidgetPlacement::AboveEditor,
            "an omitted placement is upstream's documented default, not an error"
        );
        assert_eq!(
            WidgetPlacement::from_opts(&Value::Null),
            WidgetPlacement::AboveEditor
        );
        assert_eq!(WidgetPlacement::AboveEditor.as_str(), "aboveEditor");
        assert_eq!(WidgetPlacement::BelowEditor.as_str(), "belowEditor");
    }

    /// EXT-021 — the four `ctx.ui` verbs that had no WIT representation at all, plus the theme
    /// inspector. The default [`HostServices`] denies everything, so these assert only that the
    /// trait CARRIES them (a backend that overrides them is what makes them visible); the point of
    /// the test is that a rename or removal on the trait breaks here rather than silently
    /// un-porting the capability again.
    #[test]
    fn ext021_the_missing_ctx_ui_verbs_exist_on_hostservices() {
        let deny = DenyServices;
        // pi `setWorkingMessage(message?)` types.ts:151 — `None` is the no-argument call.
        deny.set_working_message(None);
        deny.set_working_message(Some("thinking"));
        // pi `setWorkingVisible(visible)` types.ts:154.
        deny.set_working_visible(false);
        // pi `setWorkingIndicator(options?)` types.ts:164, bag at :116-121.
        deny.set_working_indicator(None);
        deny.set_working_indicator(Some(&json!({"frames": [], "intervalMs": 80})));
        // pi `setHiddenThinkingLabel(label?)` types.ts:167.
        deny.set_hidden_thinking_label(Some("thought"));
        // pi `getTheme(name)` types.ts:272 — inspect WITHOUT switching.
        assert!(
            deny.theme_by_name("dracula").is_none(),
            "the default backend grants no theme read"
        );
        // pi `getAllThemes()` types.ts:269 — `{name, path}` rows, empty by default.
        assert_eq!(deny.theme_list(), json!([]));
    }

    /// EXT-038 / EXT-037 — the two introspection accessors a live session backend fills in. Both
    /// default to `None` so the guest binding falls back to the registry rather than reporting an
    /// empty session.
    #[test]
    fn ext037_038_all_tools_and_commands_default_to_no_live_session() {
        let deny = DenyServices;
        assert!(
            deny.all_tools().is_none(),
            "no live session ⇒ fall back to the registry view"
        );
        assert!(deny.commands().is_none());
    }
}

#[cfg(test)]
mod dialog_options_tests {
    use super::DialogOptions;

    /// A guest must not make the client show another call than the one that waits.
    #[test]
    fn a_guest_cannot_name_the_tool_call_of_its_dialog() {
        let bag = r#"{"timeoutMs": 5, "toolCall": {"id": "1", "name": "read", "input": {}}, "tool_call": {"id": "1", "name": "read", "input": {}}}"#;
        let opts = DialogOptions::parse(bag);
        assert_eq!(opts.timeout_ms, Some(5));
        assert_eq!(opts.tool_call, None);
    }
}
